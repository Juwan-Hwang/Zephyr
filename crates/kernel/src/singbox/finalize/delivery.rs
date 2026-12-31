//! Record the two fixed-width host fields while serializing their exact JSON
//! paths. Searching for the old value would also rotate matching user secrets.
use super::{super::post, AuditIssue};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::ops::Range;

const INVALID: AuditIssue = AuditIssue::Translation;

#[derive(Clone)]
pub(super) struct Delivery {
    pub(super) bytes: Vec<u8>,
    pub(super) effective: [u8; 32],
    controller: Range<usize>,
    cache: Option<Range<usize>>,
}

// Delegate all keys, ordinary values and escaping to serde_json. Descend
// only as far as the two managed objects, preserving original map order.
fn object(
    out: &mut Vec<u8>,
    value: &Value,
    mut write: impl FnMut(&mut Vec<u8>, &str, &Value) -> Result<(), AuditIssue>,
) -> Result<(), AuditIssue> {
    out.push(b'{');
    for (index, (key, item)) in value.as_object().ok_or(INVALID)?.iter().enumerate() {
        if index != 0 {
            out.push(b',');
        }
        serde_json::to_writer(&mut *out, key).map_err(|_error| INVALID)?;
        out.push(b':');
        write(out, key, item)?;
    }
    out.push(b'}');
    Ok(())
}

fn field(out: &mut Vec<u8>, item: &Value, expected: &str) -> Result<Range<usize>, AuditIssue> {
    if item.as_str() != Some(expected) {
        return Err(INVALID);
    }
    // Zero bytes cannot occur in a JSON string. The buffer only leaves the
    // encoder after these ranges have been filled with verified ASCII.
    out.push(b'"');
    let start = out.len();
    out.resize(start + expected.len(), 0);
    let range = start..out.len();
    out.push(b'"');
    Ok(range)
}

impl Delivery {
    pub(super) fn encode(value: &Value, secret: &str) -> Result<Self, AuditIssue> {
        if !post::valid_secret(secret) {
            return Err(INVALID);
        }
        let mut bytes = Vec::new();
        let mut controller = None;
        let mut cache = None;
        object(&mut bytes, value, |root_bytes, root, section| {
            if root != "experimental" {
                return serde_json::to_writer(root_bytes, section).map_err(|_error| INVALID);
            }
            object(root_bytes, section, |section_bytes, key, settings| {
                if !matches!(key, "clash_api" | "cache_file") {
                    return serde_json::to_writer(section_bytes, settings)
                        .map_err(|_error| INVALID);
                }
                object(section_bytes, settings, |out, name, item| {
                    match (key, name) {
                        ("clash_api", "secret") => controller = Some(field(out, item, secret)?),
                        ("cache_file", "cache_id") => {
                            cache = Some(field(out, item, &post::cache_id(secret))?);
                        }
                        _ => serde_json::to_writer(out, item).map_err(|_error| INVALID)?,
                    }
                    Ok(())
                })
            })
        })?;
        if value.pointer("/experimental/cache_file").is_some() != cache.is_some() {
            return Err(INVALID);
        }
        let effective = Sha256::digest(&bytes).into();
        let mut result = Self {
            bytes,
            effective,
            controller: controller.ok_or(INVALID)?,
            cache,
        };
        result.fill(secret)?;
        Ok(result)
    }

    pub(super) fn secret(&self) -> Option<&str> {
        std::str::from_utf8(self.bytes.get(self.controller.clone())?).ok()
    }

    fn fill(&mut self, secret: &str) -> Result<(), AuditIssue> {
        self.bytes
            .get_mut(self.controller.clone())
            .ok_or(INVALID)?
            .copy_from_slice(secret.as_bytes());
        if let Some(range) = &self.cache {
            self.bytes
                .get_mut(range.clone())
                .ok_or(INVALID)?
                .copy_from_slice(post::cache_id(secret).as_bytes());
        }
        Ok(())
    }

    pub(super) fn rotate(&self, secret: &str) -> Result<Self, AuditIssue> {
        if !post::valid_secret(secret)
            || self.bytes.get(self.controller.clone()) == Some(secret.as_bytes())
        {
            return Err(INVALID);
        }
        let mut result = self.clone();
        result.fill(secret)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OLD: &str = "abcdefghijklmnopqrstuvwxyz012345";
    const NEW: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";

    fn config(secret: &str, persist: bool) -> Result<Value, AuditIssue> {
        let mut result = json!({
            "outbounds":[{"password":OLD, "secret":OLD, "cache_id":post::cache_id(OLD)}],
            "route":{"rules":[{"action":"reject"},{"outbound":"DIRECT"}]},
            "experimental":{"clash_api":{"secret":secret,"external_controller":"127.0.0.1:19090"}},
            "escaped\"key": {"secret":"\n"}
        });
        if persist {
            result
                .get_mut("experimental")
                .and_then(Value::as_object_mut)
                .ok_or(INVALID)?
                .insert(
                    "cache_file".to_owned(),
                    json!({"path":"owned.db","cache_id":post::cache_id(secret)}),
                );
        }
        Ok(result)
    }

    #[test]
    fn only_host_fields_rotate_and_only_their_values_are_excluded() -> Result<(), AuditIssue> {
        for persist in [true, false] {
            let old = config(OLD, persist)?;
            let first = Delivery::encode(&old, OLD)?;
            let rotated = first.rotate(NEW)?;
            let new = config(NEW, persist)?;
            let second = Delivery::encode(&new, NEW)?;
            assert!(first.bytes == serde_json::to_vec(&old).map_err(|_error| INVALID)?);
            assert!(rotated.bytes == serde_json::to_vec(&new).map_err(|_error| INVALID)?);
            assert!(rotated.bytes == second.bytes && first.bytes != second.bytes);
            assert_eq!(first.effective, second.effective);
            assert!(Delivery::encode(&old, NEW).is_err());
            for invalid in [OLD, "short", "abcdefghijklmnopqrstuvwxyz01234!"] {
                assert!(first.rotate(invalid).is_err());
            }
            for (path, replacement) in [
                ("/outbounds/0/password", json!(NEW)),
                ("/outbounds/0/secret", json!(NEW)),
                ("/outbounds/0/cache_id", json!(post::cache_id(NEW))),
                (
                    "/experimental/clash_api/external_controller",
                    json!("127.0.0.1:19091"),
                ),
                (
                    "/route/rules",
                    json!([{"outbound":"DIRECT"},{"action":"reject"}]),
                ),
            ] {
                let mut changed = old.clone();
                *changed.pointer_mut(path).ok_or(INVALID)? = replacement;
                assert_ne!(first.effective, Delivery::encode(&changed, OLD)?.effective);
            }
        }
        let mut foreign = config(OLD, true)?;
        *foreign
            .pointer_mut("/experimental/cache_file")
            .ok_or(INVALID)? = json!({"cache_id":post::cache_id(NEW)});
        assert!(Delivery::encode(&foreign, OLD).is_err());
        *foreign
            .pointer_mut("/experimental/cache_file")
            .ok_or(INVALID)? = json!({});
        assert!(Delivery::encode(&foreign, OLD).is_err());
        Ok(())
    }
}
