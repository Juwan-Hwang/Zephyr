//! Verify the effective terminal policy, including the special case where
//! sing-box implements a rejecting MATCH with an unconditional last action.
use super::rules::BoundRules;
use crate::ImpactCode;
use serde_json::{json, Value};
use serde_yaml::Value as Yaml;

impl BoundRules {
    /// Only covers the terminal action. Earlier rules must also be checked in
    /// order, including the special direct/global mode rules and DNS hijack.
    pub fn audit_fallback(&self) -> Result<(), ImpactCode> {
        let source = &self.managed.0.source;
        let output = &self.managed.0.output;
        let rules = source
            .get("rules")
            .and_then(Yaml::as_sequence)
            .ok_or(ImpactCode::PathUnknown)?;
        let mut final_target = None;
        for item in rules {
            let line = item.as_str().ok_or(ImpactCode::PathUnknown)?;
            let (kind, rest) = line.split_once(',').ok_or(ImpactCode::PathUnknown)?;
            if kind.trim().eq_ignore_ascii_case("match")
                || kind.trim().eq_ignore_ascii_case("final")
            {
                if rest.trim().is_empty() || rest.contains(',') {
                    return Err(ImpactCode::PathUnknown);
                }
                final_target = Some(rest.trim());
                break;
            }
        }
        let target = final_target.ok_or(ImpactCode::PathUnknown)?;
        let actual = output.pointer("/route/final").and_then(Value::as_str);
        if matches!(target, "REJECT" | "REJECT-DROP") {
            let expected = if target == "REJECT-DROP" {
                json!({"action":"reject","method":"drop"})
            } else {
                json!({"action":"reject"})
            };
            if output
                .pointer("/route/rules")
                .and_then(Value::as_array)
                .and_then(|items| items.last())
                != Some(&expected)
            {
                return Err(ImpactCode::RejectionWeakened);
            }
            return Ok(());
        }
        if actual != Some(target) {
            return Err(if actual == Some("DIRECT") {
                ImpactCode::ImplicitDirect
            } else {
                ImpactCode::RuleTargetLost
            });
        }
        let found = ["outbounds", "endpoints"].iter().any(|key| {
            output
                .get(*key)
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    list.iter()
                        .any(|node| node.get("tag").and_then(Value::as_str) == Some(target))
                })
        });
        if !found {
            return Err(ImpactCode::RuleTargetLost);
        }
        Ok(())
    }
}
