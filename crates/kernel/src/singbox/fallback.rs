//! Verify the effective terminal policy, including the special case where
//! sing-box implements a rejecting MATCH with an unconditional last action.
use super::{routes::Networks, rules::BoundRules};
use crate::{
    render::{DiagKind, KernelDiagnostic, Severity},
    ImpactCode,
};
use serde_json::{json, Value};
use serde_yaml::Value as Yaml;

impl BoundRules {
    /// Verify the terminal policy even if the initial controller mode bypasses it.
    /// Earlier rules and listener-specific overrides still need an ordered audit.
    pub fn audit_fallback(&self) -> Result<(), ImpactCode> {
        self.fallback_with(Some(&Networks::collect(&self.managed.0.output)))
    }

    // The preliminary pass that locates missing resolve actions runs before
    // network restrictions are applied. The final audit always supplies them.
    pub(super) fn fallback_with(&self, networks: Option<&Networks<'_>>) -> Result<(), ImpactCode> {
        let source = &self.managed.0.source;
        let output = &self.managed.0.output;
        mode_boundary(output)?;
        let rules = source
            .get("rules")
            .and_then(Yaml::as_sequence)
            .ok_or(ImpactCode::PathUnknown)?;
        let mut final_target = None;
        let mut udp_handled = false;
        let mut tcp_handled = false;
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
            // Only an unconditional UDP decision can make a TCP-only final
            // safe. The ordered audit separately proves its exact delivery.
            if kind.trim().eq_ignore_ascii_case("network") {
                if let Some((network, outbound)) = network_rule(rest) {
                    udp_handled |= network.eq_ignore_ascii_case("udp")
                        && networks.is_some_and(|set| set.accepts_udp(outbound));
                    tcp_handled |= network.eq_ignore_ascii_case("tcp")
                        && networks.is_some_and(|set| set.carries_tcp(outbound));
                }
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
        // Mihomo skips a TCP-only MATCH and can implicitly go direct.
        // Neither invent a direct route nor silently turn it into a timeout.
        if !udp_handled && networks.is_some_and(|set| !set.accepts_udp(target)) {
            return Err(ImpactCode::ProtectionLost);
        }
        // Unless an earlier rule decides all TCP, it also reaches the terminal
        // route, and a datagram-only target cannot carry it.
        if !tcp_handled && networks.is_some_and(|set| set.datagram_only(target)) {
            return Err(ImpactCode::ProtectionLost);
        }
        Ok(())
    }
}

/// The network and target of a `NETWORK` rule, without a trailing
/// `no-resolve`, which the converter accepts and ignores for it.
fn network_rule(rest: &str) -> Option<(&str, &str)> {
    let mut parts = rest.split(',').map(str::trim);
    let network = parts.next()?;
    let target = parts.next()?;
    match parts.next() {
        None => Some((network, target)),
        Some(flag) if flag.eq_ignore_ascii_case("no-resolve") && parts.next().is_none() => {
            Some((network, target))
        }
        Some(_) => None,
    }
}

/// Inserted right before a TCP-only MATCH. Mihomo also rejects these
/// datagrams, so the rule keeps its meaning on the original kernel.
pub(super) const UDP_GUARD: &str = "NETWORK,UDP,REJECT";

/// Locate a MATCH whose target cannot carry UDP (TCP-only nodes, or a group
/// that mixes them with UDP-capable nodes) when no earlier unconditional UDP
/// rule decides datagrams first. Mihomo would send those datagrams directly.
pub(super) fn udp_gap(source: &Yaml, output: &Value) -> Option<usize> {
    let networks = Networks::collect(output);
    let rules = source.get("rules")?.as_sequence()?;
    for (index, item) in rules.iter().enumerate() {
        let (raw, rest) = item.as_str()?.split_once(',')?;
        let kind = raw.trim();
        if kind.eq_ignore_ascii_case("match") || kind.eq_ignore_ascii_case("final") {
            let target = rest.trim();
            return (!rest.contains(',') && !networks.accepts_udp(target)).then_some(index);
        }
        if kind.eq_ignore_ascii_case("network") {
            if let Some((network, outbound)) = network_rule(rest) {
                if network.eq_ignore_ascii_case("udp") && networks.accepts_udp(outbound) {
                    return None;
                }
            }
        }
    }
    None
}

/// The profile still renders. UDP stays blocked until the fallback can carry
/// it: a UDP-capable node, or `udp: true` where the protocol allows it.
pub(super) fn udp_guard_diagnostic() -> KernelDiagnostic {
    KernelDiagnostic {
        severity: Severity::Warning,
        kind: DiagKind::Repaired,
        location: "rule".to_owned(),
        message: crate::render::UDP_FALLBACK_REJECTED.to_owned(),
    }
}

// The controller discovers available modes from the rules and its default.
// When starting outside Rule, explicitly identify the remaining policy as
// Rule-only. Unexpected modes cannot fall through to a permissive MATCH.
pub(super) fn rule_guard() -> Value {
    json!({"clash_mode":"rule","invert":true,"action":"reject"})
}

pub(super) fn declare_rule(output: &mut Value) -> Option<()> {
    let rules = output.pointer_mut("/route/rules")?.as_array_mut()?;
    let global = rules
        .iter()
        .position(|rule| rule.get("clash_mode").and_then(Value::as_str) == Some("global"))?;
    rules.insert(global + 1, rule_guard());
    Some(())
}

pub(super) fn mode_boundary(output: &Value) -> Result<usize, ImpactCode> {
    Ok(mode_section(output)?.end)
}

// The policy section starts immediately after DNS interception and mode
// dispatch. Refuse a shifted, duplicate or weakened controller override.
pub(super) fn mode_section(output: &Value) -> Result<std::ops::Range<usize>, ImpactCode> {
    let lost = ImpactCode::ProtectionLost;
    let rules = output
        .pointer("/route/rules")
        .and_then(Value::as_array)
        .ok_or(lost)?;
    let mut modes = rules
        .iter()
        .enumerate()
        .filter(|(_, item)| item.get("clash_mode").is_some());
    let (at, direct) = modes.next().ok_or(lost)?;
    let start = match at.checked_sub(1) {
        Some(before)
            if rules.get(before).is_some_and(|rule| {
                rule == &super::dns::direct_resolve(false)
                    || rule == &super::dns::direct_resolve(true)
            }) =>
        {
            before
        }
        _ => at,
    };
    let (end, global) = modes.next().ok_or(lost)?;
    if at + 1 != end
        || direct != &json!({"clash_mode":"direct", "outbound":"DIRECT"})
        || (global != &json!({"clash_mode":"global", "outbound":"GLOBAL"})
            && (at == start || global != &rule_guard()))
    {
        return Err(lost);
    }
    let boundary = match output
        .pointer("/experimental/clash_api/default_mode")
        .and_then(Value::as_str)
    {
        Some("rule" | "direct") if global == &rule_guard() => end + 1,
        Some("global") if global == &rule_guard() => return Err(lost),
        Some("rule") => end + 1,
        Some("global" | "direct") if modes.next() == Some((end + 1, &rule_guard())) => end + 2,
        _ => return Err(lost),
    };
    if modes.next().is_some() {
        return Err(lost);
    }
    Ok(start..boundary)
}

/// Frozen with the audited bytes. A successful PATCH alone is never proof
/// that the controller accepted the mode or advertises the required set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModePolicy {
    initial: &'static str,
    global: bool,
}

impl ModePolicy {
    pub(super) fn read(output: &Value) -> Result<Self, ImpactCode> {
        let initial = match output
            .pointer("/experimental/clash_api/default_mode")
            .and_then(Value::as_str)
        {
            Some("rule") => "rule",
            Some("direct") => "direct",
            Some("global") => "global",
            _ => return Err(ImpactCode::ProtectionLost),
        };
        let global = output
            .pointer("/route/rules")
            .and_then(Value::as_array)
            .ok_or(ImpactCode::ProtectionLost)?
            .iter()
            .any(|v| v.get("clash_mode").and_then(Value::as_str) == Some("global"));
        Ok(Self { initial, global })
    }

    #[must_use]
    pub const fn initial(self) -> &'static str {
        self.initial
    }

    #[must_use]
    pub fn allows(self, mode: &str) -> bool {
        matches!(mode, "rule" | "direct") || (mode == "global" && self.global)
    }

    pub fn patch(self, mode: &str) -> Result<crate::ClashRequest, ImpactCode> {
        if !self.allows(mode) {
            return Err(ImpactCode::ProtectionLost);
        }
        Ok(crate::ClashRequest::patch_mode(mode))
    }

    #[must_use]
    pub fn confirmed(self, mode: &str, configs: &Value) -> bool {
        self.allows(mode)
            && configs.get("mode").and_then(Value::as_str) == Some(mode)
            && configs
                .get("mode-list")
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    list.len() == 2 + usize::from(self.global)
                        && ["rule", "direct", "global"].iter().all(|name| {
                            self.allows(name) == list.iter().any(|v| v.as_str() == Some(name))
                        })
                })
    }
}

#[cfg(test)]
mod network_rule_tests {
    use super::network_rule;

    #[test]
    fn network_rules_ignore_only_a_trailing_no_resolve() {
        assert_eq!(network_rule("UDP,DIRECT"), Some(("UDP", "DIRECT")));
        assert_eq!(network_rule(" tcp , G , no-resolve"), Some(("tcp", "G")));
        assert_eq!(network_rule("UDP,DIRECT,src"), None);
        assert_eq!(network_rule("UDP"), None);
    }
}
