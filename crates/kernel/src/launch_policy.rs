//! Independent admission check for an elevated snapshot. A digest is only a
//! freshness check. No user-provided paths or resource writers are authorized.
use crate::KernelKind;
use std::net::{Ipv4Addr, SocketAddr};

impl KernelKind {
    /// Permit only self-contained TUN snapshots with one managed controller.
    /// A persistent pool needs its own verified writer before it can be used.
    #[must_use]
    pub fn permits_private_tun(self, bytes: &[u8]) -> bool {
        match self {
            Self::Mihomo => bundled(bytes).is_some(),
            Self::SingBox => crate::singbox::private_tun(bytes),
            Self::Xray => false,
        }
    }
}

pub(crate) fn controller(endpoint: &str, secret: &str) -> bool {
    endpoint
        .parse::<SocketAddr>()
        .is_ok_and(|addr| addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0)
        && secret.len() == 32
        && secret.bytes().all(|c| c.is_ascii_alphanumeric())
}

fn bundled(bytes: &[u8]) -> Option<()> {
    use serde_yaml::Value;
    fn independent(value: &Value, depth: usize) -> Option<()> {
        if depth > 64 {
            return None;
        }
        match value {
            Value::Mapping(map) => {
                for (key, item) in map {
                    let name = key.as_str()?;
                    let lower = name.to_ascii_lowercase();
                    if lower.starts_with("external-") && name != "external-controller"
                        || lower == "secret" && name != "secret"
                        || matches!(
                            lower.as_str(),
                            "<<" | "path"
                                | "file"
                                | "directory"
                                | "script"
                                | "plugin"
                                | "certificate"
                                | "private-key"
                                | "tls"
                                | "geox-url"
                                | "geodata-loader"
                                | "geo-auto-update"
                                | "proxy-providers"
                                | "rule-providers"
                                | "sub-rules"
                                | "tunnels"
                                | "ss-config"
                                | "vmess-config"
                                | "tuic-server"
                                | "log-file"
                                | "output"
                        )
                        || lower.ends_with("-path")
                        || lower.ends_with("-file")
                    {
                        return None;
                    }
                    independent(item, depth + 1)?;
                }
            }
            Value::Sequence(items) => {
                for item in items {
                    independent(item, depth + 1)?;
                }
            }
            Value::Tagged(_) => return None,
            Value::Null | Value::String(_) | Value::Number(_) | Value::Bool(_) => {}
        }
        Some(())
    }
    let document: Value = serde_yaml::from_slice(bytes).ok()?;
    independent(&document, 0)?;
    let root = document.as_mapping()?;
    if !controller(
        root.get("external-controller")?.as_str()?,
        root.get("secret")?.as_str()?,
    ) || !root.get("tun")?.get("enable")?.as_bool()?
        || root
            .get("allow-lan")
            .is_some_and(|v| v.as_bool() != Some(false))
        || crate::mihomo::FakePool::read(&document) != crate::mihomo::FakePool::Disabled
    {
        return None;
    }
    if let Some(list) = root.get("listeners") {
        for listener in list.as_sequence()? {
            if listener.get("listen")?.as_str()? != "127.0.0.1" {
                return None;
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn elevated_snapshot_requires_local_controller_tun_and_no_external_writers() {
        let config = "external-controller: 127.0.0.1:9090\nsecret: abcdefghijklmnopqrstuvwxyz012345\ntun: {enable: true}\n";
        let ok = |s: &str| KernelKind::Mihomo.permits_private_tun(s.as_bytes());
        assert!(ok(config));
        for extra in [
            "external-controller-pipe: secret",
            "allow-lan: true",
            "<<: {external-ui: other}",
            "listeners: [{listen: '::'}]",
            "proxy-providers: {}",
            "dns: {enable: true, enhanced-mode: fake-ip}",
        ] {
            assert!(!ok(&format!("{config}{extra}")));
        }
        assert!(!ok(&config.replace("127.0.0.1", "0.0.0.0")));
        assert!(!ok(&config.replace("true", "false")));
        let json = r#"{"experimental":{"clash_api":{"external_controller":"127.0.0.1:9090","secret":"abcdefghijklmnopqrstuvwxyz012345"}},"inbounds":[{"type":"tun","auto_route":true}]}"#;
        let accepts = |s: &str| KernelKind::SingBox.permits_private_tun(s.as_bytes());
        assert!(accepts(json));
        for field in [
            r#""log":{"output":"secret"}"#,
            r#""services":[{}]"#,
            r#""route":{"rule_set":[{"type":"local","path":"unknown"}]}"#,
            r#""inbounds":[]"#,
        ] {
            assert!(!accepts(&json.replacen('{', &format!("{{{field},"), 1)));
        }
        assert!(!accepts(&json.replace("127.0.0.1", "0.0.0.0")));
    }

    #[test]
    fn elevated_singbox_tun_rejects_every_secondary_inbound() {
        let base = r#"{"experimental":{"clash_api":{"external_controller":"127.0.0.1:9090","secret":"abcdefghijklmnopqrstuvwxyz012345"}},"inbounds":[{"type":"tun","auto_route":true}]}"#;
        for (kind, address) in [
            ("mixed", "127.0.0.1"),
            ("socks", "127.0.0.1"),
            ("http", "127.0.0.1"),
            ("direct", "127.0.0.1"),
            ("mixed", "127.0.0.2"),
            ("socks", "::1"),
        ] {
            let config = base.replace(
                "}]}",
                &format!(
                    "}},{{\"type\":\"{kind}\",\"listen\":\"{address}\",\"listen_port\":1001}}]}}"
                ),
            );
            assert!(
                !KernelKind::SingBox.permits_private_tun(config.as_bytes()),
                "accepted {kind} inbound on {address}"
            );
        }
    }
}
