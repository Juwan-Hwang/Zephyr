//! Compare ordered source policy with the actual sing-box rule bodies. Keep
//! only the adjacent source range for each merged output rule.
use super::{fallback::mode_boundary, rules::BoundRules};
use crate::ImpactCode;
use serde_json::{json, Value};
use serde_yaml::Value as Yaml;
use std::{collections::BTreeSet, ops::Range};

#[derive(Debug, PartialEq, Eq)]
pub struct RouteSpan {
    pub source: Range<usize>,
    pub target: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RouteIssue {
    pub source: usize,
    pub code: ImpactCode,
}

struct Condition<'a> {
    field: &'static str,
    operand: String,
    target: &'a str,
    resolve: bool,
}

// Parse from the source independently. An unrecognised condition must never
// disappear into an apparently valid terminal DIRECT rule.
fn condition(source: &str) -> Option<Condition<'_>> {
    let mut parts = source.split(',').map(str::trim);
    let kind = parts.next()?.to_ascii_uppercase();
    let raw = parts.next().filter(|v| !v.is_empty())?;
    let target = parts.next().filter(|v| !v.is_empty())?;
    let no_resolve = match parts.next() {
        None => false,
        Some("no-resolve") if parts.next().is_none() => true,
        _ => return None,
    };
    let field = match kind.as_str() {
        "DOMAIN" => "domain",
        "DOMAIN-SUFFIX" => "domain_suffix",
        "DOMAIN-KEYWORD" => "domain_keyword",
        "DOMAIN-REGEX" => "domain_regex",
        "IP-CIDR" | "IP-CIDR6" | "IP6-CIDR" => "ip_cidr",
        "SRC-IP-CIDR" | "SOURCE-IP-CIDR" => "source_ip_cidr",
        "NETWORK" if matches!(raw.to_ascii_lowercase().as_str(), "tcp" | "udp") => "network",
        "PROCESS-NAME" => "process_name",
        "PROCESS-PATH" => "process_path",
        "PROCESS-PATH-REGEX" => "process_path_regex",
        "IN-NAME" => "inbound",
        "IN-USER" => "auth_user",
        "RULE-SET" | "GEOIP" | "GEOSITE" => "rule_set",
        _ => return None,
    };
    let operand = match kind.as_str() {
        "NETWORK" => raw.to_ascii_lowercase(),
        "GEOIP" | "GEOSITE" => format!("{kind}-{raw}").to_ascii_lowercase(),
        _ => raw.to_owned(),
    };
    Some(Condition {
        field,
        operand,
        target,
        resolve: !no_resolve && (field == "ip_cidr" || kind == "GEOIP"),
    })
}

fn alternative(field: &str) -> bool {
    matches!(
        field,
        "domain" | "domain_suffix" | "domain_keyword" | "domain_regex" | "ip_cidr"
    )
}

struct Batch<'a> {
    start: usize,
    field: &'static str,
    target: &'a str,
    expected: Value,
    seen: BTreeSet<(&'static str, String)>,
}

impl<'a> Batch<'a> {
    fn new(start: usize, field: &'static str, target: &'a str) -> Self {
        let expected = match target {
            "REJECT" => json!({"action":"reject"}),
            "REJECT-DROP" => json!({"action":"reject","method":"drop"}),
            _ => json!({"outbound":target}),
        };
        Self {
            start,
            field,
            target,
            expected,
            seen: BTreeSet::new(),
        }
    }

    fn accepts(&self, next: &Condition<'_>) -> bool {
        self.target == next.target
            && (self.field == next.field || (alternative(self.field) && alternative(next.field)))
    }

    fn push(&mut self, next: Condition<'_>) -> Result<(), RouteIssue> {
        if self.seen.insert((next.field, next.operand.clone())) {
            self.expected
                .as_object_mut()
                .and_then(|obj| {
                    obj.entry(next.field)
                        .or_insert_with(|| json!([]))
                        .as_array_mut()
                })
                .ok_or(RouteIssue {
                    source: self.start,
                    code: ImpactCode::PathUnknown,
                })?
                .push(Value::String(next.operand));
        }
        Ok(())
    }
}

struct Cursor<'a> {
    rules: &'a [Value],
    index: usize,
    spans: Vec<RouteSpan>,
}

impl Cursor<'_> {
    fn finish(&mut self, pending: Option<Batch<'_>>, end: usize) -> Result<(), RouteIssue> {
        let Some(batch) = pending else {
            return Ok(());
        };
        let actual = self.rules.get(self.index);
        if actual != Some(&batch.expected) {
            let code = if matches!(batch.target, "REJECT" | "REJECT-DROP") {
                ImpactCode::RejectionWeakened
            } else if batch.target != "DIRECT"
                && actual
                    .and_then(|v| v.get("outbound"))
                    .and_then(Value::as_str)
                    == Some("DIRECT")
            {
                ImpactCode::ImplicitDirect
            } else {
                ImpactCode::RuleTargetLost
            };
            return Err(RouteIssue {
                source: batch.start,
                code,
            });
        }
        self.spans.push(RouteSpan {
            source: batch.start..end,
            target: self.index,
        });
        self.index += 1;
        Ok(())
    }
}

impl BoundRules {
    /// Compare the rules after the controller overrides. The caller must also
    /// audit listener-specific rules before the DNS interception boundary.
    pub fn audit_routes(&self) -> Result<Vec<RouteSpan>, RouteIssue> {
        let source = &self.managed.0.source;
        let output = &self.managed.0.output;
        let unknown = |source| RouteIssue {
            source,
            code: ImpactCode::PathUnknown,
        };
        let (last, rules) = source
            .get("rules")
            .and_then(Yaml::as_sequence)
            .and_then(|v| v.split_last())
            .ok_or_else(|| unknown(0))?;
        self.audit_fallback().map_err(|code| RouteIssue {
            source: rules.len(),
            code,
        })?;
        let last_target = last
            .as_str()
            .and_then(|s| s.split_once(','))
            .map(|(_, target)| target.trim())
            .ok_or_else(|| unknown(rules.len()))?;
        let mut cursor = Cursor {
            rules: output
                .pointer("/route/rules")
                .and_then(Value::as_array)
                .ok_or_else(|| unknown(0))?,
            index: mode_boundary(output).map_err(|code| RouteIssue { source: 0, code })?,
            spans: Vec::new(),
        };
        let tags: BTreeSet<_> = ["outbounds", "endpoints"]
            .into_iter()
            .filter_map(|k| output.get(k)?.as_array())
            .flatten()
            .filter_map(|node| node.get("tag")?.as_str())
            .collect();
        let mut resolved = source.get("dns").is_some_and(|dns| {
            dns.get("enable").and_then(Yaml::as_bool) == Some(true)
                && dns.get("enhanced-mode").and_then(Yaml::as_str) == Some("fake-ip")
        });
        let mut batch: Option<Batch<'_>> = None;
        for (index, rule) in rules.iter().enumerate() {
            let item = rule
                .as_str()
                .and_then(condition)
                .ok_or_else(|| unknown(index))?;
            if !matches!(item.target, "REJECT" | "REJECT-DROP") && !tags.contains(item.target) {
                return Err(RouteIssue {
                    source: index,
                    code: ImpactCode::RuleTargetLost,
                });
            }
            let needs_dns = item.resolve && !resolved;
            if needs_dns
                || batch
                    .as_ref()
                    .is_some_and(|current| !current.accepts(&item))
            {
                cursor.finish(batch.take(), index)?;
            }
            if needs_dns {
                if cursor.rules.get(cursor.index) != Some(&json!({"action":"resolve"})) {
                    return Err(RouteIssue {
                        source: index,
                        code: ImpactCode::ProtectionLost,
                    });
                }
                cursor.index += 1;
                resolved = true;
            }
            batch
                .get_or_insert_with(|| Batch::new(index, item.field, item.target))
                .push(item)?;
        }
        cursor.finish(batch, rules.len())?;
        let rejected = matches!(last_target, "REJECT" | "REJECT-DROP");
        if cursor.index + usize::from(rejected) != cursor.rules.len() {
            return Err(unknown(rules.len()));
        }
        if rejected {
            cursor.spans.push(RouteSpan {
                source: rules.len()..rules.len() + 1,
                target: cursor.index,
            });
        }
        Ok(cursor.spans)
    }
}
