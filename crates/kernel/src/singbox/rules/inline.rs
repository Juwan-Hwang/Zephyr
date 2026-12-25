//! Compare the exact headless predicates, including source-only DNS flags.
//! A nonempty target is insufficient evidence for a partially dropped list.
use super::RuleIssue;
use crate::singbox::domains;
use serde_json::{json, Value};
use serde_yaml::Value as Yaml;

const LOST: RuleIssue = RuleIssue::ProtectionLost;

pub(super) fn verify(provider: &Yaml, set: &Value) -> Result<bool, RuleIssue> {
    if provider.get("type").and_then(Yaml::as_str) != Some("inline") {
        return Err(LOST);
    }
    let lines = provider
        .get("payload")
        .and_then(Yaml::as_sequence)
        .filter(|v| !v.is_empty())
        .ok_or(LOST)?;
    let actual = set.get("rules").and_then(Value::as_array).ok_or(LOST)?;
    let entries = lines
        .iter()
        .map(|v| v.as_str().filter(|s| !s.trim().is_empty()).ok_or(LOST));
    match provider
        .get("behavior")
        .map(Yaml::as_str)
        .unwrap_or(Some("classical"))
    {
        Some("ipcidr") => {
            if actual != &[json!({"ip_cidr":entries.collect::<Result<Vec<_>,_>>()?})] {
                return Err(LOST);
            }
            Ok(true)
        }
        Some("domain") => {
            let mut expected = json!({});
            for line in entries {
                let domain = line?;
                let (key, value) = if let Some(suffix) = domain.strip_prefix("+.") {
                    ("domain_suffix", suffix)
                } else if domain.starts_with('.') {
                    ("domain_suffix", domain)
                } else {
                    ("domain", domain)
                };
                if value.is_empty() || value.contains('*') {
                    return Err(LOST);
                }
                expected
                    .as_object_mut()
                    .ok_or(LOST)?
                    .entry(key)
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .ok_or(LOST)?
                    .extend(domains::values(key, value).ok_or(LOST)?);
            }
            if actual != &[expected] {
                return Err(LOST);
            }
            Ok(false)
        }
        Some("classical") => {
            if lines.len() != actual.len() {
                return Err(LOST);
            }
            let mut requirement = None;
            for (entry, predicate) in entries.zip(actual) {
                let (kind, rest) = entry?.split_once(',').ok_or(LOST)?;
                let (operand, skip) = rest
                    .strip_suffix(",no-resolve")
                    .map_or((rest, false), |v| (v, true));
                let field = match kind.trim().to_ascii_uppercase().as_str() {
                    "DOMAIN" => "domain",
                    "DOMAIN-SUFFIX" => "domain_suffix",
                    "DOMAIN-KEYWORD" => "domain_keyword",
                    "DOMAIN-REGEX" => "domain_regex",
                    "IP-CIDR" | "IP-CIDR6" | "IP6-CIDR" => "ip_cidr",
                    _ => return Err(LOST),
                };
                let ip = field == "ip_cidr";
                let expected = if ip {
                    json!([operand.trim()])
                } else {
                    Value::Array(
                        domains::rule_values(field, operand.trim())
                            .ok_or(LOST)?
                            .collect(),
                    )
                };
                if operand.trim().is_empty()
                    || (skip && !ip)
                    || (field != "domain_regex" && operand.contains(','))
                    || predicate != &json!({(field): expected})
                    || requirement
                        .replace((ip, skip))
                        .is_some_and(|prior| prior != (ip, skip))
                {
                    return Err(LOST);
                }
            }
            Ok(requirement == Some((true, false)))
        }
        _ => Err(LOST),
    }
}
