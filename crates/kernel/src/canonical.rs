//! The canonical config: mihomo YAML plus a few extension structures that
//! only some kernels run.
//!
//! The extensions are:
//! - node types a kernel cannot run (`naive` on mihomo release builds, the
//!   `x-native` escape hatch everywhere but its own kernel);
//! - per-kernel node variants, the `x-variants` and `x-origin` keys.
//!
//! The identity scan is separate from the dependency analysis needed when
//! a kernel cannot keep all of the original outbounds.

mod dependencies;
#[cfg(feature = "singbox")]
pub mod graft;
mod projection;
#[cfg(feature = "singbox")]
mod variant;
pub use dependencies::{analyze_dependencies, NodeMapping};
pub use projection::Projection;
#[cfg(feature = "singbox")]
pub(crate) use variant::target_form;

use serde_yaml::Value;
use zephyr_core::config::sanitizer::merged_mapping_get;

/// Keys a node may carry for other kernels.
pub const VARIANT_KEYS: [&str; 2] = ["x-variants", "x-origin"];

/// One extension structure found in a canonical config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Extension {
    /// A node whose `type` the target kernel cannot run.
    UnsupportedNode { name: String, node_type: String },
    /// A node carrying per-kernel variant keys.
    NodeVariants { name: String },
}

/// The extension structures in canonical config `text`.
///
/// A byte-level pre-scan looks for literal extensions and escapes that
/// could hide them. If neither occurs, the document is not
/// parsed at all, so the identity path of a reload costs no YAML parse. A hit
/// is confirmed by parsing; a false hit (the word in a comment or a node
/// name) still yields no extensions.
#[must_use]
pub fn find_extensions_in_text(text: &str, unsupported_types: &[&str]) -> Vec<Extension> {
    parse_candidate(text, unsupported_types)
        .ok()
        .flatten()
        .map(|value| find_extensions(&value, unsupported_types))
        .unwrap_or_default()
}

fn parse_candidate(text: &str, unsupported_types: &[&str]) -> serde_yaml::Result<Option<Value>> {
    if !may_contain_extensions(text, unsupported_types) {
        return Ok(None);
    }
    #[cfg(test)]
    parse_counter::bump();
    serde_yaml::from_str(text).map(Some)
}

/// Whether `text` mentions anything an extension structure needs. Type names
/// are matched case-insensitively, like [`find_extensions`] matches them.
#[must_use]
pub fn may_contain_extensions(text: &str, unsupported_types: &[&str]) -> bool {
    if VARIANT_KEYS.iter().any(|key| text.contains(key)) || text.contains(NATIVE_TYPE) {
        return true;
    }
    // YAML can spell an ASCII key or type with numeric escapes or split
    // it across lines in a double-quoted scalar. Accept false positives
    // rather than attempting to implement a second YAML lexer here.
    if text.contains('"')
        && memchr::memchr_iter(b'\\', text.as_bytes()).any(|i| {
            matches!(
                text.as_bytes().get(i + 1),
                Some(b'x' | b'u' | b'U' | b'\n' | b'\r' | 0xc2 | 0xe2)
            )
        })
    {
        return true;
    }
    // A config can be several MiB. Search for each possible first byte
    // without allocating a lowercase copy of the whole document.
    let bytes = text.as_bytes();
    unsupported_types.iter().any(|needle| {
        let Some(first) = needle.as_bytes().first() else {
            return false;
        };
        memchr::memchr2_iter(
            first.to_ascii_lowercase(),
            first.to_ascii_uppercase(),
            bytes,
        )
        .any(|i| {
            bytes
                .get(i..i + needle.len())
                .is_some_and(|word| word.eq_ignore_ascii_case(needle.as_bytes()))
        })
    })
}

/// The node type of the kernel-native escape hatch.
pub const NATIVE_TYPE: &str = "x-native";

#[cfg(test)]
pub(crate) mod parse_counter {
    use std::cell::Cell;

    thread_local! {
        static PARSES: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn bump() {
        PARSES.with(|parses| parses.set(parses.get() + 1));
    }

    /// Parses done on this thread so far.
    pub(crate) fn get() -> usize {
        PARSES.with(Cell::get)
    }
}

/// The extension structures in `config` for a kernel that cannot run the
/// node types in `unsupported_types`.
///
/// Only the top-level `proxies` list is read. A config that is not a mapping
/// or has no `proxies` list has no extensions.
#[must_use]
pub fn find_extensions(config: &Value, unsupported_types: &[&str]) -> Vec<Extension> {
    let Some(proxies) = config
        .as_mapping()
        .and_then(|map| merged_mapping_get(map, "proxies", 0))
        .and_then(Value::as_sequence)
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for node in proxies {
        let Some(mapping) = node.as_mapping() else {
            continue;
        };
        let get = |key: &str| merged_mapping_get(mapping, key, 0);
        let name = get("name").and_then(Value::as_str).unwrap_or_default();
        if let Some(node_type) = get("type").and_then(Value::as_str) {
            if unsupported_types
                .iter()
                .any(|t| t.eq_ignore_ascii_case(node_type))
            {
                found.push(Extension::UnsupportedNode {
                    name: name.to_owned(),
                    node_type: node_type.to_owned(),
                });
            }
        }
        if VARIANT_KEYS.iter().any(|key| get(key).is_some()) {
            found.push(Extension::NodeVariants {
                name: name.to_owned(),
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Value {
        serde_yaml::from_str(text).unwrap_or(Value::Null)
    }

    #[test]
    fn plain_configs_have_no_extensions() {
        let config = parse(
            "proxies:\n  - {name: a, type: ss, server: x, port: 1}\n  - {name: b, type: vless}\nrules: [MATCH,DIRECT]\n",
        );
        assert!(find_extensions(&config, &["naive", "x-native"]).is_empty());
        assert!(find_extensions(&parse("mode: rule"), &["naive"]).is_empty());
        assert!(find_extensions(&parse("just text"), &["naive"]).is_empty());
        assert!(find_extensions(&parse("proxies: 3"), &["naive"]).is_empty());
    }

    #[test]
    fn finds_unsupported_types_and_variants() {
        let config = parse(
            "proxies:\n  - {name: n, type: naive}\n  - {name: v, type: ss, x-variants: {sing-box: {}}}\n  - {name: o, type: vmess, x-origin: sing-box}\n  - {name: x, type: X-Native}\n",
        );
        assert_eq!(
            find_extensions(&config, &["naive", "x-native"]),
            vec![
                Extension::UnsupportedNode {
                    name: "n".to_owned(),
                    node_type: "naive".to_owned()
                },
                Extension::NodeVariants {
                    name: "v".to_owned()
                },
                Extension::NodeVariants {
                    name: "o".to_owned()
                },
                Extension::UnsupportedNode {
                    name: "x".to_owned(),
                    node_type: "X-Native".to_owned()
                },
            ]
        );
        assert_eq!(find_extensions(&config, &["x-native"]).len(), 3);
    }

    #[test]
    fn text_without_needles_is_never_parsed() {
        let before = parse_counter::get();
        let plain = "proxies:\n  - {name: a, type: ss}\nrules: [MATCH,DIRECT]\n";
        assert!(find_extensions_in_text(plain, &["naive", "x-native"]).is_empty());
        assert!(find_extensions_in_text("not: [valid", &["naive"]).is_empty());
        let fixture =
            include_str!("../../../apps/desktop/src-tauri/src/core/testdata/bpb_normal_clash.json");
        assert!(find_extensions_in_text(fixture, &["naive", "x-native"]).is_empty());
        for size in [100 * 1024, 5 * 1024 * 1024] {
            let line = "  - {name: node, type: ss, server: example.test, port: 443}\n";
            let text = format!("proxies:\n{}", line.repeat(size / line.len()));
            assert!(find_extensions_in_text(&text, &["naive", "x-native"]).is_empty());
        }
        assert_eq!(parse_counter::get(), before);
    }

    #[test]
    fn escaped_keys_aliases_and_merges_are_resolved_like_the_sanitizer() {
        for text in [
            r#"proxies: [{name: a, type: "na\u0069ve"}]"#,
            r#"proxies: [{name: a, "\x78-origin": local}]"#,
            r#"proxies: [{name: a, "x-\U00000076ariants": {}}]"#,
            "proxies: [{name: a, type: \"na\\\nive\"}]",
            "alias: &a {name: a, type: naive}\nproxies: [*a]",
            "node: &n {type: naive}\n<<: !custom {proxies: [{name: a, <<: [*n]}]}",
            "<<: {proxies: [{name: a, <<: {x-origin: local}}]}",
        ] {
            assert_eq!(find_extensions_in_text(text, &["naive"]).len(), 1, "{text}");
        }
        for text in [
            "# naive x-native x-origin x-variants\nproxies: []",
            "proxies: [{name: a, <<: {type: naive}, type: ss}]",
            "<<: {proxies: [{type: naive}]}\nproxies: []",
        ] {
            assert!(
                find_extensions_in_text(text, &["naive", "x-native"]).is_empty(),
                "{text}"
            );
        }
    }

    #[test]
    fn needles_are_confirmed_by_parsing() {
        let before = parse_counter::get();
        // The word appears only in a node name: parsed, but not an extension.
        let false_hit = "proxies:\n  - {name: naive-fan, type: ss}\n";
        assert!(find_extensions_in_text(false_hit, &["naive"]).is_empty());
        let real = "proxies:\n  - {name: n, type: NAIVE}\n";
        assert_eq!(find_extensions_in_text(real, &["naive"]).len(), 1);
        assert_eq!(parse_counter::get(), before + 2);
        assert!(may_contain_extensions("x-origin: sing-box", &[]));
        assert!(!may_contain_extensions("mode: rule", &[]));
    }
}
