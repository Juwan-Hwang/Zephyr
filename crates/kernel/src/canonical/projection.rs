//! A checked, in-memory projection for the Mihomo family. The caller retains
//! the canonical input. Only a successful derivation contains new bytes.

use std::collections::BTreeSet;

use serde_yaml::{Mapping, Value};
use zephyr_core::config::sanitizer::{
    merged_mapping_get, merged_mapping_get_mut, remove_keys_resolved,
};

use super::{analyze_dependencies, find_extensions, parse_candidate, NodeMapping, VARIANT_KEYS};
use crate::render::{DiagKind, KernelDiagnostic, Severity};
use crate::{Canonical, Impact, ImpactCode, Mihomo, RenderReport, SourceRef};

// Deliberately no Debug: derived bytes may contain credentials.
pub enum Projection {
    Identity,
    Derived {
        bytes: Vec<u8>,
        mapping: Vec<NodeMapping>,
        report: RenderReport,
    },
    Blocked {
        report: RenderReport,
    },
}

fn blocked(impact: Impact) -> Projection {
    Projection::Blocked {
        report: RenderReport {
            diagnostics: vec![KernelDiagnostic {
                severity: Severity::Error,
                kind: DiagKind::Unsupported,
                location: "canonical".to_owned(),
                message: "Cannot prove that the original traffic policy is preserved".to_owned(),
            }],
            impacts: vec![impact],
        },
    }
}

fn invalid() -> Projection {
    blocked(Impact {
        source: SourceRef::Section {
            name: "canonical".to_owned(),
        },
        code: ImpactCode::PathUnknown,
        object: "canonical".to_owned(),
        original_behavior: "canonical policy".to_owned(),
        target_behavior: "unverified projection".to_owned(),
        blocked: true,
        repair: Some("check YAML syntax and merge keys".to_owned()),
    })
}

impl Mihomo {
    /// Check the proposed projection without writing a file or changing the
    /// running instance. None means no reliable selection snapshot is available;
    /// in that case removing even a non-default group member is unsafe.
    #[must_use]
    pub fn project(
        self,
        canonical: Canonical<'_>,
        selections: Option<&[(&str, &str)]>,
    ) -> Projection {
        let unsupported = self.unsupported_proxy_types();
        let parsed;
        let source = match canonical {
            Canonical::Parsed(value) => value,
            Canonical::Text(text) => match parse_candidate(text, unsupported) {
                Ok(None) => return Projection::Identity,
                Ok(Some(value)) => {
                    parsed = value;
                    &parsed
                }
                Err(_) => return invalid(),
            },
        };
        if find_extensions(source, unsupported).is_empty() {
            return Projection::Identity;
        }
        let (mapping, impacts) =
            match analyze_dependencies(source, unsupported, selections.unwrap_or_default()) {
                Ok(result) => result,
                Err(impact) => return blocked(*impact),
            };
        let mut report = RenderReport {
            diagnostics: Vec::new(),
            impacts,
        };
        let mut output = source.clone();
        if strip(&mut output, &mapping, &mut report, selections.is_some()).is_none() {
            return invalid();
        }
        let Ok(text) = serde_yaml::to_string(&output) else {
            return invalid();
        };
        let Ok(delivered) = serde_yaml::from_str::<Value>(&text) else {
            return invalid();
        };
        // The only mutations above are node metadata and approved removals.
        // Check every other field, including ordered rules and host injections,
        // after serialization, not just the list of surviving outbound tags.
        if delivered != output || !find_extensions(&delivered, unsupported).is_empty() {
            return invalid();
        }
        Projection::Derived {
            bytes: text.into_bytes(),
            mapping,
            report,
        }
    }
}

fn stripped(index: usize, message: &str) -> KernelDiagnostic {
    KernelDiagnostic {
        severity: Severity::Info,
        kind: DiagKind::Stripped,
        location: format!("proxies[{index}]"),
        message: message.to_owned(),
    }
}

fn strip(
    output: &mut Value,
    mapping: &[NodeMapping],
    report: &mut RenderReport,
    known_selections: bool,
) -> Option<()> {
    let root = output.as_mapping_mut()?;
    let nodes = merged_mapping_get_mut(root, "proxies", 0)?.as_sequence_mut()?;
    if nodes.len() != mapping.len() {
        return None;
    }
    let mut dropped = BTreeSet::new();
    let mut output_index = 0;
    for (mut node, item) in std::mem::take(nodes).into_iter().zip(mapping) {
        let SourceRef::Proxy { index, name } = &item.source else {
            return None;
        };
        let Some(target) = item.target_index else {
            dropped.insert(name.as_str());
            report
                .diagnostics
                .push(stripped(*index, "Unavailable outbound removed"));
            continue;
        };
        let map = node.as_mapping_mut()?;
        if output_index != target || merged_mapping_get(map, "name", 0)?.as_str()? != name {
            return None;
        }
        if VARIANT_KEYS
            .iter()
            .any(|key| merged_mapping_get(map, key, 0).is_some())
        {
            strip_variants(map, 0)?;
            report
                .diagnostics
                .push(stripped(*index, "Other kernel metadata removed"));
        }
        nodes.push(node);
        output_index += 1;
    }
    if !dropped.is_empty() {
        if let Some(groups) = merged_mapping_get_mut(root, "proxy-groups", 0) {
            for group in groups.as_sequence_mut()? {
                if let Some(members) = merged_mapping_get_mut(group.as_mapping_mut()?, "proxies", 0)
                {
                    let list = members.as_sequence_mut()?;
                    let before = list.len();
                    list.retain(|name| !name.as_str().is_some_and(|n| dropped.contains(n)));
                    if list.len() != before && (list.is_empty() || !known_selections) {
                        return None;
                    }
                }
            }
        }
    }
    Some(())
}

// Removing just the direct key could expose the same key in a merge source.
// Descend only through merges: nested protocol settings are opaque.
fn strip_variants(map: &mut Mapping, depth: usize) -> Option<()> {
    if depth > 100 {
        return None;
    }
    remove_keys_resolved(map, &VARIANT_KEYS);
    for (key, source) in map.iter_mut() {
        if key.as_str() == Some("<<") {
            if let Some(items) = source.as_sequence_mut() {
                for item in items {
                    strip_variants(item.as_mapping_mut()?, depth + 1)?;
                }
            } else {
                strip_variants(source.as_mapping_mut()?, depth + 1)?;
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::parse_counter;

    #[test]
    fn plain_identity_does_no_extra_parsing() {
        let before = parse_counter::get();
        let kernel = Mihomo::default();
        assert!(matches!(
            kernel.project(Canonical::Text("rules: ['MATCH,DIRECT']"), None),
            Projection::Identity
        ));
        assert_eq!(parse_counter::get(), before);
        // A candidate word in a comment is parsed once and then confirmed harmless.
        assert!(matches!(
            kernel.project(Canonical::Text("# naive\nmode: rule"), None),
            Projection::Identity
        ));
        assert_eq!(parse_counter::get(), before + 1);
    }

    #[test]
    fn strip_only_unavailable_nodes_and_variant_fields() -> Result<(), Box<dyn std::error::Error>> {
        let source: Value = serde_yaml::from_str(
            r"
proxies:
  - {name: lost, type: naive, x-origin: other}
  - name: keep
    <<: [{type: ss, x-variants: {other: {}}}, {x-origin: other}]
    x-origin: local
    options: {x-origin: nested}
proxy-groups: [{name: pick, type: select, proxies: [keep, lost]}]
rules: ['DOMAIN,private.test,REJECT', 'MATCH,pick']
dns: {enable: true}
tun: {enable: true}
",
        )?;
        let original = source.clone();
        let kernel = Mihomo::default();
        assert!(matches!(
            kernel.project(Canonical::Parsed(&source), None),
            Projection::Blocked { .. }
        ));
        let Projection::Derived {
            bytes,
            mapping,
            report,
        } = kernel.project(Canonical::Parsed(&source), Some(&[("pick", "keep")]))
        else {
            return Err("unexpected block".into());
        };
        let delivered: Value = serde_yaml::from_slice(&bytes)?;
        let expected: Value = serde_yaml::from_str(
            r"
proxies: [{name: keep, <<: [{type: ss}, {}], options: {x-origin: nested}}]
proxy-groups: [{name: pick, type: select, proxies: [keep]}]
rules: ['DOMAIN,private.test,REJECT', 'MATCH,pick']
dns: {enable: true}
tun: {enable: true}
",
        )?;
        assert_eq!(source, original);
        assert_eq!(delivered, expected);
        assert_eq!(mapping.len(), 2);
        assert_eq!(report.impacts.len(), 1);
        assert_eq!(report.diagnostics.len(), 2);
        Ok(())
    }

    #[test]
    fn blocked_projection_carries_no_bytes_or_resolver_body() -> serde_json::Result<()> {
        let source = "proxies: [{name: x, type: x-native, outbound: {password: hidden}}]\nrules: ['MATCH,x']";
        let result = Mihomo::default().project(Canonical::Text(source), None);
        assert!(
            matches!(result, Projection::Blocked { report } if !serde_json::to_string(&report)?.contains("hidden") && report.impacts.iter().any(|i| i.code == ImpactCode::RuleTargetLost))
        );
        Ok(())
    }
}
