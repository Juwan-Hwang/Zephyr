//! Replay has a stricter contract than a normal launch. In particular the
//! builtin check can succeed even when an entire provider is unavailable.
use std::collections::BTreeSet;

/// Derive file requirements from the actual final document. A remote provider
/// can refresh independently and cannot be reproduced by a local manifest.
#[must_use]
pub fn rollback_files(delivered: &[u8]) -> Option<BTreeSet<String>> {
    let mut document: serde_yaml::Value = serde_yaml::from_slice(delivered).ok()?;
    document.apply_merge().ok()?;
    let root = document.as_mapping()?;
    let mut files = BTreeSet::new();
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
                    let path = map.get("path")?.as_str()?;
                    if path.is_empty()
                        || path.contains(['\\', ':'])
                        || path.chars().any(char::is_control)
                        || path.split('/').any(|p| matches!(p, "" | "." | ".."))
                    {
                        return None;
                    }
                    files.insert(path.to_owned());
                }
                _ => return None,
            }
        }
    }
    Some(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_requirements_follow_merged_keys_and_reject_ambiguous_sources() {
        let yaml = b"base: &base {type: file, path: rules/local.yaml}
rule-providers: {deny: {<<: *base}}
proxy-providers: {local: {<<: *base, path: 'nodes.yaml'}, nested: {type: inline, payload: []}}";
        assert_eq!(
            rollback_files(yaml),
            Some(BTreeSet::from([
                "nodes.yaml".to_owned(),
                "rules/local.yaml".to_owned()
            ]))
        );
        for item in [
            "{type: file}",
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
