//! Import only verified node edits from an optional second answer. The merge
//! provides endpoint and chain correspondence. It never supplies the base
//! document or the fields of an existing node.
mod edits;
mod import;
pub use import::managed_subscription;

use crate::bridge::{Assignment, BridgeIssue, BridgePlan, SourceId};
use serde_yaml::{Mapping, Value};
use std::collections::{BTreeMap, BTreeSet};
use submorph::model::{Config, Protocol, Proxy, SourceFormat};
use submorph::value::Value as Field;

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, thiserror::Error,
)]
#[serde(rename_all = "camelCase")]
pub enum Issue {
    #[error("invalid primary subscription")]
    Primary,
    #[error("invalid secondary subscription")]
    Secondary,
    #[error("ambiguous node or chain")]
    Conflict,
    #[error("cannot preserve source layout")]
    Layout,
    #[error("node form did not round-trip")]
    Replay,
}

/// An independently accepted, sanitized first answer. Construct before
/// requesting the optional answer to prevent promotion of the second source.
pub struct Base {
    text: String,
    root: Value,
    config: Config,
    federation: Option<Federation>,
}

struct Federation {
    primary: crate::Mihomo,
    before: Result<BTreeMap<SourceId, Assignment>, BridgeIssue>,
}

impl Federation {
    fn verify(&self, document: &Value) -> Result<(), Issue> {
        let before = self.before.as_ref().map_err(|_issue| Issue::Conflict)?;
        let after = BridgePlan::classify_source(document, self.primary, true)
            .map_err(|_issue| Issue::Conflict)?;
        let adds_helper = after.iter().any(|(id, assignment)| {
            !before.contains_key(id) && matches!(assignment, Assignment::Helper { .. })
        });
        if before.iter().any(|(id, old)| after.get(id) != Some(old))
            || (adds_helper && !BridgePlan::supports_dial_gate(document))
            || after
                .values()
                .any(|assignment| matches!(assignment, Assignment::Unavailable { .. }))
        {
            return Err(Issue::Conflict);
        }
        Ok(())
    }
}

pub struct Graft {
    pub text: String,
    pub variants: usize,
    pub added: usize,
}

fn parse(text: &str, issue: Issue) -> Result<Config, Issue> {
    let opts = submorph::ParseOptions::default();
    let (mut config, mut report) = submorph::parse(text, &opts).map_err(|_error| issue)?;
    // submorph 0.1.3 drops PASS-RULE references. Replay Clash validation with
    // that name reserved only for fix_references, never in the source or merge.
    if config.source.family() == SourceFormat::ClashYaml
        && report.iter().any(|item| {
            matches!(
                item.kind,
                submorph::Kind::Invalid | submorph::Kind::FieldDropped
            )
        })
    {
        let source = config.source;
        let input = text.trim_start_matches('\u{feff}');
        let document = if source == SourceFormat::ClashJson {
            Field::from_json(&serde_json::from_str(input).map_err(|_error| issue)?)
        } else {
            submorph::yaml::parse(input, opts.yaml_limits)
                .map_err(|_error| issue)?
                .0
        };
        report = submorph::Diagnostics::default();
        config = submorph::input::clash::from_value(document, source, &mut report);
        let skipped = submorph::input::validate_proxies(&mut config, &mut report);
        let policy = Field::from_json(&serde_json::json!({
            "proxy-groups": [{"name": "PASS-RULE", "type": "select", "proxies": ["REJECT"]}]
        }));
        let mut placeholder = submorph::input::clash::from_value(policy, source, &mut report);
        config.groups.push(placeholder.groups.pop().ok_or(issue)?);
        submorph::input::fix_references(&mut config, &skipped, &mut report);
        config.groups.pop();
    }
    if report.has_errors()
        || report.iter().any(|item| {
            matches!(
                item.kind,
                submorph::Kind::Invalid | submorph::Kind::Renamed | submorph::Kind::FieldDropped
            )
        })
    {
        return Err(issue);
    }
    Ok(config)
}

fn checked(text: &str) -> Result<(Value, Config), Issue> {
    let root: Value = serde_yaml::from_str(text).map_err(|_error| Issue::Primary)?;
    let (mapping, _) =
        super::analyze_dependencies(&root, &[], &[]).map_err(|_impact| Issue::Primary)?;
    let config = parse(text, Issue::Primary)?;
    if config.source.family() != SourceFormat::ClashYaml || mapping.len() != config.proxies.len() {
        return Err(Issue::Primary);
    }
    let names: BTreeSet<_> = config
        .proxies
        .iter()
        .map(|p| p.name.as_str())
        .chain(config.groups.iter().map(|g| g.name.as_str()))
        .collect();
    if config.rules.iter().any(|rule| {
        !names.contains(rule.target.as_str())
            && rule.target != "GLOBAL"
            && !super::dependencies::BUILTINS.contains(&rule.target.as_str())
    }) {
        return Err(Issue::Primary);
    }
    Ok((root, config))
}

// A remote response cannot grant itself local file access, select a
// network interface or set a routing mark. A PEM field can also name a
// path, so the managed download path never accepts such credentials.
fn remote_node(proxy: &Proxy) -> bool {
    proxy.dial.interface.is_none()
        && proxy.dial.routing_mark.is_none()
        && proxy.tls.as_ref().is_none_or(|tls| {
            tls.client_cert.is_none() && tls.client_key.is_none() && tls.certificate.is_none()
        })
        && !matches!(
            proxy.protocol,
            Protocol::Ssh {
                private_key: Some(_),
                ..
            }
        )
        && proxy.extra.is_empty()
}

// A source index travels only in a disposable IR. Never read names from
// diagnostics or serialize merged nodes (which may contain inferred fields).
const INDEX: &str = "\0zephyr-source-index";
fn aligned(base: &Config, mut extra: Config) -> Result<Vec<(usize, Proxy)>, Issue> {
    if extra.proxies.is_empty()
        || base
            .proxies
            .iter()
            .chain(&extra.proxies)
            .any(|p| p.extra.iter().any(|(key, _)| key == INDEX))
    {
        return Err(Issue::Conflict);
    }
    let original = std::mem::take(&mut extra.proxies);
    let mut names = BTreeSet::new();
    for (index, proxy) in original.iter().enumerate() {
        if !remote_node(proxy)
            || proxy.name.trim().is_empty()
            || !names.insert(&proxy.name)
            || proxy.variants.is_some()
            || matches!(proxy.protocol, Protocol::Other { .. } | Protocol::Direct)
            || proxy.server.is_empty()
            || proxy.port == 0
        {
            return Err(Issue::Secondary);
        }
        let mut tracked = proxy.clone();
        tracked
            .extra
            .push((INDEX.to_owned(), Field::str(index.to_string())));
        extra.proxies.push(tracked);
    }
    // Providers, rules and groups of the second answer have no authority.
    extra.proxy_providers.clear();
    // Keep names reserved but never expand every group during the temporary
    // merge. Only the bounded source edits below may add group members.
    let mut skeleton = base.clone();
    for group in &mut skeleton.groups {
        group.members.clear();
    }
    let merged = submorph::merge::merge(
        vec![(1, skeleton), (2, extra)],
        &mut submorph::Diagnostics::default(),
    );
    let mut targets = BTreeMap::new();
    let mut pairs = Vec::new();
    for (slot, node) in merged.proxies.iter().enumerate() {
        let Some((_, marker)) = node.extra.iter().find(|(key, _)| key == INDEX) else {
            continue;
        };
        let index = marker
            .as_string()
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or(Issue::Conflict)?;
        let source = original.get(index).ok_or(Issue::Conflict)?;
        if targets.insert(&source.name, &node.name).is_some() {
            return Err(Issue::Conflict);
        }
        pairs.push((slot, node, source));
    }
    if targets.len() != original.len() {
        return Err(Issue::Conflict);
    }
    pairs
        .into_iter()
        .map(|(slot, node, source)| {
            let mut proxy = source.clone();
            proxy.name.clone_from(&node.name);
            if let Some(name) = &source.dial.detour {
                proxy.dial.detour = Some((*targets.get(name).ok_or(Issue::Conflict)?).clone());
            }
            if proxy.dial.detour != node.dial.detour {
                return Err(Issue::Conflict);
            }
            Ok((slot, proxy))
        })
        .collect()
}

pub(super) fn proxy_value(proxy: &Proxy) -> Result<Value, Issue> {
    let fields = submorph::output::mihomo::proxy_map(proxy);
    let size = fields.len();
    let json = Field::Map(fields).to_json();
    if json.as_object().is_none_or(|map| {
        map.len() != size || super::VARIANT_KEYS.iter().any(|k| map.contains_key(*k))
    }) {
        return Err(Issue::Conflict);
    }
    serde_yaml::to_value(json).map_err(|_error| Issue::Replay)
}

fn diff(base: &Mapping, target: &Mapping, depth: usize) -> Result<Mapping, Issue> {
    if depth > 64 {
        return Err(Issue::Replay);
    }
    let mut patch = Mapping::new();
    for key in base.keys().filter(|key| !target.contains_key(*key)) {
        patch.insert(key.clone(), Value::Null);
    }
    for (key, value) in target {
        if base.get(key) == Some(value) {
            continue;
        }
        let next = match (base.get(key), value) {
            (Some(Value::Mapping(a)), Value::Mapping(b)) => Value::Mapping(diff(a, b, depth + 1)?),
            _ => value.clone(),
        };
        patch.insert(key.clone(), next);
    }
    Ok(patch)
}

impl Base {
    /// # Errors
    /// Reject malformed first answers and unresolved static dependencies.
    pub fn parse(text: String) -> Result<Self, Issue> {
        let (root, config) = checked(&text)?;
        Ok(Self {
            text,
            root,
            config,
            federation: None,
        })
    }

    /// Capture the original slots before requesting extra nodes. A structural
    /// issue can veto the optional merge, never the accepted first response.
    #[must_use]
    pub fn with_federation(mut self, primary: Option<crate::Mihomo>) -> Self {
        self.federation = primary.map(|kernel| Federation {
            primary: kernel,
            before: BridgePlan::classify_source(&self.root, kernel, true),
        });
        self
    }

    /// # Errors
    /// No partial document is returned if any edit cannot be proven safe.
    pub fn graft_variants(mut self, answer: &str) -> Result<Graft, Issue> {
        let extra = parse(answer, Issue::Secondary)?;
        let family = extra.source.family();
        if family == SourceFormat::SingBox {
            import::native_nodes(answer, &extra).map_err(|_issue| Issue::Secondary)?;
        }
        let pairs = aligned(&self.config, extra)?;
        let base_len = self.config.proxies.len();
        let mut changes = edits::Changes::default();
        let mut forms = Vec::new();
        let nodes = self
            .root
            .get_mut("proxies")
            .and_then(Value::as_sequence_mut)
            .ok_or(Issue::Layout)?;
        for (slot, proxy) in pairs {
            let mut target = proxy_value(&proxy)?;
            if slot >= base_len {
                if nodes.len() != slot {
                    return Err(Issue::Conflict);
                }
                target
                    .as_mapping_mut()
                    .ok_or(Issue::Replay)?
                    .insert("x-origin".into(), family.id().into());
                nodes.push(target.clone());
                changes.added.push(target);
            } else {
                let base = self.config.proxies.get(slot).ok_or(Issue::Conflict)?;
                let node = nodes.get_mut(slot).ok_or(Issue::Conflict)?;
                if node.get("name").and_then(Value::as_str) != Some(proxy.name.as_str())
                    || super::VARIANT_KEYS
                        .iter()
                        .any(|key| node.get(*key).is_some())
                {
                    return Err(Issue::Conflict);
                }
                if proxy_value(base)? == target {
                    continue;
                }
                if family == SourceFormat::ClashYaml {
                    return Err(Issue::Conflict);
                }
                let map = node.as_mapping_mut().ok_or(Issue::Conflict)?;
                let patch = diff(map, target.as_mapping().ok_or(Issue::Replay)?, 0)?;
                let mut variants = Mapping::new();
                variants.insert(family.id().into(), Value::Mapping(patch));
                let value = Value::Mapping(variants);
                map.insert("x-variants".into(), value.clone());
                if super::target_form(node, family.id()).as_deref() != Some(&target) {
                    return Err(Issue::Replay);
                }
                changes.variants.insert(slot, value);
            }
            forms.push((slot, proxy));
        }
        if forms.is_empty() {
            return Ok(Graft {
                text: self.text,
                variants: 0,
                added: 0,
            });
        }
        changes.extend_groups(&mut self.root, &self.config)?;
        let text = changes.apply(&self.text)?;
        let (root, config) = checked(&text).map_err(|_error| Issue::Replay)?;
        let mut clean = root.clone();
        zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub(&mut clean, false);
        if root != self.root || clean != root {
            return Err(Issue::Replay);
        }
        if let Some(policy) = &self.federation {
            policy.verify(&root)?;
        }
        for (slot, expected) in forms {
            let node = config.proxies.get(slot).ok_or(Issue::Replay)?;
            let form = if slot >= base_len {
                node
            } else {
                node.variants
                    .as_ref()
                    .and_then(|variants| variants.others.iter().find(|(f, _)| *f == family))
                    .map(|(_, proxy)| proxy)
                    .ok_or(Issue::Replay)?
            };
            if proxy_value(form)? != proxy_value(&expected)? {
                return Err(Issue::Replay);
            }
        }
        Ok(Graft {
            text,
            variants: changes.variants.len(),
            added: changes.added.len(),
        })
    }
}

#[cfg(test)]
mod tests;
