//! Selection receipts use source names, never the private tags or indices of
//! the old projection. Retain no node credentials or second copy of the IR.
use super::{BTreeMap, Config, GroupKind, Sha256, Yaml};
use sha2::Digest as _;
use std::collections::BTreeSet;

#[derive(PartialEq, Eq)]
pub struct StaticPaths {
    selected: BTreeMap<String, String>,
    nodes: BTreeMap<String, [u8; 32]>,
    balancers: BTreeMap<String, Vec<String>>,
}

impl StaticPaths {
    pub(super) fn capture(
        config: &Config,
        doc: &Yaml,
        choices: &BTreeMap<usize, usize>,
    ) -> Option<Self> {
        let mut selected = BTreeMap::new();
        let mut pending = Vec::new();
        let mut dynamic = BTreeMap::new();
        for (index, group) in config.groups.iter().enumerate() {
            if matches!(group.kind, GroupKind::Select) {
                let position = choices.get(&index).copied().unwrap_or(0);
                let member = group.members.get(position)?;
                selected.insert(group.name.clone(), member.clone());
                pending.push(member.as_str());
            } else {
                dynamic.insert(group.name.as_str(), &group.members);
            }
        }
        let proxies: BTreeMap<_, _> = config
            .proxies
            .iter()
            .enumerate()
            .map(|(i, proxy)| (proxy.name.as_str(), (i, proxy)))
            .collect();
        let mut nodes = BTreeMap::new();
        let mut balancers = BTreeMap::new();
        let mut visited = BTreeSet::new();
        // All static groups are already roots. Follow the rest of their graph
        // once, including every potential winner and every node's dialer.
        while let Some(name) = pending.pop() {
            if !visited.insert(name)
                || selected.contains_key(name)
                || matches!(name, "DIRECT" | "REJECT")
            {
                continue;
            }
            if let Some(&members) = dynamic.get(name) {
                pending.extend(members.iter().map(String::as_str));
                balancers.insert(name.to_owned(), members.clone());
            } else {
                let &(index, proxy) = proxies.get(name)?;
                let raw = doc.get("proxies")?.get(index)?;
                if raw.get("name")?.as_str()? != name {
                    return None;
                }
                let bytes = serde_yaml::to_string(raw).ok()?;
                nodes.insert(name.to_owned(), Sha256::digest(bytes.as_bytes()).into());
                pending.extend(proxy.dial.detour.as_deref());
            }
        }
        Some(Self {
            selected,
            nodes,
            balancers,
        })
    }

    /// Only a new, fully audited candidate may attest the remapped paths.
    #[must_use]
    pub fn retained_by(&self, next: &Self) -> bool {
        self.selected
            .iter()
            .all(|(k, v)| next.selected.get(k) == Some(v))
            && self.nodes.iter().all(|(k, v)| next.nodes.get(k) == Some(v))
            && self
                .balancers
                .iter()
                .all(|(k, v)| next.balancers.get(k) == Some(v))
    }

    /// Resolve by name in the new source. The normal projection rejects
    /// collisions, unsupported group kinds and recursive or invalid paths.
    #[must_use]
    pub fn refresh_input(
        &self,
        effective: &str,
        speed: Option<&crate::mihomo::SpeedTest<'_>>,
    ) -> Option<(String, u16, BTreeMap<usize, usize>)> {
        let (doc, mixed) = super::profile::document(effective, speed)?;
        if crate::mihomo::configured_mode(doc.as_mapping()?)? != crate::control::Mode::Rule {
            return None;
        }
        let mut pending = self.selected.clone();
        let mut pins = BTreeMap::new();
        if let Some(groups) = doc.get("proxy-groups") {
            for (index, group) in groups.as_sequence()?.iter().enumerate() {
                let Some(member) = pending.remove(group.get("name")?.as_str()?) else {
                    continue;
                };
                if group.get("type")?.as_str()? != "select" {
                    return None;
                }
                let members = group.get("proxies")?.as_sequence()?;
                let pos = members.iter().position(|v| v.as_str() == Some(&member))?;
                pins.insert(index, pos);
            }
        }
        if !pending.is_empty() {
            return None;
        }
        Some((super::profile::serialize(&doc)?, mixed, pins))
    }
}
