//! Compile a single, explicitly selected proxy path. Never start from either
//! runtime config: listeners, providers and automatic tests must not survive.
use super::{render, NativeTrust};
use crate::{
    bridge::SourceId,
    canonical::{target_form, Projection, VARIANT_KEYS},
    comparison::PROBE_TAG,
    BuildFeatures, Canonical, Feature, KernelKind, Mihomo,
};
use serde_json::{json, Value as Json};
use serde_yaml::Value as Yaml;
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, net::IpAddr};

/// Contains credentials, not a diagnostic or IPC type.
pub struct ProbePath {
    mihomo: Vec<Yaml>,
    singbox: Vec<Json>,
    source: SourceId,
    revision: [u8; 32],
    build: BuildFeatures,
}

fn label(index: usize) -> String {
    if index == 0 {
        PROBE_TAG.to_owned()
    } else {
        format!("probe-hop-{index}")
    }
}

// Limit the first supported set to self-contained TCP paths. A DNS lookup
// for the server, a plugin or a local file would need separate authorization.
fn supported(node: &Yaml) -> Option<()> {
    let kind = node.get("type")?.as_str()?;
    let server = node
        .get("server")?
        .as_str()?
        .parse::<IpAddr>()
        .ok()?
        .to_canonical();
    if server.is_unspecified()
        || server.is_loopback()
        || server.is_multicast()
        || !(1..=65535).contains(&node.get("port")?.as_u64()?)
        || node.get("udp").is_some_and(|value| !value.is_bool())
    {
        return None;
    }
    let extra = match kind {
        "ss" => "cipher",
        "http" | "socks5" => "username",
        _ => return None,
    };
    for (key, value) in node.as_mapping()? {
        match key.as_str()? {
            "name" | "server" | "type" | "port" | "udp" | "dialer-proxy" => {}
            field if (field == extra || field == "password") && value.is_string() => {}
            _ => return None,
        }
    }
    Some(())
}

fn chain(document: &Yaml, slot: usize) -> Option<Vec<Yaml>> {
    let nodes = document.get("proxies")?.as_sequence()?;
    let mut names = BTreeMap::new();
    for node in nodes {
        let name = node.get("name")?.as_str()?;
        if name.trim().is_empty() || names.insert(name, node).is_some() {
            return None;
        }
    }
    let mut path = Vec::new();
    let mut next = Some(nodes.get(slot)?.get("name")?.as_str()?);
    while let Some(name) = next {
        let node = names.remove(name)?;
        if path.len() >= 16 || target_form(node, KernelKind::SingBox.id())?.as_ref() != node {
            return None;
        }
        let mut copy = node.as_mapping()?.clone();
        for key in VARIANT_KEYS {
            copy.remove(key);
        }
        copy.insert(Yaml::from("name"), Yaml::from(label(path.len())));
        next = match node.get("dialer-proxy") {
            Some(target) => {
                copy.insert(
                    Yaml::from("dialer-proxy"),
                    Yaml::from(label(path.len() + 1)),
                );
                Some(target.as_str()?)
            }
            None => None,
        };
        let proxy = Yaml::Mapping(copy);
        supported(&proxy)?;
        path.push(proxy);
    }
    Some(path)
}

fn matches(node: &Yaml, outbound: &Json) -> Option<()> {
    let protocol = match node.get("type")?.as_str()? {
        "socks5" => "socks",
        "ss" => "shadowsocks",
        "http" => "http",
        _ => return None,
    };
    if outbound.get("type")?.as_str()? != protocol
        || outbound.get("server_port")?.as_u64()? != node.get("port")?.as_u64()?
    {
        return None;
    }
    for (key, target) in [
        ("name", "tag"),
        ("server", "server"),
        ("dialer-proxy", "detour"),
        ("cipher", "method"),
        ("username", "username"),
        ("password", "password"),
    ] {
        match (node.get(key), outbound.get(target)) {
            (None, None) => {}
            (Some(Yaml::String(a)), Some(Json::String(b))) if a == b => {}
            _ => return None,
        }
    }
    Some(())
}

impl ProbePath {
    #[must_use]
    pub fn compile(source: &str, slot: usize, build: &BuildFeatures) -> Option<Self> {
        if !build.identity.valid() || !build.advertised.as_ref()?.contains(&Feature::ClashApi) {
            return None;
        }
        let mihomo = chain(&render::document(source).ok()?, slot)?;
        let mut fields = serde_yaml::Mapping::new();
        fields.insert(Yaml::from("proxies"), Yaml::Sequence(mihomo.clone()));
        let root = Yaml::Mapping(fields);
        if !matches!(
            Mihomo::default().project(Canonical::Parsed(&root), None),
            Projection::Identity
        ) {
            return None;
        }
        let converted = render::translate(
            &serde_yaml::to_string(&root).ok()?,
            build,
            render::Providers::default(),
            NativeTrust::Unconfirmed,
        )
        .ok()?;
        let outbounds = converted.output.get("outbounds")?.as_array()?;
        let mut singbox = Vec::new();
        for node in &mihomo {
            let name = node.get("name")?.as_str()?;
            let mut found = outbounds
                .iter()
                .filter(|o| o.get("tag").and_then(Json::as_str) == Some(name));
            let outbound = found.next()?;
            matches(node, outbound)?;
            if found.next().is_some() {
                return None;
            }
            singbox.push(outbound.clone());
        }
        Some(Self {
            mihomo,
            singbox,
            source: SourceId::proxy_slot(slot)?,
            revision: Sha256::digest(source.as_bytes()).into(),
            build: build.clone(),
        })
    }

    #[must_use]
    pub const fn source(&self) -> &SourceId {
        &self.source
    }

    #[must_use]
    pub const fn build(&self) -> &BuildFeatures {
        &self.build
    }

    #[must_use]
    pub const fn revision(&self) -> [u8; 32] {
        self.revision
    }

    /// The host reserves a new port and generates a new secret for each run.
    #[must_use]
    pub fn config(&self, kind: KernelKind, port: u16, secret: &str) -> Option<Vec<u8>> {
        let endpoint = format!("127.0.0.1:{port}");
        if !crate::launch_policy::controller(&endpoint, secret) {
            return None;
        }
        match kind {
            KernelKind::Mihomo => serde_yaml::to_string(&json!({
                "external-controller": endpoint, "secret": secret, "log-level": "silent",
                "proxies": self.mihomo, "rules": ["MATCH,REJECT"]
            }))
            .ok()
            .map(String::into_bytes),
            KernelKind::SingBox => serde_json::to_vec(&json!({
                "experimental": {"clash_api": {"external_controller": endpoint, "secret": secret}},
                "log": {"disabled": true}, "outbounds": self.singbox,
                "route": {"rules": [{"action":"reject"}]}
            }))
            .ok(),
            KernelKind::Xray => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render::tests::build;

    const SECRET: &str = "abcdefghijklmnopqrstuvwxyz012345";
    const TEXT: &str = "mixed-port: 7890\ntun: {enable: true}\nsecret: old-secret\nproxies:
  - {name: unused, type: http, server: private.invalid, port: 80, password: other-secret}
  - {name: selected, type: socks5, server: 192.0.2.1, port: 1080, username: example, password: sample, dialer-proxy: parent}
  - {name: parent, type: http, server: 192.0.2.2, port: 8080}
proxy-groups: [{name: auto, type: url-test, proxies: [unused], url: 'https://private.invalid/'}]\n";

    #[test]
    fn only_the_requested_chain_and_a_private_controller_survive(
    ) -> Result<(), render::TranslationIssue> {
        let build = build("1.14.10")?;
        let path =
            ProbePath::compile(TEXT, 1, &build).ok_or(render::TranslationIssue::InvalidOutput)?;
        assert_eq!(path.source().as_str(), "proxy:1");
        assert_eq!(
            path.revision(),
            <[u8; 32]>::from(Sha256::digest(TEXT.as_bytes()))
        );
        for kind in [KernelKind::Mihomo, KernelKind::SingBox] {
            assert!(path.config(kind, 0, SECRET).is_none());
            assert!(path.config(kind, 1234, "weak").is_none());
            let bytes = path
                .config(kind, 1234, SECRET)
                .ok_or(render::TranslationIssue::InvalidOutput)?;
            let text = String::from_utf8_lossy(&bytes);
            for excluded in [
                "tun",
                "mixed-port",
                "url-test",
                "old-secret",
                "other-secret",
                "private.invalid",
                "selected",
                "parent",
            ] {
                assert!(!text.contains(excluded));
            }
            for required in [
                "127.0.0.1:1234",
                SECRET,
                "192.0.2.1",
                "192.0.2.2",
                "sample",
                PROBE_TAG,
                "probe-hop-1",
            ] {
                assert!(text.contains(required));
            }
        }
        assert!(path.config(KernelKind::Xray, 1234, SECRET).is_none());
        Ok(())
    }

    #[test]
    fn no_probe_for_unverified_chains_or_external_dependencies(
    ) -> Result<(), render::TranslationIssue> {
        let mut features = build("1.14.10")?;
        for altered in [
            TEXT.replace("dialer-proxy: parent", "dialer-proxy: selected"),
            TEXT.replace("dialer-proxy: parent", "dialer-proxy: missing"),
            TEXT.replace("name: unused", "name: parent"),
            TEXT.replace("192.0.2.2", "::ffff:127.0.0.1"),
            TEXT.replace("192.0.2.1", "server.invalid"),
            TEXT.replace("port: 8080", "port: 8080, plugin: unverified"),
            TEXT.replace(
                "port: 8080",
                "port: 8080, x-variants: {sing-box: {port: 99}}",
            ),
        ] {
            assert!(ProbePath::compile(&altered, 1, &features).is_none());
        }
        assert!(ProbePath::compile(TEXT, 3, &features).is_none());
        features.advertised = Some(vec![]);
        assert!(ProbePath::compile(TEXT, 1, &features).is_none());
        Ok(())
    }
}
