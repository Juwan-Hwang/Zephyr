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

#[cfg(test)]
mod tests {
    use super::*;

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
