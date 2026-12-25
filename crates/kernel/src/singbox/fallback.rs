//! Verify the effective terminal policy, including the special case where
//! sing-box implements a rejecting MATCH with an unconditional last action.
use super::rules::BoundRules;
use crate::ImpactCode;
use serde_json::{json, Value};
use serde_yaml::Value as Yaml;

impl BoundRules {
    /// Verify the terminal policy even if the initial controller mode bypasses it.
    /// Earlier rules and listener-specific overrides still need an ordered audit.
    pub fn audit_fallback(&self) -> Result<(), ImpactCode> {
        let source = &self.managed.0.source;
        let output = &self.managed.0.output;
        mode_boundary(output)?;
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
            if output.pointer("/route/final").is_some()
                || output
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

// The policy section starts immediately after DNS interception and mode
// dispatch. Refuse a shifted, duplicate or weakened controller override.
pub(super) fn mode_boundary(output: &Value) -> Result<usize, ImpactCode> {
    let lost = ImpactCode::ProtectionLost;
    let rules = output
        .pointer("/route/rules")
        .and_then(Value::as_array)
        .ok_or(lost)?;
    let mut modes = rules
        .iter()
        .enumerate()
        .filter(|(_, item)| item.get("clash_mode").is_some());
    let (start, first) = modes.next().ok_or(lost)?;
    let (at, direct) = if first == &json!({"clash_mode":"direct","action":"resolve"}) {
        modes.next().filter(|(i, _)| *i == start + 1).ok_or(lost)?
    } else {
        (start, first)
    };
    let (end, global) = modes.next().ok_or(lost)?;
    if at + 1 != end
        || modes.next().is_some()
        || start.checked_sub(1).and_then(|i| rules.get(i))
            != Some(&json!({"protocol":"dns", "action":"hijack-dns"}))
        || direct != &json!({"clash_mode":"direct", "outbound":"DIRECT"})
        || global != &json!({"clash_mode":"global", "outbound":"GLOBAL"})
    {
        return Err(lost);
    }
    Ok(end + 1)
}
