//! Resolve the source graph before invoking the converter. Fixed-width private
//! tags keep user names out of gRPC and remove Xray prefix ambiguity. Only the
//! temporary submorph copy is rewritten. No settings are inferred from logs.
use super::control::Group;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use submorph::{model::GroupKind, Config, XrayVersion};

// Only this unconditional firewall is equivalent to blackhole. A plain
// freedom outbound, even one tagged REJECT, would send traffic directly.
pub(super) fn reject_outbound(version: XrayVersion) -> Value {
    if version >= XrayVersion::V26_12_22 {
        json!({
            "tag":"REJECT", "protocol":"freedom",
            "settings":{"firewall":[{"action":"block", "delay":0, "logLevel":"none"}]}
        })
    } else {
        json!({"tag":"REJECT", "protocol":"blackhole"})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Issue {
    Name,
    UnsupportedGroup(usize),
    InvalidChoice(usize),
    InvalidMember(usize),
    Recursive(usize),
    Expansion,
    Detour(usize),
    Rule(usize),
    Delivery,
}

/// Source indices are scoped to the exact prepared revision. No numeric index
/// from a previous revision can be carried into this projection by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    Direct,
    Reject,
    Node(usize),
    Balancer(usize),
}
impl Target {
    #[must_use]
    pub fn tag(self) -> String {
        match self {
            Self::Direct => "DIRECT".to_owned(),
            Self::Reject => "REJECT".to_owned(),
            Self::Node(i) => format!("zn{i:016x}"),
            Self::Balancer(i) => format!("zg{i:016x}"),
        }
    }
}

/// Only a true balancer has a possible live control. Even then both the
/// delivered JSON and a fresh peer observation must prove its membership.
pub enum Selection {
    Static { selected: usize },
    Single,
    Balancer { members: Vec<Target> },
}

pub struct Projection {
    pub groups: Vec<Selection>,
    pub rules: Vec<Target>,
    pub detours: Vec<Option<usize>>,
}

struct Graph<'a> {
    config: &'a Config,
    names: BTreeMap<&'a str, Target>,
    choices: &'a BTreeMap<usize, usize>,
    visiting: BTreeSet<usize>,
    resolved: BTreeMap<usize, (Target, Selection)>,
    remaining: usize,
}

impl Graph<'_> {
    fn resolve(&mut self, name: &str, unknown: Issue) -> Result<Target, Issue> {
        let item = *self.names.get(name).ok_or(unknown)?;
        let Target::Balancer(index) = item else {
            return Ok(item);
        };
        if let Some((target, _)) = self.resolved.get(&index) {
            return Ok(*target);
        }
        if self.visiting.len() >= 64 || !self.visiting.insert(index) {
            return Err(Issue::Recursive(index));
        }
        let group = self.config.groups.get(index).ok_or(Issue::Name)?;
        if !group.use_providers.is_empty()
            || group.filter.is_some()
            || group.exclude_filter.is_some()
            || group.exclude_type.is_some()
            || group.include_all
            || group.include_all_providers
            || group.include_all_proxies
            || !group.extra.is_empty()
        {
            return Err(Issue::UnsupportedGroup(index));
        }
        let invalid = Issue::InvalidMember(index);
        let mut seen = BTreeSet::new();
        let mut targets = Vec::new();
        for member in &group.members {
            self.remaining = self.remaining.checked_sub(1).ok_or(Issue::Expansion)?;
            if !seen.insert(member) {
                return Err(invalid);
            }
            targets.push(self.resolve(member, invalid)?);
        }
        if targets.is_empty() {
            return Err(invalid);
        }
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "deny all unverified submorph group types"
        )]
        let (target, selection) = match &group.kind {
            GroupKind::Select => {
                let selected = self.choices.get(&index).copied().unwrap_or(0);
                let target = *targets.get(selected).ok_or(Issue::InvalidChoice(index))?;
                (target, Selection::Static { selected })
            }
            GroupKind::LoadBalance { .. } | GroupKind::UrlTest => {
                if self.choices.contains_key(&index) {
                    return Err(Issue::InvalidChoice(index));
                }
                let mut unique = BTreeSet::new();
                let mut members = Vec::new();
                for entry in targets {
                    let items = if let Target::Balancer(inner) = entry {
                        let Some((_, Selection::Balancer { members: nested })) =
                            self.resolved.get(&inner)
                        else {
                            return Err(invalid);
                        };
                        nested.as_slice()
                    } else {
                        std::slice::from_ref(&entry)
                    };
                    self.remaining = self
                        .remaining
                        .checked_sub(items.len())
                        .ok_or(Issue::Expansion)?;
                    for &leaf in items {
                        if unique.insert(leaf) {
                            members.push(leaf);
                        }
                    }
                }
                match members.as_slice() {
                    [] => return Err(invalid),
                    [only] => (*only, Selection::Single),
                    _ => (item, Selection::Balancer { members }),
                }
            }
            _ => return Err(Issue::UnsupportedGroup(index)),
        };
        self.visiting.remove(&index);
        self.resolved.insert(index, (target, selection));
        Ok(target)
    }
}

impl Projection {
    /// Validate even unselected members. A broken selection must not trigger
    /// the converter's empty-group DIRECT fallback. Do not mutate on failure.
    pub fn project(config: &mut Config, choices: &BTreeMap<usize, usize>) -> Result<Self, Issue> {
        if let Some((&invalid, _)) = choices
            .last_key_value()
            .filter(|(i, _)| **i >= config.groups.len())
        {
            return Err(Issue::InvalidChoice(invalid));
        }
        let mut names = BTreeMap::from([("DIRECT", Target::Direct), ("REJECT", Target::Reject)]);
        let nodes = config
            .proxies
            .iter()
            .enumerate()
            .map(|(i, p)| (p.name.as_str(), Target::Node(i)));
        let groups = config
            .groups
            .iter()
            .enumerate()
            .map(|(i, g)| (g.name.as_str(), Target::Balancer(i)));
        for (name, item) in nodes.chain(groups) {
            if name.trim().is_empty()
                || name.chars().any(char::is_control)
                || matches!(
                    name.to_ascii_uppercase().as_str(),
                    "DIRECT"
                        | "REJECT"
                        | "REJECT-DROP"
                        | "REJECT-NO-DROP"
                        | "REJECT-TINYGIF"
                        | "PASS"
                        | "COMPATIBLE"
                        | "GLOBAL"
                )
                || names.insert(name, item).is_some()
            {
                return Err(Issue::Name);
            }
        }
        let mut graph = Graph {
            config,
            names,
            choices,
            visiting: BTreeSet::new(),
            resolved: BTreeMap::new(),
            remaining: 100_000,
        };
        for group in &config.groups {
            graph.resolve(&group.name, Issue::Name)?;
        }
        let mut detours = Vec::new();
        for (i, node) in config.proxies.iter().enumerate() {
            let hop = match node.dial.detour.as_deref() {
                None => None,
                Some(name) => match graph.resolve(name, Issue::Detour(i))? {
                    Target::Node(slot) => Some(slot),
                    Target::Direct | Target::Reject | Target::Balancer(_) => {
                        return Err(Issue::Detour(i))
                    }
                },
            };
            detours.push(hop);
        }
        for (i, hop) in detours.iter().enumerate() {
            let mut next = *hop;
            let mut seen = BTreeSet::from([i]);
            while let Some(slot) = next {
                if seen.len() >= 64 || !seen.insert(slot) {
                    return Err(Issue::Detour(i));
                }
                next = *detours.get(slot).ok_or(Issue::Detour(i))?;
            }
        }
        let rules = config
            .rules
            .iter()
            .enumerate()
            .map(|(i, r)| graph.resolve(&r.target, Issue::Rule(i)))
            .collect::<Result<Vec<_>, _>>()?;
        // Rewrite only the disposable IR, leaving the original names and
        // member order available to the preview and future re-renders.
        let mut projected = Vec::new();
        for (index, (_, selection)) in graph.resolved {
            let original = config.groups.get(index).ok_or(Issue::Name)?;
            let mut group = original.clone();
            group.name = Target::Balancer(index).tag();
            group.members = match &selection {
                Selection::Static { selected } => {
                    let name = original
                        .members
                        .get(*selected)
                        .ok_or(Issue::InvalidChoice(index))?;
                    vec![graph.names.get(name.as_str()).ok_or(Issue::Name)?.tag()]
                }
                // Expand the already audited members exactly once. Letting
                // the converter do another recursive expansion both emits
                // a loss diagnostic and can choose a different member order.
                Selection::Balancer { members } => {
                    members.iter().copied().map(Target::tag).collect()
                }
                Selection::Single => original
                    .members
                    .iter()
                    .map(|m| {
                        graph
                            .names
                            .get(m.as_str())
                            .copied()
                            .map(Target::tag)
                            .ok_or(Issue::Name)
                    })
                    .collect::<Result<_, _>>()?,
            };
            projected.push((group, selection));
        }
        let (working, groups) = projected.into_iter().unzip();
        config.groups = working;
        for (i, (node, hop)) in config.proxies.iter_mut().zip(&detours).enumerate() {
            node.name = Target::Node(i).tag();
            node.dial.detour = hop.map(|slot| Target::Node(slot).tag());
        }
        for (rule, target) in config.rules.iter_mut().zip(&rules) {
            rule.target = target.tag();
        }
        Ok(Self {
            groups,
            rules,
            detours,
        })
    }

    /// Audit against the delivered array, including all actual handlers,
    /// selector order and the first-member fallback used when none is live.
    pub fn bind(
        &self,
        output: &Value,
        version: XrayVersion,
    ) -> Result<BTreeMap<usize, Group>, Issue> {
        let invalid = Issue::Delivery;
        let outbounds = output
            .get("outbounds")
            .and_then(Value::as_array)
            .ok_or(invalid)?;
        let mut expected: BTreeMap<_, _> = self
            .detours
            .iter()
            .enumerate()
            .map(|(i, via)| {
                (
                    Target::Node(i).tag(),
                    via.map(|slot| Target::Node(slot).tag()),
                )
            })
            .collect();
        let mut names = BTreeSet::new();
        for node in outbounds {
            let tag = node.get("tag").and_then(Value::as_str).ok_or(invalid)?;
            if !names.insert(tag.to_owned()) {
                return Err(invalid);
            }
            let protocol = node
                .get("protocol")
                .and_then(Value::as_str)
                .ok_or(invalid)?;
            let via = match (tag, protocol) {
                ("DIRECT", "freedom") => None,
                ("REJECT", _) if node == &reject_outbound(version) => None,
                (_, "freedom" | "blackhole" | "dns" | "loopback") => return Err(invalid),
                _ => expected.remove(tag).ok_or(invalid)?,
            };
            if node.get("proxySettings").is_some()
                || node.pointer("/streamSettings/sockopt/dialerProxy")
                    != via.map(Value::String).as_ref()
            {
                return Err(invalid);
            }
        }
        if !expected.is_empty() || !names.contains("DIRECT") || !names.contains("REJECT") {
            return Err(invalid);
        }
        let mut balancers = BTreeMap::new();
        if let Some(items) = output.pointer("/routing/balancers") {
            for item in items.as_array().ok_or(invalid)? {
                let tag = item.get("tag").and_then(Value::as_str).ok_or(invalid)?;
                if balancers.insert(tag, item).is_some() {
                    return Err(invalid);
                }
            }
        }
        let handlers = Arc::new(names);
        let mut controls = BTreeMap::new();
        for (i, selection) in self.groups.iter().enumerate() {
            let Selection::Balancer { members } = selection else {
                continue;
            };
            let tag = Target::Balancer(i).tag();
            let actual = balancers.remove(tag.as_str()).ok_or(invalid)?;
            let tags: Vec<_> = members.iter().copied().map(Target::tag).collect();
            let selectors = actual
                .get("selector")
                .and_then(Value::as_array)
                .ok_or(invalid)?;
            let fallback = actual.get("fallbackTag");
            let unprobed = output.get("observatory").is_none()
                && actual.pointer("/strategy/type").and_then(Value::as_str) == Some("roundRobin");
            if !selectors
                .iter()
                .map(Value::as_str)
                .eq(tags.iter().map(|s| Some(s.as_str())))
                || if unprobed {
                    fallback.is_some()
                } else {
                    fallback.and_then(Value::as_str) != tags.first().map(String::as_str)
                }
            {
                return Err(invalid);
            }
            controls.insert(
                i,
                Group::shared(tag, tags, Arc::clone(&handlers)).ok_or(invalid)?,
            );
        }
        if !balancers.is_empty() {
            return Err(invalid);
        }
        Ok(controls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use submorph::{model::SourceFormat, ConvertOptions};

    const SOURCE: &str = r"
proxies:
  - {name: a, type: socks5, server: 192.0.2.1, port: 1080}
  - {name: aa, type: socks5, server: 192.0.2.2, port: 1081}
  - {name: leaf, type: socks5, server: 192.0.2.3, port: 1082, dialer-proxy: Pick}
proxy-groups:
  - {name: Pick, type: select, proxies: [a, aa]}
  - {name: Pair, type: load-balance, strategy: round-robin, proxies: [Pick, leaf]}
  - {name: Combined, type: load-balance, strategy: round-robin, proxies: [Pair, a]}
rules:
  - DOMAIN,static.invalid,Pick
  - DOMAIN,deny.invalid,REJECT
  - MATCH,Combined
";

    fn profile(text: &str) -> Result<Config, &'static str> {
        // Inspect the canonical graph before any subscription repair can
        // silently discard an unresolved reference or duplicate.
        let (document, warnings) = submorph::yaml::parse(text, submorph::yaml::Limits::default())
            .map_err(|_error| "parse")?;
        let mut diagnostics = submorph::Diagnostics::default();
        let config =
            submorph::input::clash::from_value(document, SourceFormat::ClashYaml, &mut diagnostics);
        if !warnings.is_empty() || !diagnostics.items.is_empty() {
            return Err("unexpected repair");
        }
        Ok(config)
    }

    fn render(config: &Config) -> Result<Value, &'static str> {
        let target = submorph::target_by_id("xray").ok_or("missing renderer")?;
        let mut options = ConvertOptions::default();
        options.add_defaults = false;
        let converted = submorph::convert_config(
            config,
            submorph::Diagnostics::default(),
            target.as_ref(),
            &options,
        );
        serde_json::from_str(&converted.output).map_err(|_error| "json")
    }

    #[test]
    fn rerender_binds_prefixes_nested_members_and_the_actual_dialer() -> Result<(), &'static str> {
        let source = profile(SOURCE)?;
        for selected in [0, 1] {
            let mut working = source.clone();
            let projection = Projection::project(&mut working, &BTreeMap::from([(0, selected)]))
                .map_err(|_issue| "graph")?;
            assert_eq!(
                projection.rules,
                [Target::Node(selected), Target::Reject, Target::Balancer(2)]
            );
            assert_eq!(projection.detours, [None, None, Some(selected)]);
            let mut output = render(&working)?;
            let chosen = Target::Node(selected).tag();
            assert_eq!(
                output
                    .pointer("/routing/rules/0/outboundTag")
                    .and_then(Value::as_str),
                Some(chosen.as_str())
            );
            assert_eq!(
                output
                    .pointer("/outbounds/2/streamSettings/sockopt/dialerProxy")
                    .and_then(Value::as_str),
                Some(chosen.as_str())
            );
            assert_eq!(
                projection
                    .verify_rules(&source.rules, &output)
                    .map_err(|_issue| "rules")?,
                [(0, 0), (1, 1), (2, 2)]
            );
            let controls = projection
                .bind(&output, XrayVersion::default())
                .map_err(|_issue| "bind")?;
            assert!(controls.keys().copied().eq([1, 2]));
            for pointer in [
                "/routing/balancers/0/selector/0",
                "/routing/balancers/0/fallbackTag",
                "/outbounds/0/tag",
                "/outbounds/2/streamSettings/sockopt/dialerProxy",
            ] {
                let field = output.pointer_mut(pointer).ok_or("missing field")?;
                let original = field.take();
                *field = Value::from("DIRECT");
                assert!(projection.bind(&output, XrayVersion::default()).is_err());
                *output.pointer_mut(pointer).ok_or("missing field")? = original;
            }
        }
        assert_eq!(source.groups.first().ok_or("first")?.members, ["a", "aa"]);
        Ok(())
    }

    #[test]
    fn compact_rules_keep_sources_rejection_and_explicit_final() -> Result<(), &'static str> {
        let input = SOURCE.replace(
            "  - MATCH,Combined",
            "  - DOMAIN-SUFFIX,blocked.invalid,REJECT
  - MATCH,DIRECT",
        );
        let source = profile(&input)?;
        let mut working = source.clone();
        let projection =
            Projection::project(&mut working, &BTreeMap::new()).map_err(|_issue| "projection")?;
        let mut output = render(&working)?;
        assert_eq!(
            projection.verify_rules(&source.rules, &output),
            Ok(vec![(0, 0), (1, 2), (3, 3)])
        );
        for (path, replacement) in [
            ("/routing/rules/1/outboundTag", "DIRECT"),
            ("/routing/rules/1/domain/1", "full:blocked.invalid"),
            ("/routing/rules/2/network", "tcp"),
            ("/routing/domainStrategy", "IPOnDemand"),
        ] {
            let field = output.pointer_mut(path).ok_or("field")?;
            let old = field.take();
            *field = Value::from(replacement);
            assert!(projection.verify_rules(&source.rules, &output).is_err());
            *output.pointer_mut(path).ok_or("field")? = old;
        }
        output
            .pointer_mut("/routing/rules")
            .and_then(Value::as_array_mut)
            .ok_or("rules")?
            .pop();
        assert!(projection.verify_rules(&source.rules, &output).is_err());
        Ok(())
    }

    #[test]
    fn invalid_edges_do_not_mutate_the_source_or_fall_back_to_direct() -> Result<(), &'static str> {
        for change in ["[a, Pick]", "[missing, aa]", "[a, a]", "[]", "[leaf, a]"] {
            let mut config = profile(&SOURCE.replace("[a, aa]", change))?;
            assert!(Projection::project(&mut config, &BTreeMap::new()).is_err());
            assert_eq!(config.proxies.first().ok_or("node")?.name, "a");
        }
        for choice in [(0, 2), (1, 0), (3, 0)] {
            let mut config = profile(SOURCE)?;
            assert!(matches!(
                Projection::project(&mut config, &BTreeMap::from([choice])),
                Err(Issue::InvalidChoice(_))
            ));
        }
        Ok(())
    }
}
