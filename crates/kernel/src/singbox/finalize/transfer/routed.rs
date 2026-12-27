//! Carry the active paths of a bundled primary to a local RPC process. Only
//! remove identified host control surfaces. Keep every policy entry for the
//! target adapter, including rules injected after subscription import.
use super::{BundledSelections, Mode, Value};
use crate::mihomo::{speed, SpeedTest};
use std::collections::BTreeMap;

impl BundledSelections {
    /// Any unsupported network setting stays in the target input and must
    /// pass the adapter's own allowlist before it can become a candidate.
    #[must_use]
    pub fn routed_input(
        &self,
        speed: Option<&SpeedTest<'_>>,
    ) -> Option<(String, u16, BTreeMap<usize, usize>)> {
        if self.mode != Mode::Rule {
            return None;
        }
        let mut doc: Value = serde_yaml::from_str(&self.target).ok()?;
        doc.apply_merge().ok()?;
        if let Some(proof) = speed {
            if !proof.isolated(&self.target) || doc.get("listeners")?.as_sequence()?.len() != 1 {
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
                if !matches!(key.as_str()?, "store-selected" | "store-fake-ip") || !value.is_bool()
                {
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
        let pins = self.routed_paths(&doc)?;
        let text = serde_yaml::to_string(&doc).ok()?;
        (serde_yaml::from_str::<Value>(&text).ok()? == doc).then_some((text, mixed, pins))
    }

    fn routed_paths(&self, root: &Value) -> Option<BTreeMap<usize, usize>> {
        let mut pins = BTreeMap::new();
        if let Some(groups) = root.get("proxy-groups") {
            for (slot, group) in groups.as_sequence()?.iter().enumerate() {
                let name = group.get("name")?.as_str()?;
                let (kind, provider, dialer) = self.choices.route_node(name)?;
                let members = group.get("proxies")?.as_sequence()?;
                let observed = self.choices.members(name)?;
                if !provider.is_empty()
                    || !dialer.is_empty()
                    || members.len() != observed.len()
                    || members
                        .iter()
                        .zip(observed)
                        .any(|(source, live)| source.as_str() != Some(live.as_str()))
                {
                    return None;
                }
                match (group.get("type")?.as_str()?, kind) {
                    ("select", "Selector") => {
                        let member = self.choices.selected(name)?;
                        let position = observed.iter().position(|item| item == member)?;
                        pins.insert(slot, position);
                    }
                    ("load-balance", "LoadBalance") => (),
                    _ => return None,
                }
            }
        }
        if let Some(proxies) = root.get("proxies") {
            for proxy in proxies.as_sequence()? {
                let (kind, provider, dialer) =
                    self.choices.route_node(proxy.get("name")?.as_str()?)?;
                let expected = match proxy.get("type")?.as_str()? {
                    "ss" => "Shadowsocks",
                    protocol => protocol,
                };
                if !provider.is_empty()
                    || !expected.eq_ignore_ascii_case(kind)
                    || proxy.get("dialer-proxy").map_or(Some(""), Value::as_str)? != dialer
                {
                    return None;
                }
            }
        }
        Some(pins)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mihomo::Choices;
    use std::sync::Arc;

    const DOC: &str = r"
mixed-port: 7892
external-controller: 127.0.0.1:9090
secret: private
mode: rule
tun: {enable: false}
profile: {store-fake-ip: true}
proxies: [{name: Remote, type: http, server: 192.0.2.7, port: 8080}]
proxy-groups: [{name: Pick, type: select, proxies: [DIRECT, Remote]}]
rules: ['MATCH,Pick']
";
    const LIVE: &str = r#"{"proxies":{
        "GLOBAL":{"name":"GLOBAL","type":"Selector","provider-name":"","dialer-proxy":"","all":["Pick"],"now":"Pick"},
        "DIRECT":{"name":"DIRECT","type":"Direct","provider-name":"","dialer-proxy":""},
        "Pick":{"name":"Pick","type":"Selector","provider-name":"","dialer-proxy":"","all":["DIRECT","Remote"],"now":"Remote"},
        "Remote":{"name":"Remote","type":"Http","provider-name":"","dialer-proxy":""}}}"#;

    fn input(doc: &str, live: &str, mode: Mode) -> Option<BundledSelections> {
        let choices = Choices::read(doc, live.as_bytes(), br#"{"providers":{}}"#)?;
        BundledSelections::bind("test", doc, mode, Arc::new(choices))
    }

    #[test]
    fn carries_the_selected_path_and_never_exposes_the_prior_controller() -> Result<(), &'static str>
    {
        let transfer = |doc: &str, live: &str, mode| input(doc, live, mode)?.routed_input(None);
        let (text, port, choices) = transfer(DOC, LIVE, Mode::Rule).ok_or("missing selection")?;
        assert_eq!(port, 7892);
        assert_eq!(choices, BTreeMap::from([(0, 1)]));
        assert!(
            text.contains("MATCH,Pick")
                && !text.contains("private")
                && !text.contains("controller")
        );
        assert!(transfer(DOC, LIVE, Mode::Global).is_none());
        assert!(transfer(
            &DOC.replace("[DIRECT, Remote]", "[Remote, DIRECT]"),
            LIVE,
            Mode::Rule
        )
        .is_none());
        assert!(transfer(
            &DOC.replace("enable: false", "enable: true"),
            LIVE,
            Mode::Rule
        )
        .is_none());
        assert!(transfer(DOC, &LIVE.replace("Http", "Socks5"), Mode::Rule).is_none());
        assert!(transfer(&format!("{DOC}port: 8791\n"), LIVE, Mode::Rule).is_none());
        Ok(())
    }
}
