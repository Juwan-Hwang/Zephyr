//! Independently replay the target's RFC 7396 patch for destination checks.
use serde_yaml::{Mapping, Value};
use std::borrow::Cow;

fn merge(base: &mut Mapping, patch: &Mapping, depth: usize) -> Option<()> {
    if depth > 64 {
        return None;
    }
    for (key, value) in patch {
        key.as_str()?;
        match value {
            Value::Null => {
                base.remove(key);
            }
            Value::Mapping(nested) => {
                let entry = base.entry(key.clone()).or_insert(Value::Null);
                if !entry.is_mapping() {
                    *entry = Value::Mapping(Mapping::new());
                }
                merge(entry.as_mapping_mut()?, nested, depth + 1)?;
            }
            Value::Tagged(_) => return None,
            Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Sequence(_) => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
    Some(())
}

/// The name and detour belong to the source graph across all variants.
/// A patch cannot opt into native trust or turn a proxy into a direct path.
pub(crate) fn target_form<'a>(node: &'a Value, family: &str) -> Option<Cow<'a, Value>> {
    let Some(variants) = node.get("x-variants").filter(|v| !v.is_null()) else {
        return Some(Cow::Borrowed(node));
    };
    let Some(value) = variants.as_mapping()?.get(family) else {
        return Some(Cow::Borrowed(node));
    };
    let origin = node.get("x-origin").map_or(Some("clash"), Value::as_str)?;
    if origin == family || submorph::model::SourceFormat::from_id(origin).is_none() {
        return None;
    }
    let patch = value.as_mapping()?;
    if super::VARIANT_KEYS.iter().any(|k| patch.contains_key(*k)) {
        return None;
    }
    let mut copy = node.as_mapping()?.clone();
    for key in super::VARIANT_KEYS {
        copy.remove(key);
    }
    merge(&mut copy, patch, 0)?;
    for key in ["name", "dialer-proxy"] {
        if copy.get(key) != node.get(key) {
            return None;
        }
    }
    let kind = copy.get("type")?.as_str()?;
    if kind.eq_ignore_ascii_case(super::NATIVE_TYPE)
        || (kind.eq_ignore_ascii_case("direct") && node.get("type")?.as_str()? != kind)
        || ["server", "port"]
            .iter()
            .any(|key| node.get(*key).is_some() && !copy.contains_key(*key))
    {
        return None;
    }
    Some(Cow::Owned(Value::Mapping(copy)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_nested_deletions_and_replaces_sequences_only_on_the_copy() -> serde_yaml::Result<()>
    {
        let source: Value = serde_yaml::from_str("{name: n, type: ss, opts: {a: 1, b: [2], c: 3}, x-variants: {sing-box: {opts: {a: null, b: [4, 5]}}}}")?;
        let expected: Value = serde_yaml::from_str("{name: n, type: ss, opts: {b: [4, 5], c: 3}}")?;
        let original = source.clone();
        assert_eq!(target_form(&source, "sing-box").as_deref(), Some(&expected));
        assert!(matches!(
            target_form(&source, "links"),
            Some(Cow::Borrowed(_))
        ));
        assert_eq!(source, original);
        Ok(())
    }
}
