//! Verify ordered rule destinations and the final action independently of the
//! converter. Adjacent domain/IP rules may share a single emitted condition.
use super::groups::{Issue, Projection, Target};
use serde_json::Value;
use std::collections::BTreeSet;
use submorph::model::{Matcher, Rule};

struct Condition {
    field: &'static str,
    value: String,
    merge: bool,
}

fn condition(rule: &Rule, last: bool) -> Option<Condition> {
    if rule.src || last != matches!(rule.matcher, Matcher::Match) {
        return None;
    }
    let (field, value, merge) = match &rule.matcher {
        Matcher::Match => ("network", "tcp,udp".to_owned(), false),
        Matcher::Network(s) if s.eq_ignore_ascii_case("udp") || s.eq_ignore_ascii_case("tcp") => {
            ("network", s.to_ascii_lowercase(), false)
        }
        Matcher::Domain(s) => ("domain", format!("full:{s}"), true),
        Matcher::DomainSuffix(s) => ("domain", format!("domain:{s}"), true),
        Matcher::DomainKeyword(s) => ("domain", format!("keyword:{s}"), true),
        Matcher::IpCidr(s) if rule.no_resolve => ("ip", s.clone(), true),
        Matcher::DstPort(s) if s.parse::<u16>().is_ok_and(|p| p != 0) => ("port", s.clone(), false),
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "unverified submorph matchers always block delivery"
        )]
        _ => return None,
    };
    Some(Condition {
        field,
        value,
        merge,
    })
}

impl Projection {
    /// Keep the inclusive source range of each delivered rule for preview.
    pub fn verify_rules(
        &self,
        source: &[Rule],
        output: &Value,
    ) -> Result<Vec<(usize, usize)>, Issue> {
        let routing = output.get("routing").ok_or(Issue::Delivery)?;
        if source.is_empty()
            || source.len() != self.rules.len()
            || routing.get("domainStrategy").and_then(Value::as_str) != Some("AsIs")
        {
            return Err(Issue::Delivery);
        }
        let mut ranges = Vec::new();
        let rows = routing
            .get("rules")
            .and_then(Value::as_array)
            .ok_or(Issue::Delivery)?;
        let mut cursor = 0;
        for row in rows {
            let start = cursor;
            let invalid = Issue::Rule(start);
            let target = self.rules.get(start).ok_or(invalid)?;
            let tag = if matches!(target, Target::Balancer(_)) {
                "balancerTag"
            } else {
                "outboundTag"
            };
            let fields = row.as_object().ok_or(invalid)?;
            if fields.len() != 2
                || fields.get(tag).and_then(Value::as_str) != Some(target.tag().as_str())
            {
                return Err(invalid);
            }
            let first = condition(source.get(start).ok_or(invalid)?, start + 1 == source.len())
                .ok_or(invalid)?;
            let actual = fields.get(first.field).ok_or(invalid)?;
            if first.merge {
                let mut values = actual.as_array().ok_or(invalid)?.iter();
                let mut seen = BTreeSet::new();
                while self.rules.get(cursor) == Some(target) {
                    let item = condition(
                        source.get(cursor).ok_or(invalid)?,
                        cursor + 1 == source.len(),
                    )
                    .ok_or(Issue::Rule(cursor))?;
                    if !item.merge || first.field != item.field {
                        break;
                    }
                    if seen.insert(item.value.clone())
                        && values.next().and_then(Value::as_str) != Some(item.value.as_str())
                    {
                        return Err(Issue::Rule(cursor));
                    }
                    cursor += 1;
                }
                if values.next().is_some() {
                    return Err(invalid);
                }
            } else if actual.as_str() == Some(first.value.as_str()) {
                cursor += 1;
            } else {
                return Err(invalid);
            }
            ranges.push((start, cursor.checked_sub(1).ok_or(invalid)?));
        }
        if cursor != source.len() {
            return Err(Issue::Rule(cursor));
        }
        Ok(ranges)
    }
}
