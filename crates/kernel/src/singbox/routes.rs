//! Compare ordered source policy with the actual sing-box rule bodies. Keep
//! only the adjacent source range for each merged output rule.
mod network;
use super::{fallback::mode_boundary, rules::BoundRules};
use crate::ImpactCode;
pub(super) use network::Networks;
use serde_json::{json, Value};
use serde_yaml::Value as Yaml;
use std::{collections::BTreeSet, ops::Range};

#[derive(Debug, PartialEq, Eq)]
pub struct RouteSpan {
    pub source: Range<usize>,
    pub target: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteIssue {
    pub source: usize,
    pub code: ImpactCode,
}

// A generated tag is not a name in the source kernel. Register only
// built-in names with a measured contract, plus explicitly named listeners.
// None denotes a collision. The listener audit separately checks all sockets.
struct InboundNames<'a>(std::collections::BTreeMap<&'a str, Option<&'a str>>);

impl<'a> InboundNames<'a> {
    fn collect(source: &'a Yaml) -> Self {
        let mut names = std::collections::BTreeMap::new();
        if source
            .get("mixed-port")
            .and_then(Yaml::as_u64)
            .is_some_and(|v| v > 0)
        {
            names.insert("DEFAULT-MIXED", Some("mixed-in"));
        }
        for name in source
            .get("listeners")
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("name")?.as_str())
        {
            names
                .entry(name)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(name));
        }
        Self(names)
    }

    fn tag(&self, name: &str) -> Option<&str> {
        self.0.get(name).copied().flatten()
    }
}

// Two rules with one action match as one rule when they differ only in the
// lists the ordered audit batches together: rule sets, or destination
// domains and addresses, which sing-box matches as alternatives.
type Entry = (String, Value);

fn joined(pair: &[Value]) -> Option<Value> {
    let [first, second] = pair else {
        return None;
    };
    let lists = |rule: &Value| {
        let (taken, rest): (Vec<Entry>, Vec<Entry>) = rule
            .as_object()?
            .clone()
            .into_iter()
            .partition(|(key, _)| key.as_str() == "rule_set" || alternative(key));
        Some((rest.into_iter().collect::<serde_json::Map<_, _>>(), taken))
    };
    let (fields, mut merged) = lists(first)?;
    let (others, more) = lists(second)?;
    let sets = |items: &[Entry]| items.iter().any(|(key, _)| key == "rule_set");
    if fields != others || merged.is_empty() || more.is_empty() || sets(&merged) != sets(&more) {
        return None;
    }
    if sets(&merged) && (merged.len() != 1 || more.len() != 1) {
        return None;
    }
    for (key, value) in more {
        let extra = value.as_array()?;
        if let Some((_, existing)) = merged.iter_mut().find(|(name, _)| *name == key) {
            let list = existing.as_array_mut()?;
            for item in extra {
                if !list.contains(item) {
                    list.push(item.clone());
                }
            }
        } else {
            merged.push((key, value));
        }
    }
    let mut rule = fields;
    for (key, value) in merged {
        rule.insert(key, value);
    }
    Some(Value::Object(rule))
}

/// Single splits tried to expose a lookup boundary in merged rule sets.
const MAX_SPLIT_ATTEMPTS: usize = 64;

struct Condition<'a> {
    field: &'static str,
    operand: Value,
    target: &'a str,
    resolve: bool,
    provider: bool,
}

// Parse from the source independently. An unrecognised condition must never
// disappear into an apparently valid terminal DIRECT rule.
fn condition<'a>(source: &'a str, tags: &BTreeSet<&str>) -> Option<Condition<'a>> {
    if source.trim_start().starts_with("AND,") {
        return stun_condition(source.trim());
    }
    let (head, body) = source.split_once(',')?;
    let kind = head.trim().to_ascii_uppercase();
    // Commas in quantifiers and character classes belong to the expression.
    // Locate the target from the right, removing only a recognized flag.
    let (prefix, tail) = body.rsplit_once(',')?;
    let no_resolve = tail.trim().eq_ignore_ascii_case("no-resolve");
    let (payload, destination) = if no_resolve {
        prefix.rsplit_once(',')?
    } else {
        (prefix, tail)
    };
    let raw = payload.trim();
    let target = destination.trim();
    if raw.is_empty() || target.is_empty() || target.eq_ignore_ascii_case("no-resolve") {
        return None;
    }
    if let Some((_, part)) = raw.rsplit_once(',') {
        // A second apparent target is ambiguous, e.g. REJECT followed by
        // an unknown flag that happens to be the name of an outbound.
        if !matches!(kind.as_str(), "DOMAIN-REGEX" | "PROCESS-PATH-REGEX")
            || tags.contains(part.trim())
            || matches!(part.trim(), "REJECT" | "REJECT-DROP")
        {
            return None;
        }
    }
    let field = match kind.as_str() {
        "DOMAIN" => "domain",
        "DOMAIN-SUFFIX" => "domain_suffix",
        "DOMAIN-KEYWORD" => "domain_keyword",
        "DOMAIN-REGEX" => "domain_regex",
        "IP-CIDR" | "IP-CIDR6" | "IP6-CIDR" => "ip_cidr",
        "SRC-IP-CIDR" | "SOURCE-IP-CIDR" => "source_ip_cidr",
        "DST-PORT" | "DEST-PORT" => "port",
        "SRC-PORT" => "source_port",
        "GEOIP" if raw.eq_ignore_ascii_case("lan") || raw.eq_ignore_ascii_case("private") => {
            "ip_is_private"
        }
        "NETWORK" if matches!(raw.to_ascii_lowercase().as_str(), "tcp" | "udp") => "network",
        "PROCESS-NAME" => "process_name",
        "PROCESS-PATH" => "process_path",
        "PROCESS-PATH-REGEX" => "process_path_regex",
        "IN-NAME" => "inbound",
        "IN-USER" => "auth_user",
        "RULE-SET" | "GEOIP" | "GEOSITE" => "rule_set",
        _ => return None,
    };
    let operand = match field {
        "network" => Value::String(raw.to_ascii_lowercase()),
        "port" | "source_port" => json!(raw.parse::<u16>().ok()?),
        "ip_is_private" => Value::Bool(true),
        "rule_set" if kind != "RULE-SET" => {
            Value::String(format!("{kind}-{raw}").to_ascii_lowercase())
        }
        _ => Value::String(raw.to_owned()),
    };
    Some(Condition {
        field,
        operand,
        target,
        resolve: !no_resolve
            && (field == "ip_cidr" || matches!(kind.as_str(), "GEOIP" | "RULE-SET")),
        provider: kind == "RULE-SET",
    })
}

// The desktop injects these exact logical rules for WebRTC protection. Both
// orders are possible when the subscription already has a matching rule.
fn stun_condition(source: &str) -> Option<Condition<'_>> {
    let (body, target) = source.strip_prefix("AND,((")?.split_once(")),")?;
    if target.is_empty() || target.contains(',') {
        return None;
    }
    let (left, right) = body.split_once("),(")?;
    let udp = json!({"network":["udp"]});
    let port = |s: &str| s.strip_prefix("DST-PORT,")?.parse::<u16>().ok();
    let rules = match (left, right) {
        ("NETWORK,UDP", other) => json!([udp,{"port":[port(other)?]}]),
        (other, "NETWORK,UDP") => json!([{"port":[port(other)?]},udp]),
        _ => return None,
    };
    Some(Condition {
        field: "rules",
        operand: rules,
        target,
        resolve: false,
        provider: false,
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
        !matches!(self.field, "rules" | "ip_is_private")
            && self.target == next.target
            && (self.field == next.field || (alternative(self.field) && alternative(next.field)))
    }

    fn push(&mut self, next: Condition<'_>) -> Result<(), RouteIssue> {
        let invalid = RouteIssue {
            source: self.start,
            code: ImpactCode::PathUnknown,
        };
        let fields = self.expected.as_object_mut().ok_or(invalid)?;
        if matches!(next.field, "rules" | "ip_is_private") {
            if next.field == "rules" {
                fields.insert("type".to_owned(), json!("logical"));
                fields.insert("mode".to_owned(), json!("and"));
            }
            fields.insert(next.field.to_owned(), next.operand);
        } else if self.seen.insert((next.field, next.operand.to_string())) {
            let items = fields
                .entry(next.field)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or(invalid)?;
            if super::domains::is_domain(next.field) {
                items.extend(
                    super::domains::rule_values(next.field, next.operand.as_str().ok_or(invalid)?)
                        .ok_or(invalid)?,
                );
            } else {
                items.push(next.operand);
            }
        }
        Ok(())
    }
}

struct Cursor<'a> {
    networks: Option<Networks<'a>>,
    rules: &'a [Value],
    index: usize,
    spans: Vec<RouteSpan>,
}

impl Cursor<'_> {
    fn finish(&mut self, pending: Option<Batch<'_>>, end: usize) -> Result<(), RouteIssue> {
        let Some(mut batch) = pending else {
            return Ok(());
        };
        if let Some(networks) = &self.networks {
            networks.restrict(&mut batch.expected).ok_or(RouteIssue {
                source: batch.start,
                code: ImpactCode::ProtectionLost,
            })?;
        }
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

enum Ordered {
    Verified(Vec<RouteSpan>),
    MissingResolve { source: usize, target: usize },
}

impl BoundRules {
    // Generated listener overrides already refer to target tags. Translate
    // only user policy after the mode boundary, before network intersection.
    pub(super) fn bind_inbound_names(&mut self) {
        let names = InboundNames::collect(&self.managed.0.source);
        let output = &mut self.managed.0.output;
        let Ok(start) = mode_boundary(output) else {
            return;
        };
        for rule in output
            .pointer_mut("/route/rules")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
            .skip(start)
        {
            for value in rule
                .get_mut("inbound")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(tag) = value.as_str().and_then(|name| names.tag(name)) {
                    *value = Value::String(tag.to_owned());
                }
            }
        }
    }

    // submorph can see top-level CIDRs but not the downloaded contents. Move
    // its first unconditional resolve forward only at a proven batch boundary.
    // A second, read-only audit of the resulting rules is still mandatory.
    pub(super) fn resolve_rule_sets(&mut self) {
        if !self.destination_ip.values().any(|ip| *ip) {
            return;
        }
        self.split_rule_sets();
        let Ok(Ordered::MissingResolve { target, .. }) = self.ordered(None) else {
            return;
        };
        let Some(rules) = self
            .managed
            .0
            .output
            .pointer_mut("/route/rules")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        let resolve = super::dns::resolve(&self.managed.0.source);
        if let Some(offset) = rules.iter().skip(target).position(|v| v == &resolve) {
            rules.remove(target + offset);
        }
        rules.insert(target, resolve);
        self.merge_rule_sets();
    }

    // Moving the lookup forward can leave two rules with the same action side
    // by side, which the converter had kept apart only because the lookup sat
    // between them. Rejoin a pair only when the ordered audit needs it.
    fn merge_rule_sets(&mut self) {
        if self.settled() {
            return;
        }
        let count = self.rules().map_or(0, Vec::len);
        let mut attempts = 0;
        for index in 0..count.saturating_sub(1) {
            let Some(pair) = self
                .rules()
                .and_then(|rules| rules.get(index..index + 2))
                .map(<[Value]>::to_vec)
            else {
                return;
            };
            // Only joinable pairs count toward the limit.
            let Some(merged) = joined(&pair) else {
                continue;
            };
            attempts += 1;
            if attempts > MAX_SPLIT_ATTEMPTS {
                return;
            }
            if let Some(rules) = self.rules_mut() {
                rules.splice(index..index + 2, [merged]);
            }
            if self.settled() {
                return;
            }
            if let Some(rules) = self.rules_mut() {
                rules.splice(index..=index, pair);
            }
        }
    }

    // The converter merges adjacent sets with the same target into one rule.
    // A merged rule hides the batch boundary where the ordered audit wants a
    // lookup. Matching a union of sets in order with one action is the same
    // as matching it at once, so any split keeps the meaning. Keep the output
    // when the audit already reaches a verdict it can act on; otherwise keep
    // the first single split that does.
    fn split_rule_sets(&mut self) {
        if self.settled() {
            return;
        }
        let Some(rules) = self.rules() else {
            return;
        };
        let candidates: Vec<(usize, usize)> = rules
            .iter()
            .enumerate()
            .flat_map(|(index, rule)| {
                let count = rule
                    .get("rule_set")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                (1..count).map(move |at| (index, at))
            })
            .take(MAX_SPLIT_ATTEMPTS)
            .collect();
        for (index, at) in candidates {
            let Some(original) = self.rules().and_then(|rules| rules.get(index)).cloned() else {
                return;
            };
            let Some(sets) = original.get("rule_set").and_then(Value::as_array) else {
                continue;
            };
            let pieces = [sets.get(..at), sets.get(at..)].map(|slice| {
                let mut copy = original.clone();
                if let Some(slot) = copy.get_mut("rule_set") {
                    *slot = Value::Array(slice.unwrap_or_default().to_vec());
                }
                copy
            });
            if let Some(rules) = self.rules_mut() {
                rules.splice(index..=index, pieces);
            }
            if self.settled() {
                return;
            }
            if let Some(rules) = self.rules_mut() {
                rules.splice(index..=index + 1, [original]);
            }
        }
    }

    fn settled(&self) -> bool {
        self.ordered(None).is_ok()
    }

    fn rules(&self) -> Option<&Vec<Value>> {
        self.managed.0.output.pointer("/route/rules")?.as_array()
    }

    fn rules_mut(&mut self) -> Option<&mut Vec<Value>> {
        self.managed
            .0
            .output
            .pointer_mut("/route/rules")?
            .as_array_mut()
    }

    // Run after provider resolution. The final audit rebuilds each batch
    // from the source and requires the same network intersection.
    pub(super) fn restrict_networks(&mut self) {
        let output = &mut self.managed.0.output;
        let Ok(start) = mode_boundary(output) else {
            return;
        };
        let Some(mut rules) = output.pointer_mut("/route/rules").map(Value::take) else {
            return;
        };
        let networks = Networks::collect(output);
        for rule in rules.as_array_mut().into_iter().flatten().skip(start) {
            // Ambiguous targets are diagnosed by source index in audit_routes.
            let _ = networks.restrict(rule);
        }
        if let Some(slot) = output.pointer_mut("/route/rules") {
            *slot = rules;
        }
    }

    /// Compare the rules after the controller overrides. The caller must also
    /// audit listener-specific rules before the DNS interception boundary.
    pub fn audit_routes(&self) -> Result<Vec<RouteSpan>, RouteIssue> {
        // Report everything in the user's numbering. A finding on the guard
        // itself keeps MATCH's original position; the guard has no span.
        let guard = self.managed.0.udp_guard;
        let shift = |index: usize| index - usize::from(guard.is_some_and(|at| index > at));
        let spans = self.audit_ordered().map_err(|mut issue| {
            issue.source = shift(issue.source);
            issue
        })?;
        Ok(spans
            .into_iter()
            .filter(|span| guard.is_none_or(|at| span.source != (at..at + 1)))
            .map(|span| RouteSpan {
                source: shift(span.source.start)..shift(span.source.end),
                target: span.target,
            })
            .collect())
    }

    fn audit_ordered(&self) -> Result<Vec<RouteSpan>, RouteIssue> {
        match self.ordered(Some(Networks::collect(&self.managed.0.output)))? {
            Ordered::Verified(spans) => Ok(spans),
            Ordered::MissingResolve { source, .. } => Err(RouteIssue {
                source,
                code: ImpactCode::ProtectionLost,
            }),
        }
    }

    fn ordered(&self, networks: Option<Networks<'_>>) -> Result<Ordered, RouteIssue> {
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
        self.fallback_with(networks.as_ref())
            .map_err(|code| RouteIssue {
                source: rules.len(),
                code,
            })?;
        let last_target = last
            .as_str()
            .and_then(|s| s.split_once(','))
            .map(|(_, target)| target.trim())
            .ok_or_else(|| unknown(rules.len()))?;
        let mut cursor = Cursor {
            networks,
            rules: output
                .pointer("/route/rules")
                .and_then(Value::as_array)
                .ok_or_else(|| unknown(0))?,
            index: mode_boundary(output).map_err(|code| RouteIssue { source: 0, code })?,
            spans: Vec::new(),
        };
        let tags = self.managed.0.public_tags();
        let names = InboundNames::collect(source);
        if !matches!(last_target, "REJECT" | "REJECT-DROP") && !tags.contains(last_target) {
            return Err(RouteIssue {
                source: rules.len(),
                code: ImpactCode::RuleTargetLost,
            });
        }
        let fake_ip = source.get("dns").is_some_and(|dns| {
            dns.get("enable").and_then(Yaml::as_bool) == Some(true)
                && dns.get("enhanced-mode").and_then(Yaml::as_str) == Some("fake-ip")
        });
        let mut resolved = false;
        let mut batch: Option<Batch<'_>> = None;
        for (index, rule) in rules.iter().enumerate() {
            let mut item = rule
                .as_str()
                .and_then(|line| condition(line, &tags))
                .ok_or_else(|| unknown(index))?;
            if item.field == "inbound" {
                let tag = item
                    .operand
                    .as_str()
                    .and_then(|name| names.tag(name))
                    .ok_or_else(|| unknown(index))?;
                item.operand = Value::String(tag.to_owned());
            }
            if !matches!(item.target, "REJECT" | "REJECT-DROP") && !tags.contains(item.target) {
                return Err(RouteIssue {
                    source: index,
                    code: ImpactCode::RuleTargetLost,
                });
            }
            let lost = RouteIssue {
                source: index,
                code: ImpactCode::ProtectionLost,
            };
            let requires_ip = if item.provider {
                let tag = item.operand.as_str().ok_or(lost)?;
                *self.destination_ip.get(tag).ok_or(lost)?
            } else {
                true
            };
            let needs_dns = requires_ip && item.resolve && !resolved;
            if needs_dns && fake_ip {
                return Err(lost);
            }
            if needs_dns
                || batch
                    .as_ref()
                    .is_some_and(|current| !current.accepts(&item))
            {
                cursor.finish(batch.take(), index)?;
            }
            if needs_dns {
                if cursor.rules.get(cursor.index) != Some(&super::dns::resolve(source)) {
                    if item.provider
                        && cursor
                            .rules
                            .get(cursor.index)
                            .is_some_and(|rule| rule.pointer("/rule_set/0") == Some(&item.operand))
                    {
                        return Ok(Ordered::MissingResolve {
                            source: index,
                            target: cursor.index,
                        });
                    }
                    return Err(lost);
                }
                cursor.index += 1;
                resolved = true;
            }
            batch
                .get_or_insert_with(|| Batch::new(index, item.field, item.target))
                .push(item)?;
        }
        cursor.finish(batch, rules.len())?;
        if super::dns::split_policy(source) && last_target == "DIRECT" && !resolved {
            if cursor.rules.get(cursor.index) != Some(&super::dns::resolve(source)) {
                return Err(RouteIssue {
                    source: rules.len(),
                    code: ImpactCode::ProtectionLost,
                });
            }
            cursor.index += 1;
        }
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
        Ok(Ordered::Verified(cursor.spans))
    }
}
