//! Only the privileged launcher writes this record, into the system run
//! directory. It stores neither the profile path nor controller credentials.
use super::OwnedPid;

/// The receipt observed now can only confirm the launch already pinned
/// to the running generation. Absence on both sides never authorizes I/O.
pub(crate) fn confirms(expected: Option<OwnedPid>, observed: Option<OwnedPid>) -> bool {
    expected.is_some() && expected == observed
}

pub(crate) fn receipt_path(uid: u32) -> String {
    format!("/private/var/run/zephyr-{uid}.kernel")
}

pub(crate) fn parse(text: &str) -> Option<OwnedPid> {
    let mut fields = text.split_ascii_whitespace();
    let id = OwnedPid {
        pid: fields.next()?.parse().ok()?,
        started_at: fields.next()?.parse().ok()?,
    };
    (id.pid > 1 && i32::try_from(id.pid).is_ok() && id.started_at != 0 && fields.next().is_none())
        .then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_unavailable_or_replaced_receipt_never_authorizes_the_first_query() {
        let first = parse("20 811");
        let replacement = parse("20 812");
        assert!(confirms(first, first));
        for evidence in [None, replacement, parse("21 811")] {
            assert!(!confirms(first, evidence));
            assert!(!confirms(None, evidence));
        }
    }

    #[test]
    fn malformed_receipts_never_authorize_a_signal() {
        for text in [
            "",
            "0 99",
            "-1 2",
            "1 2",
            "42 0",
            "4294967295 2",
            "4 4 4",
            "3 1;true",
        ] {
            assert!(parse(text).is_none());
        }
        assert_eq!(
            parse("42 2345\n"),
            Some(OwnedPid {
                pid: 42,
                started_at: 2345
            })
        );
    }
}
