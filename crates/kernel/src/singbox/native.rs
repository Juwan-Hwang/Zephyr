//! Local-only sing-box attachments. Inspect an independent view and retain
//! the exact input, including comments, line endings and key order.
use super::document;
use crate::control::ProxyEndpoint;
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
    Selector(usize),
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
    probes: Vec<ProxyEndpoint>,
    bindings: BTreeSet<(SocketAddr, NativeTransport)>,
}

impl<'a> NativeConfig<'a> {
    #[must_use]
    pub const fn kind(&self) -> crate::KernelKind {
        crate::KernelKind::SingBox
    }

    /// This operation does not open a file, contact a host or spawn a process.
    pub fn inspect(bytes: &'a [u8]) -> Result<Self, NativeIssue> {
        let mut view = document::parse(bytes).ok_or(NativeIssue::InvalidDocument)?;
        super::slots::validate_selectors(&view).map_err(NativeIssue::Selector)?;
        let mut effects = NativeEffects {
            network_access: true,
            ..NativeEffects::default()
        };
        let mut bindings = BTreeSet::new();
        let mut probes = Vec::new();
        if let Some(controller) = inspect_controller(&view)? {
            effects.private_controller = true;
            bindings.insert((controller, NativeTransport::Tcp));
        }
        if let Some(inbounds) = view.get("inbounds") {
            for (index, inbound) in inbounds
                .as_array()
                .ok_or(NativeIssue::InvalidDocument)?
                .iter()
                .enumerate()
            {
                let address = listener(inbound).ok_or(NativeIssue::Listener(index))?;
                let networks = transports(inbound).ok_or(NativeIssue::Listener(index))?;
                for network in networks {
                    if !bindings.insert((address, *network)) {
                        return Err(NativeIssue::Listener(index));
                    }
                }
                if let Some(probe) = local_probe(inbound, address) {
                    probes.push(probe);
                }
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
                } else if !is_inline(rule) {
                    return Err(NativeIssue::Dependency(index));
                }
            }
        }
        effects.local_rule_sets = dependencies.len();
        remove_inert_options(&mut view);
        inspect_resources(&view, Section::Root)?;
        Ok(Self {
            bytes,
            effects,
            dependencies,
            probes,
            bindings,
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

    /// All startup binds, including the private controller. Admission only:
    /// never expose this set via IPC or use it to send traffic or credentials.
    #[must_use]
    pub const fn bindings(&self) -> &BTreeSet<(SocketAddr, NativeTransport)> {
        &self.bindings
    }

    /// Only for process-bound, destination-free handshakes. These endpoints
    /// confer no authority to change system proxy settings or use a controller.
    #[must_use]
    pub fn local_probes(&self) -> &[ProxyEndpoint] {
        &self.probes
    }

    /// Separate the public preview from private resource names without
    /// retaining the inspection copy or re-reading the selected document.
    #[must_use]
    pub fn into_selection(self) -> (NativeEffects, BTreeSet<String>) {
        (self.effects, self.dependencies)
    }
}

fn inspect_controller(view: &Value) -> Result<Option<SocketAddr>, NativeIssue> {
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
        return Ok(controller);
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NativeTransport {
    Tcp,
    Udp,
}

fn transports(value: &Value) -> Option<&'static [NativeTransport]> {
    // SOCKS UDP associations allocate a separate socket on demand. Only
    // direct binds a UDP socket at the configured port on startup.
    if value.get("type")?.as_str()? != "direct" {
        return Some(&[NativeTransport::Tcp]);
    }
    let Some(network) = value.get("network") else {
        return Some(&[NativeTransport::Tcp, NativeTransport::Udp]);
    };
    let items = network
        .as_array()
        .map_or_else(|| std::slice::from_ref(network), Vec::as_slice);
    let mut tcp = false;
    let mut udp = false;
    for item in items {
        match item.as_str()? {
            "tcp" => tcp = true,
            "udp" => udp = true,
            _ => return None,
        }
    }
    match (tcp, udp) {
        (true, false) => Some(&[NativeTransport::Tcp]),
        (false, true) => Some(&[NativeTransport::Udp]),
        _ => Some(&[NativeTransport::Tcp, NativeTransport::Udp]),
    }
}

fn remove_inert_options(view: &mut Value) {
    if let Some(root) = view.as_object_mut() {
        for key in ["services", "endpoints"] {
            if root
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
            {
                root.remove(key);
            }
        }
    }
    if let Some(experimental) = view.get_mut("experimental").and_then(Value::as_object_mut) {
        if experimental
            .get("cache_file")
            .and_then(Value::as_object)
            .is_some_and(|cache| {
                cache.len() == 1 && cache.get("enabled").and_then(Value::as_bool) == Some(false)
            })
        {
            experimental.remove("cache_file");
        }
    }
}

fn local_probe(inbound: &Value, address: SocketAddr) -> Option<ProxyEndpoint> {
    // The current peer ownership check covers precisely 127.0.0.1. Do not
    // connect to a direct inbound: accepting a socket can dial its target.
    if address.ip() != std::net::Ipv4Addr::LOCALHOST
        || inbound.get("tls").is_some()
        || inbound
            .get("users")
            .is_some_and(|users| !users.as_array().is_some_and(Vec::is_empty))
    {
        return None;
    }
    match inbound.get("type")?.as_str()? {
        "mixed" | "socks" => Some(ProxyEndpoint::socks5h(address.port())),
        "http" => Some(ProxyEndpoint::http(address.port())),
        _ => None,
    }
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

fn is_inline(rule: &Value) -> bool {
    rule.as_object().is_some_and(|fields| {
        fields
            .keys()
            .all(|key| matches!(key.as_str(), "type" | "tag" | "rules"))
            && fields
                .get("type")
                .is_none_or(|kind| kind.as_str() == Some("inline"))
            && fields
                .get("tag")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            && fields
                .get("rules")
                .and_then(Value::as_array)
                .is_some_and(|rules| rules.iter().all(Value::is_object))
    })
}

#[derive(Clone, Copy)]
pub(super) enum Section {
    Root,
    Dns,
    Resolver,
    Inbound,
    Outbound,
    Transport,
    Other,
}

impl Section {
    fn request(self, value: &Value) -> bool {
        let kind = value.get("type").and_then(Value::as_str);
        matches!(
            (self, kind),
            (Self::Outbound, Some("http"))
                | (Self::Resolver, Some("https" | "h3"))
                | (Self::Transport, Some("ws" | "http" | "httpupgrade"))
        )
    }
}

// Keep the original spelling of HTTP header names. Only scalar strings and lists
// of strings are data here, never nested configuration objects.
fn headers(value: &Value) -> bool {
    value.as_object().is_some_and(|map| {
        map.iter().all(|(name, values)| {
            !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_graphic() && b != b':')
                && values
                    .as_array()
                    .map_or_else(|| std::slice::from_ref(values), Vec::as_slice)
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| !s.contains(['\r', '\n'])))
        })
    })
}

pub(super) fn inspect_resources(value: &Value, section: Section) -> Result<(), NativeIssue> {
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
                    "path" if section.request(value) && item.is_string() => {}
                    "headers" if section.request(value) && headers(item) => {}
                    "headers" => return Err(NativeIssue::InvalidDocument),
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
                    _ => match (section, key.as_str()) {
                        (Section::Root, "dns") => inspect_resources(item, Section::Dns)?,
                        (Section::Root, "inbounds") => inspect_list(item, Section::Inbound)?,
                        (Section::Root, "outbounds") => inspect_list(item, Section::Outbound)?,
                        (Section::Dns, "servers") => inspect_list(item, Section::Resolver)?,
                        (Section::Outbound | Section::Inbound, "transport") => {
                            inspect_resources(item, Section::Transport)?;
                        }
                        _ => inspect_resources(item, Section::Other)?,
                    },
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                inspect_resources(item, Section::Other)?;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
    Ok(())
}

fn inspect_list(items: &Value, section: Section) -> Result<(), NativeIssue> {
    for item in items.as_array().ok_or(NativeIssue::InvalidDocument)? {
        inspect_resources(item, section)?;
    }
    Ok(())
}

/// Reuse the resource audit for a host-created managed TUN with no external
/// files. Only the TUN inbound may ask for automatic route creation.
pub(super) fn private_tun(bytes: &[u8]) -> Option<()> {
    let mut view = document::parse(bytes)?;
    let controller = view.pointer("/experimental/clash_api")?;
    if !crate::launch_policy::controller(
        controller.get("external_controller")?.as_str()?,
        controller.get("secret")?.as_str()?,
    ) {
        return None;
    }
    let mut tun = false;
    for inbound in view.get_mut("inbounds")?.as_array_mut()? {
        if inbound.get("type")?.as_str()? == "tun" {
            if tun {
                return None;
            }
            tun = true;
            let map = inbound.as_object_mut()?;
            if map.remove("auto_route").is_some_and(|v| !v.is_boolean()) {
                return None;
            }
        } else {
            listener(inbound)?;
        }
    }
    if !tun {
        return None;
    }
    if let Some(sets) = view.pointer("/route/rule_set") {
        if !sets.as_array()?.iter().all(is_inline) {
            return None;
        }
    }
    remove_inert_options(&mut view);
    inspect_resources(&view, Section::Root).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proves_only_plain_local_proxy_listeners_without_secrets() -> Result<(), NativeIssue> {
        let bytes = br#"{"inbounds":[
            {"type":"mixed","listen":"127.0.0.1","listen_port":1001},
            {"type":"socks","users":[],"listen":"127.0.0.1","listen_port":1002},
            {"type":"http","listen":"127.0.0.1","listen_port":1003},
            {"type":"direct","listen":"127.0.0.1","listen_port":1004},
            {"type":"socks","users":[{"username":"a"}],"listen":"127.0.0.1","listen_port":1005},
            {"type":"http","tls":{"enabled":true},"listen":"127.0.0.1","listen_port":1006},
            {"type":"mixed","listen":"::1","listen_port":1007},
            {"type":"mixed","listen":"127.0.0.2","listen_port":1008}
        ]}"#;
        let view = NativeConfig::inspect(bytes)?;
        assert_eq!(view.effects().listeners.len(), 8);
        assert_eq!(
            view.local_probes(),
            &[
                ProxyEndpoint::socks5h(1001),
                ProxyEndpoint::socks5h(1002),
                ProxyEndpoint::http(1003)
            ]
        );
        Ok(())
    }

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
    fn conflicting_inbound_index_is_reported_without_exposing_controller() -> Result<(), NativeIssue>
    {
        let http = r#"{"type":"http","listen":"127.0.0.1","listen_port":8080}"#;
        let socks = r#"{"type":"socks","listen":"127.0.0.1","listen_port":8080}"#;
        let udp = r#"{"type":"direct","listen":"127.0.0.1","listen_port":8080,"network":"udp"}"#;
        let both = r#"{"type":"direct","listen":"127.0.0.1","listen_port":8080}"#;
        for (left, right) in [(http, socks), (udp, udp), (udp, both), (both, http)] {
            let doc = format!(r#"{{"inbounds":[{left},{right}]}}"#);
            assert_eq!(
                NativeConfig::inspect(doc.as_bytes()).err(),
                Some(NativeIssue::Listener(1))
            );
        }
        let controller =
            r#""experimental":{"clash_api":{"external_controller":"127.0.0.1:8080","secret":"x"}}"#;
        let conflict = format!(r#"{{{controller},"inbounds":[{http}]}}"#);
        assert_eq!(
            NativeConfig::inspect(conflict.as_bytes()).err(),
            Some(NativeIssue::Listener(0))
        );
        for doc in [
            format!(r#"{{{controller},"inbounds":[{udp}]}}"#),
            format!(r#"{{"inbounds":[{http},{udp}]}}"#),
        ] {
            let inspected = NativeConfig::inspect(doc.as_bytes())?;
            let address = SocketAddr::from(([127, 0, 0, 1], 8080));
            assert_eq!(
                inspected.bindings(),
                &BTreeSet::from([
                    (address, NativeTransport::Tcp),
                    (address, NativeTransport::Udp)
                ])
            );
        }
        Ok(())
    }

    #[test]
    fn only_exact_inert_options_are_allowed_and_original_bytes_stay_intact(
    ) -> Result<(), NativeIssue> {
        for doc in [
            r#"{"services": []}"#,
            r#"{"endpoints": []}"#,
            r#"{"experimental":{"cache_file":{"enabled":false}}}"#,
        ] {
            assert_eq!(
                NativeConfig::inspect(doc.as_bytes())?.bytes(),
                doc.as_bytes()
            );
        }
        for doc in [
            r#"{"services": {}}"#,
            r#"{"services": [{}]}"#,
            r#"{"endpoints":[{}]}"#,
            r#"{"outbounds":[{"services":[]}]}"#,
            r#"{"cache_file":{"enabled":false}}"#,
            r#"{"experimental":{"cache_file":{"enabled":true}}}"#,
            r#"{"experimental":{"cache_file":{"enabled":false,"path":"other"}}}"#,
            r#"{"experimental":{"cache_file":{"enabled":"false"}}}"#,
        ] {
            assert!(NativeConfig::inspect(doc.as_bytes()).is_err());
        }
        Ok(())
    }

    #[test]
    fn http_fields_are_data_only_at_their_declared_location() -> Result<(), NativeIssue> {
        for doc in [
            r#"{"outbounds":[{"type":"http","server":"127.0.0.1","server_port":8080,"path":"/x"}]}"#,
            r#"{"outbounds":[{"type":"http","server":"127.0.0.1","server_port":8080,"headers":{"User-Agent":"sample"}}]}"#,
            r#"{"dns":{"servers":[{"type":"https","server":"127.0.0.1","path":"/dns-query"}]}}"#,
            r#"{"dns":{"servers":[{"type":"https","server":"127.0.0.1","headers":{"User-Agent":["sample"]}}]}}"#,
        ] {
            assert_eq!(
                NativeConfig::inspect(doc.as_bytes())?.bytes(),
                doc.as_bytes()
            );
        }
        for doc in [
            r#"{"log":{"type":"http","path":"/x"}}"#,
            r#"{"dns":{"servers":[{"type":"udp","path":"/x"}]}}"#,
            r#"{"outbounds":[{"type":"http","Path":"/x"}]}"#,
            r#"{"outbounds":[{"type":"http","tls":{"certificate_path":"x"}}]}"#,
            r#"{"outbounds":[{"type":"http","path":1}]}"#,
            r#"{"outbounds":[{"type":"http","headers":{"User-Agent":{"file":"x"}}}]}"#,
            r#"{"route":{"transport":{"type":"ws","path":"/x"}}}"#,
            r#"{"dns":{"servers":[{"type":"https","headers":{"X-Test":[true]}}]}}"#,
        ] {
            assert!(NativeConfig::inspect(doc.as_bytes()).is_err());
        }
        Ok(())
    }

    #[test]
    fn inline_sets_need_no_files_even_without_explicit_type() -> Result<(), NativeIssue> {
        for kind in ["", r#""type":"inline","#] {
            let doc = format!(
                r#"{{"route":{{"rule_set":[{{{kind}"tag":"local","rules":[{{"domain":"example.invalid"}}]}}]}}}}"#
            );
            let checked = NativeConfig::inspect(doc.as_bytes())?;
            assert_eq!(checked.bytes(), doc.as_bytes());
            assert!(checked.dependencies().is_empty());
            for extra in [
                r#""path":"x""#,
                r#""url":"https://example.invalid""#,
                r#""download_detour":"proxy""#,
            ] {
                let bad = doc.replace("\"tag\"", &format!("{extra},\"tag\""));
                assert_eq!(
                    NativeConfig::inspect(bad.as_bytes()).err(),
                    Some(NativeIssue::Dependency(0))
                );
            }
        }
        for rule in [
            r#"{"tag":"x"}"#,
            r#"{"tag":"x","rules":false}"#,
            r#"{"tag":"x","type":null,"rules":[]}"#,
        ] {
            let doc = format!(r#"{{"route":{{"rule_set":[{rule}]}}}}"#);
            assert_eq!(
                NativeConfig::inspect(doc.as_bytes()).err(),
                Some(NativeIssue::Dependency(0))
            );
        }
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
