//! Mihomo matches the name without the DNS root dot. Sing-box keeps the
//! client's spelling for routing. Expand predicates only on translated routes,
//! leaving DNS policies, native outbounds and source references untouched.
use serde_json::Value;

const FIELDS: [&str; 4] = ["domain", "domain_suffix", "domain_keyword", "domain_regex"];

// Restrict regex translation to the common subset where we can append an
// optional root dot without letting the expression itself consume that dot.
// Preserve escapes and flags verbatim. Reject ambiguous alternatives, escapes
// with different engine semantics and an uncertain last character.
fn regex(raw: &str) -> Option<String> {
    let body = raw.strip_prefix("(?i)").unwrap_or(raw).strip_suffix('$')?;
    let mut chars = body.chars();
    let mut non_dot = false;
    while let Some(ch) = chars.next() {
        non_dot = match ch {
            '\\' => {
                if !matches!(chars.next()?, '.' | '-') {
                    return None;
                }
                false
            }
            '[' => {
                let mut safe = true;
                loop {
                    match chars.next()? {
                        ']' => break,
                        '.' => safe = false,
                        c if c.is_ascii_alphanumeric() || c == ',' => {}
                        _ => return None,
                    }
                }
                safe
            }
            '+' => non_dot,
            '^' | '.' | '*' | '?' | '{' | '}' | ',' => false,
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') => true,
            _ => return None,
        };
    }
    non_dot.then(|| format!("(?i){body}[.]?$"))
}

// A leading dot means descendants in a domain list. In a DOMAIN-SUFFIX
// rule (including classical providers) it is part of the operand instead.
pub(super) fn rule_values(field: &str, raw: &str) -> Option<impl Iterator<Item = Value>> {
    if field == "domain_suffix" && raw.starts_with('.') {
        return None;
    }
    values(field, raw)
}

pub(super) fn values(field: &str, raw: &str) -> Option<impl Iterator<Item = Value>> {
    if raw.is_empty() || !raw.is_ascii() || raw.ends_with('.') {
        return None;
    }
    let value = match field {
        "domain_regex" => regex(raw)?,
        "domain" | "domain_suffix" | "domain_keyword" => raw.to_ascii_lowercase(),
        _ => return None,
    };
    let rooted = matches!(field, "domain" | "domain_suffix").then(|| format!("{value}."));
    Some(std::iter::once(value).chain(rooted).map(Value::String))
}

pub(super) fn is_domain(field: &str) -> bool {
    FIELDS.contains(&field)
}

fn expand(rule: &mut Value) {
    for field in FIELDS {
        let Some(items) = rule.get_mut(field).and_then(Value::as_array_mut) else {
            continue;
        };
        let mut converted = Vec::with_capacity(items.len());
        for item in &*items {
            // An unsupported predicate may belong to an unused provider.
            // Source audit refuses it if it survives dependency binding.
            let Some(names) = item.as_str().and_then(|s| values(field, s)) else {
                return;
            };
            converted.extend(names);
        }
        *items = converted;
    }
}

pub(super) fn expand_routes(output: &mut Value) {
    for route in output
        .pointer_mut("/route/rules")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        expand(route);
    }
    for set in output
        .pointer_mut("/route/rule_set")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        for rule in set
            .get_mut("rules")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            expand(rule);
        }
    }
}
