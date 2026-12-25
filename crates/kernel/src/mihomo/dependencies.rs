//! Replay has a stricter contract than a normal launch. In particular the
//! builtin check can succeed even when an entire provider is unavailable.
use std::collections::{BTreeMap, BTreeSet};

/// Derive file requirements from the actual final document. A remote provider
/// can refresh independently and cannot be reproduced by a local manifest.
#[must_use]
pub fn rollback_files(delivered: &[u8]) -> Option<BTreeSet<String>> {
    let mut document: serde_yaml::Value = serde_yaml::from_slice(delivered).ok()?;
    document.apply_merge().ok()?;
    let root = document.as_mapping()?;
    let mut files = BTreeMap::new();
    for section in ["proxy-providers", "rule-providers"] {
        let Some(providers) = root.get(section) else {
            continue;
        };
        for (name, provider) in providers.as_mapping()? {
            if name.as_str()?.is_empty() {
                return None;
            }
            let map = provider.as_mapping()?;
            match map.get("type")?.as_str()? {
                "inline" if !map.contains_key("path") && !map.contains_key("url") => {
                    map.get("payload")?.as_sequence()?;
                }
                "file" if !map.contains_key("url") => {
                    let literal = map.get("path")?.as_str()?;
                    let path = literal.strip_prefix("./").unwrap_or(literal);
                    if path.is_empty()
                        || path.contains(['\\', ':'])
                        || path.chars().any(char::is_control)
                        || path.split('/').any(|p| matches!(p, "" | "." | ".."))
                    {
                        return None;
                    }
                    // A repeated reference to the same file is safe. Do not
                    // merge two spellings that would alias in the workspace.
                    if files
                        .insert(path.to_owned(), literal)
                        .is_some_and(|old| old != literal)
                    {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }
    Some(files.into_keys().collect())
}

/// The pinned primary reads external YAML rules one line at a time. Its
/// offline check accepts an inline list even though live traffic then sees
/// an empty set. Reject ambiguous layouts before retiring the working run.
#[must_use]
pub fn rollback_rule_files_valid(delivered: &[u8], files: &BTreeMap<String, Vec<u8>>) -> bool {
    let Ok(mut root) = serde_yaml::from_slice::<serde_yaml::Value>(delivered) else {
        return false;
    };
    if root.apply_merge().is_err() {
        return false;
    }
    let Some(definitions) = root.get("rule-providers") else {
        return true;
    };
    definitions.as_mapping().is_some_and(|rules| {
        rules.values().all(|rule| {
            if rule.get("type").and_then(serde_yaml::Value::as_str) != Some("file") {
                return true;
            }
            let Some(path) = rule.get("path").and_then(serde_yaml::Value::as_str) else {
                return false;
            };
            let Some(bytes) = files.get(path.strip_prefix("./").unwrap_or(path)) else {
                return false;
            };
            match rule.get("format") {
                None => block_payload(bytes),
                Some(format) => match format.as_str() {
                    Some("yaml") => block_payload(bytes),
                    Some("text" | "mrs") => !bytes.is_empty(),
                    _ => false,
                },
            }
        })
    })
}

fn block_payload(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let Ok(document) = serde_yaml::from_str::<serde_yaml::Value>(text) else {
        return false;
    };
    let Some(payload) = document
        .get("payload")
        .and_then(serde_yaml::Value::as_sequence)
    else {
        return false;
    };
    let mut rows = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    if rows
        .next()
        .is_none_or(|row| row.split('#').next().map(str::trim) != Some("payload:"))
    {
        return false;
    }
    !payload.is_empty()
        && payload.iter().all(|item| {
            item.as_str().is_some_and(|value| {
                !value.trim().is_empty() && !value.chars().any(char::is_control)
            }) && rows.next().is_some_and(|line| line.starts_with("- "))
        })
        && rows.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_external_yaml_does_not_prove_a_live_rejection() {
        let source = b"rule-providers: {local: {type: file, path: ./local.yaml}}";
        let valid = |body: &[u8]| {
            rollback_rule_files_valid(
                source,
                &BTreeMap::from([("local.yaml".to_owned(), body.to_vec())]),
            )
        };
        assert!(valid(b"# note\r\npayload:\r\n  - 'blocked.invalid'\r\n"));
        assert!(!valid(b"payload: ['blocked.invalid']\n"));
        assert!(!valid(b"payload: []\n"));
        assert!(!valid(b"payload:\n  - |\n    blocked.invalid\n"));
    }

    #[test]
    fn file_requirements_follow_merged_keys_and_reject_ambiguous_sources() {
        let yaml = b"base: &base {type: file, path: ./rules/local.yaml}
rule-providers: {deny: {<<: *base}}
proxy-providers: {local: {<<: *base, path: 'nodes.yaml'}, nested: {type: inline, payload: []}}";
        assert_eq!(
            rollback_files(yaml),
            Some(BTreeSet::from([
                "nodes.yaml".to_owned(),
                "rules/local.yaml".to_owned()
            ]))
        );
        assert!(rollback_files(
            b"rule-providers: {a: {type: file, path: ./a}, b: {type: file, path: a}}"
        )
        .is_none());
        for item in [
            "{type: file}",
            "{type: file, path: ./../other}",
            "{type: file, path: ././rules}",
            "{type: file, path: /rules}",
            "{type: file, path: ../escape}",
            "{type: inline, path: other}",
            "{type: http, path: remote}",
            "{type: unknown}",
        ] {
            let config = format!("proxy-providers: {{missing: {item}}}");
            assert!(rollback_files(config.as_bytes()).is_none());
        }
    }
}
