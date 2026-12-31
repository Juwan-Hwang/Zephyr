//! References outside the static dialer graph. Never copy raw rules, DNS
//! URLs or provider payloads into errors: these may contain credentials.

use std::collections::BTreeSet;

use serde_yaml::Value;

use super::{field, list, problem, section, unknown, Entry, Impact, ImpactCode, SourceRef};

// MATCH has no operand. For other rules the target follows the operand,
// which can itself contain commas in logical expressions. Do not infer a
// target from the last token: it could be a modifier or a node named like one.
fn rule_target(rule: &str) -> Option<&str> {
    let (kind, rest) = rule.split_once(',')?;
    let target_and_flags = match kind.trim().to_ascii_uppercase().as_str() {
        "MATCH" | "FINAL" => rest,
        "AND" | "OR" | "NOT" => {
            let expression = rest.trim_start();
            let mut depth = 0_usize;
            let mut end = None;
            if !expression.starts_with('(') {
                return None;
            }
            for (offset, ch) in expression.char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth = depth.checked_sub(1)?;
                        if depth == 0 {
                            end = Some(offset + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            expression.get(end?..)?.trim_start().strip_prefix(',')?
        }
        "" | "SUB-RULE" => return None,
        _ => rest.split_once(',')?.1,
    };
    let mut tokens = target_and_flags.split(',').map(str::trim);
    let target = tokens.next()?;
    if target.is_empty() || !tokens.all(|flag| matches!(flag, "no-resolve" | "src")) {
        return None;
    }
    Some(target)
}

fn check_groups(config: &Value, dropped: &BTreeSet<&str>) -> Result<(), Box<Impact>> {
    for (index, group) in list(config, "proxy-groups")?.iter().enumerate() {
        let name = field(group, "name")
            .and_then(Value::as_str)
            .ok_or_else(|| unknown("proxy-groups"))?;
        let members = list(group, "proxies")?;
        let affected = members
            .iter()
            .filter_map(Value::as_str)
            .any(|member| dropped.contains(member));
        // A filter can change the first *effective* member. Automatic groups
        // can promote a later DIRECT even if the first member survives.
        let dynamic = ["include-all", "include-all-proxies"]
            .iter()
            .any(|key| field(group, key).is_some_and(|v| v.as_bool() != Some(false)));
        let simple_select = field(group, "type").and_then(Value::as_str) == Some("select")
            && [
                "filter",
                "exclude-filter",
                "exclude-type",
                "use",
                "include-all-providers",
            ]
            .iter()
            .all(|key| field(group, key).is_none());
        if dynamic || (affected && !simple_select) {
            return Err(problem(
                SourceRef::Group {
                    index,
                    name: name.to_owned(),
                },
                ImpactCode::PathUnknown,
                name,
            ));
        }
    }
    Ok(())
}

fn check_dns(
    dns: &Value,
    retained: &BTreeSet<&str>,
    dropped: &BTreeSet<&str>,
    budget: &mut usize,
) -> Result<(), Box<Impact>> {
    let mut pending = vec![dns];
    while let Some(value) = pending.pop() {
        *budget = budget.checked_sub(1).ok_or_else(|| unknown("dns"))?;
        if let Some(items) = value.as_sequence() {
            if items.len() > budget.saturating_sub(pending.len()) {
                return Err(unknown("dns"));
            }
            pending.extend(items);
        } else if let Some(map) = value.as_mapping() {
            if map.len() > budget.saturating_sub(pending.len()) {
                return Err(unknown("dns"));
            }
            pending.extend(map.values());
        } else if let Some((_, fragment)) = value.as_str().and_then(|s| s.split_once('#')) {
            for token in fragment.split('&') {
                if dropped.contains(token)
                    || (!matches!(token, "DIRECT" | "RULES" | "h3" | "skip-cert-verify")
                        && !retained.contains(token))
                {
                    return Err(problem(section("dns"), ImpactCode::ProtectionLost, "dns"));
                }
            }
        }
    }
    Ok(())
}

pub(super) fn check(
    config: &Value,
    entries: &[Entry<'_>],
    dropped: &BTreeSet<&str>,
    mut budget: usize,
) -> Result<(), Box<Impact>> {
    check_groups(config, dropped)?;
    if entries
        .iter()
        .any(|entry| entry.dependencies.contains(&"GLOBAL"))
        || field(config, "mode").is_some_and(|mode| {
            !mode
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("rule") || s.eq_ignore_ascii_case("direct"))
        })
    {
        return Err(unknown("GLOBAL"));
    }
    let retained: BTreeSet<_> = entries
        .iter()
        .map(|entry| entry.name)
        .filter(|name| !dropped.contains(name))
        .collect();
    let rules = list(config, "rules")?;
    budget = budget
        .checked_sub(rules.len())
        .ok_or_else(|| unknown("rules"))?;
    for (index, value) in rules.iter().enumerate() {
        let source = SourceRef::Rule { index };
        let Some(target) = value.as_str().and_then(rule_target) else {
            return Err(problem(source, ImpactCode::PathUnknown, "rule target"));
        };
        if dropped.contains(target) {
            return Err(problem(source, ImpactCode::RuleTargetLost, target));
        }
        if !retained.contains(target) && !super::BUILTINS.contains(&target) {
            return Err(problem(source, ImpactCode::PathUnknown, "rule target"));
        }
    }
    if let Some(dns) = field(config, "dns") {
        check_dns(dns, &retained, dropped, &mut budget)?;
    }
    // These can refer to outbounds without a static rule. Until they are
    // expanded, absence of a matching name does not prove independence.
    for key in [
        "sub-rules",
        "tunnels",
        "listeners",
        "proxy-providers",
        "rule-providers",
    ] {
        if field(config, key).is_some_and(|v| {
            !v.as_mapping().is_some_and(serde_yaml::Mapping::is_empty)
                && !v.as_sequence().is_some_and(Vec::is_empty)
        }) {
            return Err(unknown(key));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::analyze_dependencies;

    fn fixture(extra: &str) -> serde_yaml::Result<Value> {
        serde_yaml::from_str(&format!(
            "proxies: [{{name: lost, type: naive}}, {{name: keep, type: ss}}]\n{extra}"
        ))
    }

    #[test]
    fn ordered_rules_cannot_fall_through_after_removal() -> serde_yaml::Result<()> {
        for rule in [
            "MATCH,lost",
            "DOMAIN,private.test,lost",
            "IP-CIDR,10.0.0.0/8,lost,no-resolve",
            "AND,((NETWORK,UDP),(DST-PORT,443)),lost",
        ] {
            let value = fixture(&format!(
                "rules: ['DOMAIN,blocked.test,REJECT', '{rule}', 'MATCH,DIRECT']"
            ))?;
            assert!(
                analyze_dependencies(&value, &["naive"], &[]).is_err_and(|impact| {
                    impact.source == SourceRef::Rule { index: 1 }
                        && impact.code == ImpactCode::RuleTargetLost
                })
            );
        }
        let value = fixture("rules: ['DOMAIN,lost,REJECT', 'MATCH,DIRECT']")?;
        assert!(analyze_dependencies(&value, &["naive"], &[]).is_ok());
        let pass = fixture("rules: ['MATCH,PASS-RULE']")?;
        assert!(analyze_dependencies(&pass, &["naive"], &[]).is_ok());
        Ok(())
    }

    #[test]
    fn implicit_global_paths_and_ambiguous_dns_flags_block() -> serde_yaml::Result<()> {
        for extra in [
            "mode: global",
            "rules: ['MATCH,GLOBAL']",
            "proxy-groups: [{name: pick, type: select, proxies: [GLOBAL]}]",
        ] {
            assert!(analyze_dependencies(&fixture(extra)?, &["naive"], &[]).is_err());
        }
        let collision = serde_yaml::from_str(
            "proxies: [{name: h3, type: naive}]\ndns: {nameserver: ['https://resolver.test/query#h3']}",
        )?;
        assert!(analyze_dependencies(&collision, &["naive"], &[])
            .is_err_and(|impact| impact.code == ImpactCode::ProtectionLost));
        Ok(())
    }

    #[test]
    fn unsafe_fallback_and_dynamic_groups_block() -> serde_yaml::Result<()> {
        for group in [
            "type: fallback, proxies: [keep, lost, DIRECT]",
            "type: select, proxies: [keep, lost], filter: lost",
            "type: select, include-all: true",
        ] {
            let value = fixture(&format!("proxy-groups: [{{name: group, {group}}}]"))?;
            assert!(analyze_dependencies(&value, &["naive"], &[]).is_err());
        }
        Ok(())
    }

    #[test]
    fn nested_dns_policy_reports_no_resolver_credentials() -> Result<(), Box<dyn std::error::Error>>
    {
        let value = fixture(
            "dns: {nameserver-policy: {private: ['https://secret@resolver.test/query#lost&h3']}}",
        )?;
        let impact = analyze_dependencies(&value, &["naive"], &[])
            .err()
            .ok_or("expected DNS block")?;
        assert_eq!(impact.code, ImpactCode::ProtectionLost);
        assert!(!serde_json::to_string(&impact)?.contains("secret"));
        let safe = fixture("dns: {nameserver: ['https://resolver.test/query#keep&h3']}")?;
        assert!(analyze_dependencies(&safe, &["naive"], &[]).is_ok());
        Ok(())
    }
}
