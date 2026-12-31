//! Normalize external Clash lists only on the disposable source copy. This
//! leaves every line available for the same predicate audit as inline data.
use super::Origin;
use crate::singbox::render::TranslationIssue;
use serde_yaml::Value;
use std::collections::{BTreeMap, BTreeSet};

const INVALID: TranslationIssue = TranslationIssue::Provider;
const MAX_LINES: usize = 250_000;
const MAX_BYTES: usize = 32 * 1024 * 1024;

fn lines(input: &str, format: &str, remaining: &mut usize) -> Result<Vec<Value>, TranslationIssue> {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    let entries = match format {
        "yaml" => {
            let mut document: Value = serde_yaml::from_str(text).map_err(|_error| INVALID)?;
            let Some(Value::Sequence(items)) =
                document.as_mapping_mut().and_then(|v| v.remove("payload"))
            else {
                return Err(INVALID);
            };
            items
        }
        "text" => text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#') && !s.starts_with("//"))
            .take(*remaining + 1)
            .map(Value::from)
            .collect(),
        _ => return Err(INVALID),
    };
    *remaining = remaining.checked_sub(entries.len()).ok_or(INVALID)?;
    if entries.is_empty()
        || entries.iter().any(|v| {
            v.as_str()
                .is_none_or(|s| s.trim().is_empty() || s.chars().any(char::is_control))
        })
    {
        return Err(INVALID);
    }
    Ok(entries)
}

pub(in crate::singbox) fn referenced(source: &Value) -> Result<BTreeSet<String>, TranslationIssue> {
    Ok(Origin::collect(source)
        .map_err(|_issue| INVALID)?
        .into_keys()
        .collect())
}

pub(in crate::singbox) fn expand(
    source: &mut Value,
    bodies: Vec<(String, String)>,
) -> Result<(), TranslationIssue> {
    let mut bytes = MAX_BYTES;
    let mut remaining = MAX_LINES;
    let mut supplied = BTreeMap::new();
    for (id, body) in bodies {
        bytes = bytes.checked_sub(body.len()).ok_or(INVALID)?;
        if supplied.insert(id, body).is_some() || supplied.len() > super::MAX_SETS {
            return Err(INVALID);
        }
    }
    let Some(definitions) = source.get("rule-providers") else {
        return if supplied.is_empty() {
            Ok(())
        } else {
            Err(INVALID)
        };
    };
    let external = |node: &Value| {
        node.get("type").and_then(Value::as_str) != Some("inline")
            && node
                .get("format")
                .is_none_or(|v| matches!(v.as_str(), Some("text" | "yaml")))
    };
    if !definitions
        .as_mapping()
        .ok_or(INVALID)?
        .values()
        .any(external)
        && supplied.is_empty()
    {
        return Ok(());
    }
    let used = referenced(source)?;
    let definitions = source
        .get_mut("rule-providers")
        .and_then(Value::as_mapping_mut)
        .ok_or(INVALID)?;
    definitions
        .retain(|id, node| !external(node) || id.as_str().is_some_and(|name| used.contains(name)));
    for (key, node) in definitions {
        if !external(node) {
            continue;
        }
        let id = key.as_str().ok_or(INVALID)?;
        let body = supplied.remove(id).ok_or(INVALID)?;
        let format = node
            .get("format")
            .map_or(Some("yaml"), Value::as_str)
            .ok_or(INVALID)?;
        if node.get("payload").is_some()
            || node.get("header").is_some()
            || !matches!(
                node.get("type").and_then(Value::as_str),
                Some("file" | "http")
            )
        {
            return Err(INVALID);
        }
        let entries = lines(&body, format, &mut remaining)?;
        let fields = node.as_mapping_mut().ok_or(INVALID)?;
        fields.retain(|key, _| key.as_str() == Some("behavior"));
        fields.insert(Value::from("type"), Value::from("inline"));
        fields.insert(Value::from("payload"), Value::Sequence(entries));
    }
    if !supplied.is_empty() {
        return Err(INVALID);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::{prepare, Host, NativeTrust, Providers};
    const BASE: &str = "mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nrule-providers:\n  test: {type: http, behavior: classical, format: yaml, url: 'https://list.invalid/a?hidden'}\n  unused: {type: file, path: unused.yaml}\nrules: ['RULE-SET,test,REJECT','MATCH,DIRECT']\n";
    const YAML: &str = "payload: ['IP-CIDR,127.0.0.0/8,no-resolve']";

    fn accepts(text: &str, inputs: &[(&str, &str)]) -> bool {
        let Ok(features) = crate::singbox::render::tests::build("1.14.10") else {
            return false;
        };
        let providers = Providers {
            rules: inputs
                .iter()
                .map(|(tag, body)| (tag.to_string(), body.to_string()))
                .collect(),
            ..Providers::default()
        };
        let host = Host {
            profile_id: "x",
            controller_port: 19090,
            secret: "abcdefghijklmnopqrstuvwxyz012345",
        };
        let Ok(pending) = prepare(
            text,
            &features,
            providers,
            NativeTrust::Unconfirmed,
            &host,
            None,
            [0; 32],
        ) else {
            return false;
        };
        let Ok(bound) = pending.bind(BTreeMap::new()) else {
            return false;
        };
        let Ok(config) = bound.finish(&[]) else {
            return false;
        };
        let Ok(result) = serde_json::from_slice::<serde_json::Value>(config.bytes()) else {
            return false;
        };
        !result.to_string().contains("hidden")
            && result
                .pointer("/route/rule_set/0/type")
                .and_then(serde_json::Value::as_str)
                == Some("inline")
    }

    #[test]
    fn external_domains_retain_mixed_case_semantics_and_reject_ambiguous_root_dots() {
        for (behavior, entry) in [
            ("domain", "FoO.invalid"),
            ("domain", "+.FOO.invalid"),
            ("classical", "DOMAIN-SUFFIX,FoO.invalid"),
        ] {
            let source = BASE.replace("classical", behavior);
            let text = source.replace("format: yaml", "format: text");
            assert!(accepts(
                &source,
                &[("test", &format!("payload: ['{entry}']"))]
            ));
            assert!(accepts(&text, &[("test", entry)]));
            assert!(!accepts(&text, &[("test", &format!("{entry}."))]));
        }
    }

    #[test]
    fn exact_snapshot_preserves_flags_and_never_replaces_inline_or_native_data() {
        assert!(accepts(BASE, &[("test", YAML)]));
        let file = BASE
            .replace("type: http", "type: file")
            .replace("url: 'https://list.invalid/a?hidden'", "path: a.txt")
            .replace("format: yaml", "format: text");
        assert!(accepts(
            &file,
            &[(
                "test",
                "\u{feff}# heading\r\nIP-CIDR,127.0.0.0/8,no-resolve\r\n"
            )]
        ));
        for inputs in [
            vec![],
            vec![("test", YAML), ("test", YAML)],
            vec![("unused", YAML)],
            vec![("test", YAML), ("unused", YAML)],
        ] {
            assert!(!accepts(BASE, &inputs));
        }
        for bad in [
            "",
            "payload: []",
            "payload: [123]",
            "payload: ['DOMAIN,ok.invalid','DSCP,1']",
            "DOMAIN,a.invalid",
        ] {
            assert!(!accepts(BASE, &[("test", bad)]));
        }
        for other in [
            BASE.replace("type: http", "type: inline, payload: ['DOMAIN,x.invalid']"),
            BASE.replace("format: yaml", "format: sing-box-json"),
            BASE.replace("format: yaml", "format: srs"),
        ] {
            assert!(!accepts(&other, &[("test", YAML)]));
        }
    }
}
