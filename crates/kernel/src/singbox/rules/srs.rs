//! Read a sing-box binary rule-set (`SRS`) far enough to tell whether its
//! rules need the destination address. The layout is public: the magic
//! `SRS`, a version byte and a zlib stream of typed rule items.
//!
//! A set needs the address when any rule has an `ip_cidr` item, exactly like
//! a JSON set. Sets whose every item is understood but none is `ip_cidr`
//! (domains, ports, processes...) match without resolving. Logical rules,
//! `AdGuard` domains, interface addresses and newer item types stay unknown,
//! and the caller keeps refusing them. A damaged stream is invalid content.
use flate2::{Decompress, FlushDecompress, Status};

/// Inflated bytes allowed for all binary sets of one render. Published
/// geosite and geoip sets inflate to a few MiB each.
pub(super) const INFLATE_BUDGET: u64 = 64 * 1024 * 1024;
/// sing-box refuses logical rules nested deeper than this.
const MAX_DEPTH: usize = 100;
/// Rule-set versions published by sing-box so far share this item layout.
const MAX_VERSION: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SrsIssue {
    Invalid,
    Limit,
}

/// `Ok(Some(true))` when a rule needs the destination address, `Ok(Some(false))`
/// when none does, `Ok(None)` when the set uses an item this reader does not
/// classify.
pub(super) fn needs_destination_ip(
    bytes: &[u8],
    budget: &mut u64,
) -> Result<Option<bool>, SrsIssue> {
    let body = bytes.strip_prefix(b"SRS").ok_or(SrsIssue::Invalid)?;
    let (&version, stream) = body.split_first().ok_or(SrsIssue::Invalid)?;
    // sing-box refuses versions it does not know, and so does this reader.
    if version == 0 || version > MAX_VERSION {
        return Err(SrsIssue::Invalid);
    }
    let content = inflate(stream, budget)?;
    let mut reader = Reader(&content);
    let count = reader.uvarint()?;
    if count == 0 {
        return Err(SrsIssue::Invalid);
    }
    let mut result = Some(false);
    for _ in 0..count {
        let Some(found) = reader.rule(0)? else {
            // An item this reader cannot skip ends the structural check.
            return Ok(None);
        };
        result = match (result, found) {
            (Some(ip), Known(needs)) => Some(ip || needs),
            _ => None,
        };
    }
    if !reader.0.is_empty() {
        return Err(SrsIssue::Invalid);
    }
    Ok(result)
}

// Require a complete zlib stream with a valid checksum and no trailing data.
// Each step writes at most the remaining budget.
fn inflate(stream: &[u8], budget: &mut u64) -> Result<Vec<u8>, SrsIssue> {
    let limit = usize::try_from(*budget).unwrap_or(usize::MAX);
    let mut inflater = Decompress::new(true);
    let mut out = Vec::new();
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let room = chunk.len().min(limit - out.len());
        let consumed =
            usize::try_from(inflater.total_in()).map_err(|_overflow| SrsIssue::Invalid)?;
        let input = stream.get(consumed..).ok_or(SrsIssue::Invalid)?;
        let before = (inflater.total_in(), inflater.total_out());
        let window = chunk.get_mut(..room).ok_or(SrsIssue::Invalid)?;
        let status = inflater
            .decompress(input, window, FlushDecompress::None)
            .map_err(|_error| SrsIssue::Invalid)?;
        let produced = usize::try_from(inflater.total_out() - before.1)
            .map_err(|_overflow| SrsIssue::Invalid)?;
        out.extend_from_slice(window.get(..produced).ok_or(SrsIssue::Invalid)?);
        if status == Status::StreamEnd {
            break;
        }
        // No progress: either the budget is spent or the stream is truncated.
        if (inflater.total_in(), inflater.total_out()) == before {
            return Err(if room == 0 {
                SrsIssue::Limit
            } else {
                SrsIssue::Invalid
            });
        }
    }
    if usize::try_from(inflater.total_in()).ok() != Some(stream.len()) {
        return Err(SrsIssue::Invalid);
    }
    *budget -= out.len() as u64;
    Ok(out)
}

#[derive(Clone, Copy)]
enum Found {
    Known(bool),
    Unknown,
}
use Found::{Known, Unknown};

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, requested: u64) -> Result<&[u8], SrsIssue> {
        let length = usize::try_from(requested).map_err(|_overflow| SrsIssue::Invalid)?;
        if length > self.0.len() {
            return Err(SrsIssue::Invalid);
        }
        let (head, tail) = self.0.split_at(length);
        self.0 = tail;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, SrsIssue> {
        self.take(1)?.first().copied().ok_or(SrsIssue::Invalid)
    }

    fn uvarint(&mut self) -> Result<u64, SrsIssue> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            // The tenth byte only has room for the highest bit.
            if shift == 63 && byte > 1 {
                return Err(SrsIssue::Invalid);
            }
            value |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(SrsIssue::Invalid)
    }

    // A slice of fixed-width elements, prefixed with its length.
    fn slice(&mut self, width: u64) -> Result<(), SrsIssue> {
        let length = self.uvarint()?;
        self.take(length.checked_mul(width).ok_or(SrsIssue::Invalid)?)?;
        Ok(())
    }

    fn strings(&mut self) -> Result<(), SrsIssue> {
        for _ in 0..self.uvarint()? {
            self.slice(1)?;
        }
        Ok(())
    }

    // Domain matcher: a byte sing-box ignores, then the succinct set's leaves
    // and label bitmap (big-endian u64 words) and its labels (bytes). Apply
    // the same shape check as sing-box.
    fn domains(&mut self) -> Result<(), SrsIssue> {
        self.byte()?;
        self.slice(8)?;
        let words = self.uvarint()?;
        let mut ones = 0u64;
        let mut last = None;
        for index in 0..words {
            let raw = self.take(8)?;
            let word = u64::from_be_bytes(raw.try_into().map_err(|_error| SrsIssue::Invalid)?);
            ones += u64::from(word.count_ones());
            if word != 0 {
                last = Some(index * 64 + 63 - u64::from(word.leading_zeros()));
            }
        }
        let labels = self.uvarint()?;
        self.take(labels)?;
        let zeros = last.map_or(0, |index| index + 1).checked_sub(ones);
        if zeros.is_none_or(|clear| ones != clear + 1 || labels != clear) {
            return Err(SrsIssue::Invalid);
        }
        Ok(())
    }

    // IP set: version 1, a big-endian u64 range count, then each range's
    // first and last address, each prefixed with its length (4 or 16). Both
    // ends share a family and the range is ordered.
    fn addresses(&mut self) -> Result<(), SrsIssue> {
        if self.byte()? != 1 {
            return Err(SrsIssue::Invalid);
        }
        let raw = self.take(8)?;
        let count = u64::from_be_bytes(raw.try_into().map_err(|_error| SrsIssue::Invalid)?);
        for _ in 0..count {
            let first = self.address()?.to_vec();
            let last = self.address()?;
            if first.len() != last.len() || first.as_slice() > last {
                return Err(SrsIssue::Invalid);
            }
        }
        Ok(())
    }

    fn address(&mut self) -> Result<&[u8], SrsIssue> {
        let length = self.uvarint()?;
        if length != 4 && length != 16 {
            return Err(SrsIssue::Invalid);
        }
        self.take(length)
    }

    // `None` when an item cannot be skipped, `Unknown` for a parsed rule that
    // is not classified (logical or inverted).
    fn rule(&mut self, depth: usize) -> Result<Option<Found>, SrsIssue> {
        if depth > MAX_DEPTH {
            return Err(SrsIssue::Invalid);
        }
        match self.byte()? {
            0 => self.default_rule(),
            1 => {
                if self.byte()? > 1 {
                    return Err(SrsIssue::Invalid);
                }
                for _ in 0..self.uvarint()? {
                    if self.rule(depth + 1)?.is_none() {
                        return Ok(None);
                    }
                }
                self.invert()?;
                Ok(Some(Unknown))
            }
            _ => Err(SrsIssue::Invalid),
        }
    }

    fn invert(&mut self) -> Result<bool, SrsIssue> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(SrsIssue::Invalid),
        }
    }

    fn default_rule(&mut self) -> Result<Option<Found>, SrsIssue> {
        let mut ip = false;
        loop {
            match self.byte()? {
                // Query type and source or destination ports: u16 slices.
                0 | 7 | 9 => self.slice(2)?,
                // Network, keywords, regexes, port ranges, processes,
                // packages and Wi-Fi names: string lists.
                1 | 3 | 4 | 8 | 10..=15 | 17 | 23 => self.strings()?,
                2 => self.domains()?,
                5 => self.addresses()?,
                6 => {
                    self.addresses()?;
                    ip = true;
                }
                // Network type: a byte slice.
                18 => self.slice(1)?,
                // Network is expensive or constrained: no payload.
                19 | 20 => {}
                0xFF => {
                    // Inverted: the address may decide a non-match.
                    return Ok(Some(if self.invert()? { Unknown } else { Known(ip) }));
                }
                // AdGuard domains, interface addresses or a newer item.
                _ => return Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};
    use std::io::Write as _;

    fn classify(bytes: &[u8]) -> Result<Option<bool>, SrsIssue> {
        needs_destination_ip(bytes, &mut INFLATE_BUDGET.clone())
    }

    fn uvarint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let low = value.to_le_bytes()[0] & 0x7F;
            value >>= 7;
            if value == 0 {
                out.push(low);
                return;
            }
            out.push(low | 0x80);
        }
    }

    enum Item<'a> {
        Domain,
        Keyword(&'a str),
        Cidr([u8; 4], [u8; 4]),
        Port(u16),
        AdGuard,
    }

    fn compress(version: u8, body: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
        let _ = encoder.write_all(body);
        let mut out = b"SRS".to_vec();
        out.push(version);
        out.extend(encoder.finish().unwrap_or_default());
        out
    }

    // Same layout as sing-box `srs.Write`, one default rule per entry.
    fn encode(version: u8, rules: &[&[Item<'_>]], invert: bool) -> Vec<u8> {
        let mut body = Vec::new();
        uvarint(&mut body, rules.len() as u64);
        for rule in rules {
            body.push(0);
            for item in *rule {
                match item {
                    Item::Domain => {
                        // Two set bits around one clear bit: one label.
                        body.extend([2, 0]);
                        for word in [1u64, 5] {
                            uvarint(&mut body, 1);
                            body.extend(word.to_be_bytes());
                        }
                        uvarint(&mut body, 1);
                        body.extend(b"a");
                    }
                    Item::Keyword(word) => {
                        body.push(3);
                        uvarint(&mut body, 1);
                        uvarint(&mut body, word.len() as u64);
                        body.extend(word.as_bytes());
                    }
                    Item::Cidr(from, to) => {
                        body.extend([6, 1]);
                        body.extend(1u64.to_be_bytes());
                        for address in [from, to] {
                            uvarint(&mut body, 4);
                            body.extend(address);
                        }
                    }
                    Item::Port(port) => {
                        body.push(9);
                        uvarint(&mut body, 1);
                        body.extend(port.to_be_bytes());
                    }
                    Item::AdGuard => body.push(16),
                }
            }
            body.extend([0xFF, u8::from(invert)]);
        }
        compress(version, &body)
    }

    // Compiled by `sing-box rule-set compile` 1.14.10 from the JSON beside them.
    #[test]
    fn classifies_sets_compiled_by_sing_box() {
        for (bytes, ip) in [
            (include_bytes!("fixtures/domain.srs").as_slice(), false),
            (include_bytes!("fixtures/ip.srs").as_slice(), true),
            (include_bytes!("fixtures/mixed.srs").as_slice(), true),
            (include_bytes!("fixtures/port.srs").as_slice(), false),
        ] {
            assert_eq!(classify(bytes), Ok(Some(ip)));
        }
    }

    #[test]
    fn any_address_rule_requires_the_destination_ip() {
        let domain: &[Item<'_>] = &[Item::Domain, Item::Keyword("ads")];
        let cidr: &[Item<'_>] = &[Item::Cidr([10, 0, 0, 0], [10, 255, 255, 255])];
        let port: &[Item<'_>] = &[Item::Port(443), Item::Domain];
        for version in 1..=MAX_VERSION {
            assert_eq!(
                classify(&encode(version, &[domain, port], false)),
                Ok(Some(false))
            );
            assert_eq!(
                classify(&encode(version, &[cidr, cidr], false)),
                Ok(Some(true))
            );
            assert_eq!(
                classify(&encode(version, &[domain, cidr], false)),
                Ok(Some(true))
            );
        }
    }

    #[test]
    fn unclassified_rules_stay_unknown() {
        let domain: &[Item<'_>] = &[Item::Domain];
        let adguard: &[Item<'_>] = &[Item::Domain, Item::AdGuard];
        assert_eq!(classify(&encode(3, &[domain], true)), Ok(None));
        assert_eq!(classify(&encode(3, &[domain, adguard], false)), Ok(None));
        // A logical rule, valid to its end.
        assert_eq!(classify(&compress(3, &[1, 1, 0, 0, 0])), Ok(None));
    }

    #[test]
    fn damaged_streams_are_invalid() {
        let domain: &[Item<'_>] = &[Item::Domain];
        let intact = encode(3, &[domain], false);
        let cut = |drop: usize| {
            let mut bytes = intact.clone();
            bytes.truncate(intact.len().saturating_sub(drop));
            bytes
        };
        let mut trailing = intact.clone();
        trailing.push(0);
        for bytes in [
            cut(1),
            cut(4),
            cut(intact.len() / 2),
            trailing,
            encode(3, &[], false),
            encode(0, &[domain], false),
            encode(MAX_VERSION + 1, &[domain], false),
            b"SRS".to_vec(),
            b"SRS01".to_vec(),
            b"SRS\x01not zlib".to_vec(),
        ] {
            assert_eq!(classify(&bytes), Err(SrsIssue::Invalid));
        }
        // A reversed address range.
        let reversed: &[Item<'_>] = &[Item::Cidr([10, 0, 0, 0], [9, 0, 0, 0])];
        assert_eq!(
            classify(&encode(3, &[reversed], false)),
            Err(SrsIssue::Invalid)
        );
        // A malformed logical rule, a malformed domain matcher, trailing rule
        // bytes inside the stream, and an overflowing varint.
        assert_eq!(
            classify(&compress(3, &[1, 1, 2, 0, 0])),
            Err(SrsIssue::Invalid)
        );
        assert_eq!(
            classify(&compress(3, &[1, 1, 0, 0])),
            Err(SrsIssue::Invalid)
        );
        assert_eq!(
            classify(&compress(
                3,
                &[1, 0, 2, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0xFF, 0]
            )),
            Err(SrsIssue::Invalid)
        );
        assert_eq!(
            classify(&compress(3, &[1, 0, 0xFF, 0, 0])),
            Err(SrsIssue::Invalid)
        );
        let mut overflow = vec![0xFF; 9];
        overflow.push(0x02);
        assert_eq!(classify(&compress(3, &overflow)), Err(SrsIssue::Invalid));
    }

    #[test]
    fn inflation_shares_one_budget() {
        let domain: &[Item<'_>] = &[Item::Domain];
        let bytes = encode(3, &[domain], false);
        let mut budget = INFLATE_BUDGET;
        assert_eq!(needs_destination_ip(&bytes, &mut budget), Ok(Some(false)));
        let used = INFLATE_BUDGET - budget;
        assert!(used > 0);
        let mut short = used - 1;
        assert_eq!(
            needs_destination_ip(&bytes, &mut short),
            Err(SrsIssue::Limit)
        );
        let mut exact = used;
        assert_eq!(needs_destination_ip(&bytes, &mut exact), Ok(Some(false)));
        assert_eq!(exact, 0);
    }
}
