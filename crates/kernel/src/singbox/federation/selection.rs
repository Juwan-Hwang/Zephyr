//! Resolve only an actual selector write against an authenticated live sample.
//! A static group reference, listing, or delay probe is never a demand.
use super::{Assignment, BridgeIssue, BridgePlan, SourceId, Yaml};
use crate::mihomo::Choices;
use std::collections::BTreeSet;

impl BridgePlan {
    /// Return a slot only when the requested member currently ends in an
    /// assigned helper node. Compare again after cold start, before the PUT.
    pub fn selection_source(
        &self,
        group: &str,
        member: &str,
        proxies: &[u8],
        providers: &[u8],
    ) -> Result<Option<SourceId>, BridgeIssue> {
        let text = std::str::from_utf8(self.primary()).map_err(|_error| BridgeIssue::Delivery)?;
        let choices = Choices::read(text, proxies, providers).ok_or(BridgeIssue::DynamicPolicy)?;
        let mut desired = choices.selections();
        if desired
            .insert(group.to_owned(), member.to_owned())
            .is_none()
        {
            return Err(BridgeIssue::DynamicPolicy);
        }
        // Reuse full membership, path encoding and selector checks. Nothing
        // returned by restore is sent to the controller at this stage.
        choices
            .restore(&desired)
            .ok_or(BridgeIssue::DynamicPolicy)?;
        let mut visited = BTreeSet::from([group]);
        let mut leaf = member;
        let kind = loop {
            if !visited.insert(leaf) {
                return Err(BridgeIssue::DynamicPolicy);
            }
            let (kind, "", "") = choices.route_node(leaf).ok_or(BridgeIssue::DynamicPolicy)? else {
                return Err(BridgeIssue::DynamicPolicy);
            };
            if kind != "Selector" {
                break kind;
            }
            leaf = choices.selected(leaf).ok_or(BridgeIssue::DynamicPolicy)?;
        };
        let document: Yaml = serde_yaml::from_str(text).map_err(|_error| BridgeIssue::Delivery)?;
        let nodes = document
            .get("proxies")
            .and_then(Yaml::as_sequence)
            .ok_or(BridgeIssue::Delivery)?;
        let mut matches = nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.get("name").and_then(Yaml::as_str) == Some(leaf));
        let Some((index, _)) = matches.next() else {
            return match (leaf, kind) {
                ("DIRECT", "Direct") | ("REJECT", "Reject") | ("REJECT-DROP", "RejectDrop") => {
                    Ok(None)
                }
                _ => Err(BridgeIssue::DynamicPolicy),
            };
        };
        if matches.next().is_some() {
            return Err(BridgeIssue::Mapping);
        }
        let source = SourceId::proxy_slot(index).ok_or(BridgeIssue::Mapping)?;
        match self.assignments().get(&source) {
            Some(Assignment::Primary { .. }) => Ok(None),
            Some(Assignment::Helper { .. }) if kind == "Socks5" => Ok(Some(source)),
            _ => Err(BridgeIssue::Mapping),
        }
    }
}
