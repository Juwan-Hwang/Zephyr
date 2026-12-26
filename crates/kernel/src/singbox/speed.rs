//! An authenticated speed-test listener is a host capability. Neither a tag
//! nor a marker supplied by a subscription establishes ownership.
use super::{
    post::{HostIssue, Managed},
    render::Translation,
};
use serde_json::{json, Value};
use serde_yaml::Value as Yaml;
use std::collections::BTreeMap;

pub(super) const GROUP: &str = "ZEPHYR-SPEED-TEST";
const LISTENER: &str = "zephyr-speed-test";
const INVALID: HostIssue = HostIssue::Protection;

// Capture only member losses and the empty-group approximation before
// redacting upstream locations. A matching name alone never clears them.
pub(super) struct MemberWarnings {
    source_index: usize,
    positions: Vec<usize>,
}

impl MemberWarnings {
    pub(super) fn capture(source: &Yaml, diagnostics: &[submorph::Diagnostic]) -> Option<Self> {
        let source_index = source
            .get("proxy-groups")?
            .as_sequence()?
            .iter()
            .position(|group| group.get("name").and_then(Yaml::as_str) == Some(GROUP))?;
        let location = submorph::diag::group_loc(GROUP);
        let positions = diagnostics
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                (item.location == location
                    && item.severity == submorph::Severity::Warning
                    && matches!(
                        (item.kind, item.field.as_deref()),
                        (submorph::Kind::FieldDropped, Some("proxies"))
                            | (submorph::Kind::Approximated, None)
                    ))
                .then_some(i)
            })
            .collect();
        Some(Self {
            source_index,
            positions,
        })
    }
}

pub struct SpeedTest<'a> {
    pub owner: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub port: u16,
}

pub(super) fn owned(source: &Yaml, proof: &SpeedTest<'_>) -> Result<usize, HostIssue> {
    if proof.owner.is_empty()
        || proof.username.is_empty()
        || proof.password.is_empty()
        || proof.port == 0
    {
        return Err(INVALID);
    }
    let mut index = None;
    let mut listener = false;
    for (key, name, expected) in [
        (
            "proxy-groups",
            GROUP,
            json!({"name":GROUP,"type":"select","hidden":true,"include-all":true,
            "exclude-type":"Direct|Compatible|Pass","proxies":["REJECT"],"x-zephyr-owner":proof.owner}),
        ),
        (
            "listeners",
            LISTENER,
            json!({"name":LISTENER,"type":"mixed","listen":"127.0.0.1","port":proof.port,
            "proxy":GROUP,"udp":false,"users":[{"username":proof.username,"password":proof.password}]}),
        ),
    ] {
        let items = source.get(key).and_then(Yaml::as_sequence).ok_or(INVALID)?;
        for (i, item) in items.iter().enumerate() {
            if item.get("name").and_then(Yaml::as_str) != Some(name) {
                continue;
            }
            if serde_json::to_value(item).map_err(|_error| INVALID)? != expected {
                return Err(INVALID);
            }
            if name == GROUP {
                if index.replace(i).is_some() {
                    return Err(INVALID);
                }
            } else if std::mem::replace(&mut listener, true) {
                return Err(INVALID);
            }
        }
    }
    if !listener {
        return Err(INVALID);
    }
    index.ok_or(INVALID)
}

// Recompute from the immutable profile and final target types on every
// preparation. Do not carry a previous member list across provider refresh.
pub(super) fn selector(translation: &Translation) -> Result<Value, HostIssue> {
    let source = &translation.source;
    let output = &translation.output;
    if source
        .get("proxy-providers")
        .is_some_and(|v| !v.as_mapping().is_some_and(serde_yaml::Mapping::is_empty))
    {
        return Err(HostIssue::SpeedTestProviders);
    }
    let types: BTreeMap<_, _> = ["outbounds", "endpoints"]
        .into_iter()
        .filter_map(|k| output.get(k)?.as_array())
        .flatten()
        .filter_map(|v| Some((v.get("tag")?.as_str()?, v.get("type")?.as_str()?)))
        .collect();
    let mut members = vec!["REJECT"];
    let nodes = source
        .get("proxies")
        .and_then(Yaml::as_sequence)
        .map_or(&[][..], Vec::as_slice);
    for &index in &translation.expansion.automatic {
        let node = nodes.get(index).ok_or(INVALID)?;
        let name = node.get("name").and_then(Yaml::as_str).ok_or(INVALID)?;
        let kind = node.get("type").and_then(Yaml::as_str).ok_or(INVALID)?;
        if matches!(
            kind.to_ascii_lowercase().as_str(),
            "direct" | "compatible" | "pass" | "reject"
        ) {
            continue;
        }
        match types.get(name).copied() {
            None | Some("direct" | "block" | "selector" | "urltest" | "dns") => {}
            Some(_) => members.push(name),
        }
    }
    Ok(json!({"type":"selector","tag":GROUP,"default":"REJECT","outbounds":members}))
}

impl Managed {
    pub fn with_speed_test(mut self, proof: &SpeedTest<'_>) -> Result<Self, HostIssue> {
        let index = owned(&self.0.source, proof)?;
        let expected = selector(&self.0)?;
        let outbounds = self
            .0
            .output
            .get_mut("outbounds")
            .and_then(Value::as_array_mut)
            .ok_or(INVALID)?;
        let group = outbounds
            .iter_mut()
            .find(|item| item.get("tag").and_then(Value::as_str) == Some(GROUP))
            .ok_or(INVALID)?;
        *group = expected;
        if !outbounds
            .iter()
            .any(|item| item.get("tag").and_then(Value::as_str) == Some("REJECT"))
        {
            outbounds.push(json!({"tag":"REJECT","type":"block"}));
        }
        if let Some(warnings) = self.0.speed_warnings.take() {
            if warnings.source_index != index {
                return Err(INVALID);
            }
            // The host pass may append diagnostics. The original positions
            // remain valid until this single, ordered removal.
            let mut positions = warnings.positions.into_iter().peekable();
            let mut next = 0;
            self.0.report.diagnostics.retain(|_| {
                let keep = positions.next_if_eq(&next).is_none();
                next += 1;
                keep
            });
        }
        self.2 = Some(index);
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::singbox::{
        post::Host,
        render::{tests::build, translate, Providers},
        NativeTrust,
    };

    const CONFIG: &str = "mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nproxies: [{name: E, type: http, server: 127.0.0.1, port: 11080}]\nproxy-groups: [{name: ZEPHYR-SPEED-TEST, type: select, include-all: true, exclude-type: 'Direct|Compatible|Pass', proxies: [REJECT], hidden: true, x-zephyr-owner: owned}]\nlisteners: [{name: zephyr-speed-test, type: mixed, listen: 127.0.0.1, port: 12345, proxy: ZEPHYR-SPEED-TEST, udp: false, users: [{username: user, password: private}]}]\nrules: ['MATCH,DIRECT']\n";
    const PROOF: SpeedTest<'static> = SpeedTest {
        owner: "owned",
        username: "user",
        password: "private",
        port: 12345,
    };
    fn managed(source: &str) -> Result<Managed, HostIssue> {
        let features = build("1.14.10").map_err(|_error| INVALID)?;
        translate(
            source,
            &features,
            Providers::default(),
            NativeTrust::Unconfirmed,
        )
        .map_err(|_error| INVALID)?
        .apply_host(&Host {
            profile_id: "local",
            controller_port: 19090,
            secret: "abcdefghijklmnopqrstuvwxyz012345",
        })
    }

    #[test]
    fn checked_diagnostic_choices_are_never_restored_as_user_pins() -> Result<(), HostIssue> {
        let audit = managed(CONFIG)?
            .with_speed_test(&PROOF)?
            .collect_rules([0; 32])
            .and_then(|pending| pending.bind(BTreeMap::new()))
            .map_err(|_issue| INVALID)?
            .finish(&[])
            .map_err(|_issue| INVALID)?;
        let output: Value = serde_json::from_slice(audit.bytes()).map_err(|_json| INVALID)?;
        let mut proxies = serde_json::Map::new();
        for entry in output
            .get("outbounds")
            .and_then(Value::as_array)
            .ok_or(INVALID)?
        {
            if entry.get("type").and_then(Value::as_str) == Some("selector") {
                let tag = entry.get("tag").and_then(Value::as_str).ok_or(INVALID)?;
                let now = if tag == GROUP { "E" } else { "DIRECT" };
                proxies.insert(
                    tag.to_owned(),
                    json!({"type":"Selector","name":tag,"now":now,"all":entry.get("outbounds")}),
                );
            }
        }
        let mut live = json!({"proxies":proxies});
        let choices = audit
            .read_selections(live.to_string().as_bytes())
            .map_err(|_issue| INVALID)?;
        assert_eq!(choices.len(), 1);
        assert_eq!(choices.first().ok_or(INVALID)?.pair().group, "GLOBAL");
        *live.pointer_mut("/proxies/GLOBAL/now").ok_or(INVALID)? = json!(GROUP);
        assert!(audit.read_selections(live.to_string().as_bytes()).is_err());
        Ok(())
    }

    #[test]
    fn only_owned_rebuilt_members_lose_their_warnings() -> Result<(), HostIssue> {
        let groups = |value: &Managed| {
            value
                .0
                .report
                .diagnostics
                .iter()
                .filter(|d| d.location == "group")
                .map(|d| d.kind)
                .collect::<Vec<_>>()
        };
        let empty = CONFIG.replace("{name: E, type: http, server: 127.0.0.1, port: 11080}", "");
        for source in [CONFIG, &empty] {
            let initial = managed(source)?;
            assert!(groups(&initial).contains(&crate::render::DiagKind::FieldDropped));
            assert!(groups(&initial.with_speed_test(&PROOF)?).is_empty());
            let denied = SpeedTest {
                owner: "unrelated",
                ..PROOF
            };
            assert_eq!(
                managed(source)?.with_speed_test(&denied).err(),
                Some(INVALID)
            );
        }
        for member in ["E", "DIRECT"] {
            let other = format!("{{name: normal, type: fallback, proxies: [{member}]}}");
            for source in [
                CONFIG.replace("proxy-groups: [", &format!("proxy-groups: [{other}, ")),
                CONFIG.replace("owned}]", &format!("owned}}, {other}]")),
            ] {
                let value = managed(&source)?.with_speed_test(&PROOF)?;
                assert_eq!(groups(&value), vec![crate::render::DiagKind::Approximated]);
                assert!(value
                    .collect_rules([0; 32])
                    .and_then(|p| p.bind(BTreeMap::new()))
                    .map_err(|_e| INVALID)?
                    .finish(&[])
                    .is_ok());
            }
        }
        Ok(())
    }

    #[test]
    fn provider_refresh_uses_automatic_order_and_rechecks_the_host() -> Result<(), &'static str> {
        let features = build("1.14.10").map_err(|_issue| "build")?;
        let host = Host {
            profile_id: "local",
            controller_port: 19090,
            secret: "abcdefghijklmnopqrstuvwxyz012345",
        };
        let source = CONFIG.replace("proxies: [{name: E,", "proxies: [{name: Z, type: http, server: 127.0.0.1, port: 11081}, {name: E,")
            + "proxy-providers:\n  z: {type: inline, payload: [{name: A, type: http, server: 127.0.0.1, port: 11082}]}\n  a: {type: http, url: 'https://list.invalid/'}\n";
        let run = |text: &str, body: &str, proof: Option<&SpeedTest<'_>>| {
            let plan =
                crate::managed::ProviderPlan::collect_with_speed(text, "local", [0; 32], proof)
                    .map_err(|_issue| "plan")?;
            assert_eq!(plan.requests().len(), 1);
            let data = plan
                .requests()
                .keys()
                .map(|key| (key.clone(), std::sync::Arc::from(body.as_bytes())))
                .collect();
            let providers = plan.bind(data).map_err(|_issue| "provider")?;
            crate::managed::prepare(
                text,
                &features,
                providers,
                NativeTrust::Unconfirmed,
                &host,
                proof,
                [0; 32],
            )
            .map_err(|_issue| "prepare")?
            .bind(BTreeMap::new())
            .map_err(|_issue| "bind")?
            .finish(&[])
            .map_err(|_issue| "audit")
        };
        let first = "proxies: [{name: S, type: http, server: 127.0.0.1, port: 11083}, {name: B, type: http, server: 127.0.0.1, port: 11084}]";
        for (body, expected) in [
            (first, json!(["REJECT", "E", "Z", "S", "B", "A"])),
            ("proxies: [{name: C, type: http, server: 127.0.0.1, port: 11085}, {name: S, type: direct}]", json!(["REJECT", "E", "Z", "C", "A"])),
        ] {
            let result = run(&source, body, Some(&PROOF))?;
            let output: Value = serde_json::from_slice(result.bytes()).map_err(|_error| "json")?;
            assert_eq!(output.pointer("/outbounds/0/outbounds"), Some(&expected));
            assert_eq!(output.pointer("/outbounds/0/default"), Some(&json!("REJECT")));
        }
        assert_eq!(run(&source, first, None).err(), Some("plan"));
        assert_eq!(
            run(
                &source.replace("password: private", "password: forged"),
                first,
                Some(&PROOF)
            )
            .err(),
            Some("plan")
        );
        Ok(())
    }

    #[test]
    fn host_proof_binds_both_objects_and_refresh_rebuilds_the_members() -> Result<(), HostIssue> {
        for (field, value) in [
            ("owned", "forged"),
            ("private", "wrong"),
            ("udp: false", "udp: true"),
            ("Direct|Compatible|Pass", "Direct"),
        ] {
            assert_eq!(
                managed(&CONFIG.replace(field, value))?
                    .with_speed_test(&PROOF)
                    .err(),
                Some(INVALID)
            );
        }
        for (source, members) in [
            (CONFIG.to_owned(), json!(["REJECT", "E"])),
            (
                CONFIG.replace("name: E,", "name: NEW,"),
                json!(["REJECT", "NEW"]),
            ),
            (
                CONFIG.replace("{name: E, type: http, server: 127.0.0.1, port: 11080}", ""),
                json!(["REJECT"]),
            ),
        ] {
            let approved = managed(&source)?.with_speed_test(&PROOF)?;
            assert_eq!(
                approved.0.output.pointer("/outbounds/0/outbounds"),
                Some(&members)
            );
            assert_eq!(
                approved.0.output.pointer("/outbounds/0/default"),
                Some(&json!("REJECT"))
            );
            let mut bound = approved
                .collect_rules([1; 32])
                .and_then(|pending| pending.bind(BTreeMap::new()))
                .map_err(|_error| INVALID)?;
            assert!(bound.audit_paths(&[]).is_ok());
            assert!(bound.audit_listeners().is_ok());
            *bound
                .managed
                .0
                .output
                .pointer_mut("/outbounds/0/outbounds/0")
                .ok_or(INVALID)? = json!("DIRECT");
            assert!(bound.audit_paths(&[]).is_err());
        }
        let mut pending = managed(CONFIG)?;
        pending
            .0
            .source
            .as_mapping_mut()
            .ok_or(INVALID)?
            .insert(Yaml::from("proxy-providers"), Yaml::from("pending"));
        assert_eq!(
            pending.with_speed_test(&PROOF).err(),
            Some(HostIssue::SpeedTestProviders)
        );
        Ok(())
    }
}
