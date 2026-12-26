//! Bind controller choices to a specific profile, provider and dial path.
//! Only a completed audit can issue a receipt. Never log or serialize it.
use super::{
    paths::{PathIssue, Selection, SelectionOrigin},
    post::Managed,
};
use crate::ImpactCode;
use serde_json::Value;
use serde_yaml::Value as Yaml;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};

type Identity = [u8; 32];

#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedSelection {
    group: String,
    member: String,
    origin: SelectionOrigin,
    identity: Option<Identity>,
}

impl VerifiedSelection {
    #[must_use]
    pub fn pair(&self) -> Selection<'_> {
        Selection {
            group: &self.group,
            member: &self.member,
            origin: self.origin,
        }
    }
}

struct Node {
    identity: Identity,
    members: BTreeSet<String>,
    next: Option<String>,
    automatic: bool,
    diagnostic: bool,
}

pub(super) struct Graph(BTreeMap<String, Node>);

fn digest(value: &impl serde::Serialize) -> Result<Identity, PathIssue> {
    let bytes = serde_json::to_vec(value).map_err(|_error| PathIssue::Graph)?;
    Ok(Sha256::digest(bytes).into())
}

const fn lost(index: usize) -> PathIssue {
    PathIssue::Selection(index, ImpactCode::SelectionLost)
}

impl Graph {
    // Called after edge, alias and cycle validation. Keep only opaque digests
    // of credentials and endpoint data, never a second subscription copy.
    pub(super) fn new(managed: &Managed) -> Result<Self, PathIssue> {
        let source = &managed.0.source;
        let expansion = &managed.0.expansion;
        let mut origins = BTreeMap::new();
        for (section, nodes) in ["proxies", "proxy-groups"]
            .into_iter()
            .filter_map(|key| source.get(key)?.as_sequence().map(|list| (key, list)))
        {
            for (index, item) in nodes.iter().enumerate() {
                let tag = item
                    .get("name")
                    .and_then(Yaml::as_str)
                    .ok_or(PathIssue::Graph)?;
                let provider = if section == "proxies" {
                    expansion
                        .origins
                        .get(&index)
                        .map(|id| expansion.sources.get(&id.provider).ok_or(PathIssue::Graph))
                        .transpose()?
                } else {
                    None
                };
                origins.insert(
                    tag,
                    (
                        section,
                        item.get("type"),
                        item.get("x-origin"),
                        item.get("dialer-proxy"),
                        provider,
                    ),
                );
            }
        }
        let mut graph = BTreeMap::new();
        for item in ["outbounds", "endpoints"]
            .into_iter()
            .filter_map(|key| managed.0.output.get(key)?.as_array())
            .flatten()
        {
            let tag = item
                .get("tag")
                .and_then(Value::as_str)
                .ok_or(PathIssue::Graph)?;
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .ok_or(PathIssue::Graph)?;
            let selectable = kind == "selector";
            let members = item
                .get("outbounds")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|v| v.as_str().map(str::to_owned).ok_or(PathIssue::Graph))
                .collect::<Result<BTreeSet<_>, _>>()?;
            let next = if selectable {
                item.get("default").or_else(|| item.pointer("/outbounds/0"))
            } else {
                item.get("detour")
            }
            .and_then(Value::as_str)
            .map(str::to_owned);
            // For selectors compare the chosen branch. A reorder of unrelated
            // members has no effect. Protocol payloads and private transports
            // are compared in full, including any explicit detour.
            let identity = digest(&(
                managed.profile_id(),
                tag,
                kind,
                origins.get(tag),
                (!selectable).then_some(item),
            ))?;
            graph.insert(
                tag.to_owned(),
                Node {
                    identity,
                    next,
                    automatic: !selectable && !members.is_empty(),
                    diagnostic: managed.2.is_some() && tag == super::speed::GROUP,
                    members,
                },
            );
        }
        Ok(Self(graph))
    }

    pub(super) fn record(
        &self,
        pairs: &[Selection<'_>],
    ) -> Result<Vec<VerifiedSelection>, PathIssue> {
        let mut choices = BTreeMap::new();
        for (index, pair) in pairs.iter().enumerate() {
            let node = self.0.get(pair.group).ok_or_else(|| lost(index))?;
            if !node.members.contains(pair.member)
                || (pair.requires_restore()
                    && (node.automatic || choices.insert(pair.group, pair.member).is_some()))
            {
                return Err(lost(index));
            }
        }
        let mut paths = BTreeMap::new();
        pairs
            .iter()
            .enumerate()
            .map(|(index, pair)| {
                let identity = if pair.requires_restore() {
                    Some(
                        self.path(pair.group, &choices, &mut paths)
                            .ok_or_else(|| lost(index))?,
                    )
                } else {
                    None
                };
                Ok(VerifiedSelection {
                    group: pair.group.to_owned(),
                    member: pair.member.to_owned(),
                    origin: pair.origin,
                    identity,
                })
            })
            .collect()
    }

    // Iterative, memoized traversal. A dynamic group has no proven stable
    // next hop. Refuse to restore through one without fresh path evidence.
    fn path<'a>(
        &'a self,
        root: &'a str,
        choices: &BTreeMap<&str, &'a str>,
        paths: &mut BTreeMap<&'a str, Identity>,
    ) -> Option<Identity> {
        let mut tag = root;
        let mut stack = Vec::new();
        let mut suffix = loop {
            if let Some(known) = paths.get(tag) {
                break *known;
            }
            let node = self.0.get(tag)?;
            if node.automatic || node.diagnostic || stack.len() >= self.0.len() {
                return None;
            }
            stack.push((tag, node.identity));
            let Some(next) = choices.get(tag).copied().or(node.next.as_deref()) else {
                break [0; 32];
            };
            tag = next;
        };
        for (name, identity) in stack.into_iter().rev() {
            suffix = Sha256::new()
                .chain_update(identity)
                .chain_update(suffix)
                .finalize()
                .into();
            paths.insert(name, suffix);
        }
        Some(suffix)
    }

    pub(super) fn verify(
        &self,
        pairs: &[Selection<'_>],
        prior: &[VerifiedSelection],
    ) -> Result<(), PathIssue> {
        let current = self.record(pairs)?;
        if let Some(index) = current.iter().zip(prior).position(|(a, b)| a != b) {
            return Err(lost(index));
        }
        Ok(())
    }
}

/// Read-only comparison of selector members. A matching name alone does
/// not issue a `VerifiedSelection` or authorize restoring a remote endpoint.
pub struct SelectorComparison {
    pub same: usize,
    pub changed: usize,
    pub missing: usize,
    pub unchecked: usize,
    pub revision: [u8; 32],
}

#[derive(serde::Deserialize)]
struct Readback {
    #[serde(deserialize_with = "crate::control::unique")]
    proxies: BTreeMap<String, Entry>,
}
#[derive(serde::Deserialize)]
struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    all: Option<Vec<String>>,
    now: Option<String>,
    fixed: Option<String>,
}

impl Graph {
    // Initial confirmation requires the delivered defaults. Subsequent
    // authenticated reads may reflect a manual selection. Both must prove
    // the same complete membership, including GLOBAL and nested selectors.
    fn read_groups(&self, body: &[u8], initial: bool) -> Option<Readback> {
        let live: Readback = serde_json::from_slice(body).ok()?;
        for (tag, node) in &self.0 {
            if node.members.is_empty() {
                continue;
            }
            let item = live.proxies.get(tag)?;
            let current = item.now.as_ref()?;
            let members = item.all.as_ref()?;
            let kind = if node.automatic {
                "URLTest"
            } else {
                "Selector"
            };
            if item.name != *tag
                || item.kind != kind
                || members.len() != node.members.len()
                || !node.members.contains(current)
                || (initial && !node.automatic && node.next.as_ref() != Some(current))
                || !members
                    .iter()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .eq(node.members.iter())
            {
                return None;
            }
        }
        Some(live)
    }

    pub(super) fn confirms_initial_groups(&self, body: &[u8]) -> bool {
        self.read_groups(body, true).is_some()
    }

    pub(super) fn read_selections(
        &self,
        body: &[u8],
        initial: bool,
    ) -> Result<Vec<VerifiedSelection>, PathIssue> {
        let live = self.read_groups(body, initial).ok_or(PathIssue::Graph)?;
        let mut pairs = Vec::new();
        for (tag, node) in &self.0 {
            if node.members.is_empty() {
                continue;
            }
            let item = live.proxies.get(tag).ok_or(PathIssue::Graph)?;
            // A dynamic winner is not a manual pin. Refuse an explicit pin
            // we cannot reproduce, and never keep a transient winner alive.
            if item.fixed.as_ref().is_some_and(|pin| !pin.is_empty()) {
                return Err(PathIssue::Graph);
            }
            if !node.automatic && !node.diagnostic {
                pairs.push(Selection {
                    group: tag,
                    member: item.now.as_deref().ok_or(PathIssue::Graph)?,
                    origin: SelectionOrigin::Manual,
                });
            }
        }
        self.record(&pairs)
    }

    pub(super) fn compare(&self, body: &[u8]) -> Option<SelectorComparison> {
        let live: Readback = serde_json::from_slice(body).ok()?;
        if live.proxies.is_empty() {
            return None;
        }
        let mut summary = SelectorComparison {
            same: 0,
            changed: 0,
            missing: 0,
            unchecked: 0,
            revision: [0; 32],
        };
        let mut revision = BTreeMap::new();
        for (tag, item) in &live.proxies {
            if item.name != *tag {
                return None;
            }
            if item.kind != "Selector" && item.all.is_none() {
                continue;
            }
            revision.insert(tag, (&item.kind, &item.now, &item.fixed));
            let (Some(current), Some(members)) = (&item.now, &item.all) else {
                summary.unchecked += 1;
                continue;
            };
            if item.kind != "Selector" || current.is_empty() || !members.contains(current) {
                summary.unchecked += 1;
                continue;
            }
            match self.0.get(tag) {
                Some(node) if node.automatic => summary.unchecked += 1,
                Some(node) if node.members.contains(current) => {
                    if node.next.as_ref() == Some(current) {
                        summary.same += 1;
                    } else {
                        summary.changed += 1;
                    }
                }
                _ => summary.missing += 1,
            }
        }
        summary.unchecked += self
            .0
            .iter()
            .filter(|(tag, node)| !node.members.is_empty() && !revision.contains_key(tag))
            .count();
        summary.revision = digest(&revision).ok()?;
        Some(summary)
    }
}
