//! A conservative inspection view of an original sing-box JSONC attachment.
//! Neither this view nor any parser error is delivered to the kernel or IPC.
use serde::{
    de::{self, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{Map, Value};
use std::fmt;

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_DELIMITERS: usize = 500_000;

/// Accept comments and trailing commas outside strings. Insert whitespace so a
/// comment cannot concatenate tokens or change which keys are inspected.
fn json_view(original: &[u8]) -> Option<Vec<u8>> {
    if original.len() > MAX_BYTES || std::str::from_utf8(original).is_err() {
        return None;
    }
    let mut view = Vec::with_capacity(original.len());
    let mut bytes = original.iter().copied().peekable();
    let mut delimiters = 0;
    let mut comma = None;
    let mut previous = None;
    while let Some(byte) = bytes.next() {
        match byte {
            b'/' if bytes.next_if_eq(&b'/').is_some() => {
                for ch in bytes.by_ref() {
                    if ch == b'\n' {
                        break;
                    }
                    // Reject a lone CR. Different line comment parsers could
                    // otherwise disagree on where the next field begins.
                    if ch == b'\r' {
                        bytes.next_if_eq(&b'\n')?;
                        break;
                    }
                }
                view.push(b' ');
                continue;
            }
            b'/' if bytes.next_if_eq(&b'*').is_some() => {
                loop {
                    if bytes.next()? == b'*' && bytes.next_if_eq(&b'/').is_some() {
                        break;
                    }
                }
                view.push(b' ');
                continue;
            }
            b' ' | b'\t' | b'\n' | b'\r' => {
                view.push(byte);
                continue;
            }
            b'"' => {
                view.push(byte);
                loop {
                    let ch = bytes.next()?;
                    view.push(ch);
                    if ch == b'"' {
                        break;
                    }
                    if ch == b'\\' {
                        view.push(bytes.next()?);
                    }
                }
                comma = None;
                previous = Some(byte);
                continue;
            }
            b'}' | b']' => {
                if let Some(index) = comma {
                    *view.get_mut(index)? = b' ';
                }
            }
            b',' if matches!(previous, Some(b',' | b'[' | b'{')) => return None,
            _ => {}
        }
        if matches!(byte, b'[' | b'{' | b',' | b':') {
            delimiters += 1;
            if delimiters > MAX_DELIMITERS {
                return None;
            }
        }
        comma = (byte == b',').then_some(view.len());
        previous = Some(byte);
        view.push(byte);
    }
    Some(view)
}

// serde_json::Value normally overwrites duplicate keys. Reject them at every
// nesting level, including escaped spellings, before a safety decision.
struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(UniqueVisitor)
    }
}
struct UniqueVisitor;
impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }
    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
        let mut items = Vec::new();
        while let Some(Unique(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Unique(Value::Array(items)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Unique, A::Error> {
        let mut map = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            if map.contains_key(&key) {
                return Err(de::Error::custom("duplicate JSON key"));
            }
            let Unique(value) = access.next_value()?;
            map.insert(key, value);
        }
        Ok(Unique(Value::Object(map)))
    }
}

pub(super) fn parse(bytes: &[u8]) -> Option<Value> {
    let Unique(value) = serde_json::from_slice(&json_view(bytes)?).ok()?;
    value.is_object().then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_preserve_strings_and_boundaries() {
        let bytes = br#"{ // one
            "url": "https://test.invalid/*a*/\\\"//",
            "values": [1, /*two*/ true, null,], // three
        }"#;
        assert_eq!(
            parse(bytes),
            Some(serde_json::json!({
                "url": "https://test.invalid/*a*/\\\"//", "values": [1, true, null]
            }))
        );
        for rejected in [
            r#"{"nested":[{"secret":1,"\u0073ecret":2}]}"#,
            r#"{"port":1/**/2}"#,
            r#"{"a":[,]}"#,
            r#"{"a":[1,,]}"#,
            r#"{"a":true}/*"#,
            r#"{"a":true}{}"#,
            "[]",
        ] {
            assert!(parse(rejected.as_bytes()).is_none());
        }
    }
}
