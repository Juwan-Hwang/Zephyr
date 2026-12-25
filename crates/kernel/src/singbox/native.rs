//! Local-only sing-box attachments. Inspect an independent view and retain
//! the exact input, including comments, line endings and key order.
use super::document;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeIssue {
    InvalidDocument,
    Controller,
    Listener(usize),
    LocalResource,
    SystemChange,
    Dependency(usize),
}

/// Only this projection goes to IPC. No URLs, raw JSON, credentials, local
/// filenames or controller address are part of the preview.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeEffects {
    pub listeners: Vec<SocketAddr>,
    pub private_controller: bool,
    pub network_access: bool,
    pub local_rule_sets: usize,
}

pub struct NativeConfig<'a> {
    bytes: &'a [u8],
    effects: NativeEffects,
    dependencies: BTreeSet<String>,
}

impl<'a> NativeConfig<'a> {
    #[must_use]
    pub const fn kind(&self) -> crate::KernelKind {
        crate::KernelKind::SingBox
    }

    /// This operation does not open a file, contact a host or spawn a process.
    pub fn inspect(bytes: &'a [u8]) -> Result<Self, NativeIssue> {
        let mut view = document::parse(bytes).ok_or(NativeIssue::InvalidDocument)?;
        let mut effects = NativeEffects {
            network_access: true,
            ..NativeEffects::default()
        };
        inspect_controller(&view, &mut effects)?;
        if let Some(inbounds) = view.get("inbounds") {
            for (index, inbound) in inbounds
                .as_array()
                .ok_or(NativeIssue::InvalidDocument)?
                .iter()
                .enumerate()
            {
                let address = listener(inbound).ok_or(NativeIssue::Listener(index))?;
                effects.listeners.push(address);
            }
        }
        let mut dependencies = BTreeSet::new();
        if let Some(sets) = view.pointer_mut("/route/rule_set") {
            for (index, rule) in sets
                .as_array_mut()
                .ok_or(NativeIssue::InvalidDocument)?
                .iter_mut()
                .enumerate()
            {
                if rule.get("type").and_then(Value::as_str) == Some("local") {
                    let path = rule
                        .as_object_mut()
                        .and_then(|obj| obj.remove("path"))
                        .ok_or(NativeIssue::Dependency(index))?;
                    let name = path
                        .as_str()
                        .filter(|name| safe_dependency(name))
                        .ok_or(NativeIssue::Dependency(index))?;
                    dependencies.insert(name.to_owned());
                } else if rule.get("type").and_then(Value::as_str) != Some("inline") {
                    return Err(NativeIssue::Dependency(index));
                }
            }
        }
        effects.local_rule_sets = dependencies.len();
        inspect_resources(&view, None)?;
        Ok(Self {
            bytes,
            effects,
            dependencies,
        })
    }

    #[must_use]
    pub const fn effects(&self) -> &NativeEffects {
        &self.effects
    }
    #[must_use]
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }
    #[must_use]
    pub const fn dependencies(&self) -> &BTreeSet<String> {
        &self.dependencies
    }
}

fn inspect_controller(view: &Value, effects: &mut NativeEffects) -> Result<(), NativeIssue> {
    if let Some(api) = view.pointer("/experimental/clash_api") {
        let controller = api
            .get("external_controller")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<SocketAddr>().ok());
        if !controller.is_some_and(|addr| addr.ip().is_loopback() && addr.port() != 0)
            || api
                .get("secret")
                .and_then(Value::as_str)
                .is_none_or(|secret| secret.trim().is_empty())
        {
            return Err(NativeIssue::Controller);
        }
        effects.private_controller = true;
    }
    Ok(())
}

fn listener(value: &Value) -> Option<SocketAddr> {
    if !matches!(
        value.get("type")?.as_str()?,
        "http" | "socks" | "mixed" | "direct"
    ) {
        return None;
    }
    let addr = value.get("listen")?.as_str()?.parse::<IpAddr>().ok()?;
    let port = u16::try_from(value.get("listen_port")?.as_u64()?).ok()?;
    (addr.is_loopback() && port != 0).then_some(SocketAddr::new(addr, port))
}

fn safe_dependency(name: &str) -> bool {
    let Some((stem, extension)) = name.split_once('.') else {
        return false;
    };
    !stem.is_empty()
        && name.len() <= 128
        && matches!(extension, "srs" | "json")
        && stem
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'_' | b'-'))
        && !matches!(stem, "con" | "aux" | "nul" | "prn" | "config" | "minimal")
        && !((stem.starts_with("com") || stem.starts_with("lpt")) && stem.len() == 4)
}

fn inspect_resources(value: &Value, parent: Option<&str>) -> Result<(), NativeIssue> {
    match value {
        Value::Object(obj) => {
            for (key, item) in obj {
                // Go accepts some case aliases for struct fields. Do not let a
                // second spelling bypass the checks performed on this view.
                if !key.is_ascii() || key.bytes().any(|b| b.is_ascii_uppercase()) {
                    return Err(NativeIssue::InvalidDocument);
                }
                match key.as_str() {
                    "services" | "endpoints" | "v2ray_api" | "debug" | "platform"
                    | "auto_route" | "auto_redirect" | "system" | "acme" => {
                        return Err(NativeIssue::SystemChange)
                    }
                    "set_system_proxy" if item != false => return Err(NativeIssue::SystemChange),
                    // These are HTTP request fields, not filesystem paths.
                    "path" if parent == Some("transport") && item.is_string() => {}
                    "headers" if parent == Some("transport") && item.is_object() => {}
                    "external_ui"
                    | "external_ui_download_url"
                    | "cache_file"
                    | "plugin"
                    | "output"
                    | "path"
                    | "directory"
                    | "include"
                    | "file" => return Err(NativeIssue::LocalResource),
                    _ if key.ends_with("_path")
                        || key.ends_with("_file")
                        || key.ends_with("_directory") =>
                    {
                        return Err(NativeIssue::LocalResource)
                    }
                    _ => inspect_resources(item, Some(key))?,
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                inspect_resources(item, None)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_bytes_and_exposes_only_effects() -> Result<(), &'static str> {
        let original = br#"{// a local attachment
            "inbounds":[{"type":"mixed","listen":"::1","listen_port":7777}],
            "experimental":{"clash_api":{"external_controller":"127.0.0.1:9999","secret":"sensitive"}},
            "route":{"rule_set":[{"type":"local","path":"private.srs","tag":"secret-tag"}]},
        }"#;
        let inspected = NativeConfig::inspect(original).map_err(|_error| "inspection")?;
        assert!(std::ptr::eq(inspected.bytes(), original.as_slice()));
        let effects = inspected.effects();
        assert_eq!(effects.listeners.len(), 1);
        assert!(effects.private_controller && effects.network_access);
        assert!(inspected.dependencies().contains("private.srs"));
        let summary = serde_json::to_string(effects).map_err(|_error| "summary")?;
        for hidden in ["9999", "sensitive", "private.srs", "secret-tag"] {
            assert!(!summary.contains(hidden));
        }
        let ws = br#"{"outbounds":[{"transport":{"type":"ws","path":"/channel","headers":{"Host":"test.invalid"}}}]}"#;
        assert!(NativeConfig::inspect(ws).is_ok());
        let empty = NativeConfig::inspect(b"{}").map_err(|_error| "no controller")?;
        assert!(!empty.effects().private_controller);
        assert!(empty.effects().listeners.is_empty());
        Ok(())
    }

    #[test]
    fn never_repairs_unsafe_native_input() {
        for doc in [
            r#"{"experimental":{"clash_api":{"external_controller":"127.0.0.1:9999"}}}"#,
            r#"{"experimental":{"clash_api":{"external_controller":"[::]:9999","secret":"x"}}}"#,
            r#"{"Experimental":{"clash_api":{"external_controller":"0.0.0.0:9999"}}}"#,
            r#"{"experimental":{"clash_api":{"external_controller":"[::1]:9999","secret":"  "}}}"#,
            r#"{"experimental":{"v2ray_api":{"listen":"0.0.0.0:9999"}}}"#,
            r#"{"inbounds":[{"type":"tun"}]}"#,
            r#"{"inbounds":[{"type":"http","listen":"::1","listen_port":8080,"set_system_proxy":true}]}"#,
            r#"{"inbounds":[{"type":"mixed","listen":"0.0.0.0","listen_port":1080}]}"#,
            r#"{"outbounds":[{"tls":{"key_path":"../key.pem"}}]}"#,
            r#"{"log":{"output":"/home/log.txt"}}"#,
            r#"{"route":{"rule_set":[{"type":"local","path":"../secret.srs"}]}}"#,
            r#"{"route":{"rule_set":[{"type":"local","path":"con.json"}]}}"#,
            r#"{"route":{"rule_set":[{"type":"remote","url":"https://example.invalid"}]}}"#,
        ] {
            assert!(NativeConfig::inspect(doc.as_bytes()).is_err());
        }
    }
}
