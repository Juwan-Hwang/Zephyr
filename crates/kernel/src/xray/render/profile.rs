//! Adapt only host-owned listeners and tuning fields. Leave all routing,
//! DNS, transport and group settings for the final target audit.
use crate::mihomo::{speed, SpeedTest};
use serde_yaml::Value;
use std::collections::BTreeMap;

pub(crate) fn document(effective: &str, speed: Option<&SpeedTest<'_>>) -> Option<(Value, u16)> {
    let mut doc: Value = serde_yaml::from_str(effective).ok()?;
    doc.apply_merge().ok()?;
    if let Some(proof) = speed {
        if !proof.isolated(effective) || doc.get("listeners")?.as_sequence()?.len() != 1 {
            return None;
        }
        let slot = speed::owned(&doc, proof)?;
        doc.get_mut("proxy-groups")?.as_sequence_mut()?.remove(slot);
        doc.as_mapping_mut()?.remove("listeners")?;
    }
    let root = doc.as_mapping_mut()?;
    let mixed = u16::try_from(root.get("mixed-port")?.as_u64()?).ok()?;
    if mixed == 0 {
        return None;
    }
    for key in [
        "external-controller",
        "secret",
        "unified-delay",
        "tcp-concurrent",
        "keep-alive-interval",
        "keep-alive-idle",
        "find-process-mode",
    ] {
        root.remove(key);
    }
    if let Some(profile) = root.remove("profile") {
        for (key, value) in profile.as_mapping()? {
            if !matches!(key.as_str()?, "store-selected" | "store-fake-ip") || !value.is_bool() {
                return None;
            }
        }
    }
    if let Some(tun) = root.remove("tun") {
        if tun.as_mapping()?.len() != 1 || tun.get("enable")?.as_bool()? {
            return None;
        }
    }
    for key in ["socks-port", "port"] {
        if let Some(port) = root.remove(key) {
            if port.as_u64()? != 0 {
                return None;
            }
        }
    }
    Some((doc, mixed))
}

pub(crate) fn serialize(doc: &Value) -> Option<String> {
    let text = serde_yaml::to_string(doc).ok()?;
    (serde_yaml::from_str::<Value>(&text).ok()?.eq(doc)).then_some(text)
}

/// A fresh profile has no authenticated controller readback. Keep its
/// ordered defaults, except for an explicit, uniquely resolved saved choice.
/// The returned input still requires a complete render, audit and self-check.
#[must_use]
pub fn profile_input(
    effective: &str,
    speed: Option<&SpeedTest<'_>>,
    remembered: Option<(Option<&str>, &str)>,
) -> Option<(String, u16, BTreeMap<usize, usize>)> {
    let (doc, mixed) = document(effective, speed)?;
    if crate::mihomo::configured_mode(doc.as_mapping()?)? != crate::control::Mode::Rule {
        return None;
    }
    let mut pins = BTreeMap::new();
    if let Some((saved_group, member)) = remembered {
        let group = saved_group.or_else(|| crate::mihomo::remembered_group(&doc, member, false))?;
        let (index, entry) = unique(
            doc.get("proxy-groups")?.as_sequence()?,
            |entry| entry.get("name")?.as_str(),
            group,
        )?;
        if entry.get("type")?.as_str()? != "select" {
            return None;
        }
        let (position, _) = unique(entry.get("proxies")?.as_sequence()?, Value::as_str, member)?;
        pins.insert(index, position);
    }
    Some((serialize(&doc)?, mixed, pins))
}

fn unique<'a>(
    values: &'a [Value],
    name: impl Fn(&Value) -> Option<&str>,
    wanted: &str,
) -> Option<(usize, &'a Value)> {
    let mut matches = values
        .iter()
        .enumerate()
        .filter(|(_, item)| name(item) == Some(wanted));
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "mixed-port: 7892
mode: rule
secret: private
proxy-groups: [{name: Pick, type: select, proxies: [DIRECT, Remote]}]
rules: ['MATCH,Pick']
";

    #[test]
    fn fresh_target_keeps_defaults_or_the_unique_remembered_path() -> Result<(), &'static str> {
        let (text, port, choices) = profile_input(DOC, None, None).ok_or("defaults")?;
        assert_eq!(port, 7892);
        assert!(choices.is_empty());
        assert!(text.contains("MATCH,Pick") && !text.contains("private"));
        let pinned = |source: &str| profile_input(source, None, Some((Some("Pick"), "Remote")));
        assert_eq!(pinned(DOC).ok_or("saved")?.2, BTreeMap::from([(0, 1)]));
        let infer = |source: &str| profile_input(source, None, Some((None, "Remote")));
        assert_eq!(infer(DOC).ok_or("inferred")?.2, BTreeMap::from([(0, 1)]));
        let ambiguous = DOC.replace(
            "[{name: Pick",
            "[{name: Other, type: select, proxies: [Remote]}, {name: Pick",
        );
        assert!(infer(&ambiguous).is_none());
        assert!(pinned(&ambiguous).is_some());
        for invalid in [
            DOC.replace("Remote", "Different"),
            DOC.replace("DIRECT", "Remote"),
            DOC.replace("select", "load-balance"),
            DOC.replace("mode: rule", "mode: global"),
            format!("{DOC}tun: {{enable: true}}"),
            format!("{DOC}port: 7889"),
        ] {
            assert!(pinned(&invalid).is_none());
        }
        Ok(())
    }
}
