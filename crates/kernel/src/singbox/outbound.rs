//! Preserve one explicitly trusted native outbound across managed translation.
//! Never accept a complete native document through this route.
use super::native::{inspect_resources, Section};
use crate::KernelKind;
use serde_json::Value as Json;
use serde_yaml::Value as Yaml;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeTrust {
    Unconfirmed,
    ApprovedSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundIssue {
    NeedsApproval,
    WrongKernel,
    InvalidShape,
    Resource,
    Reference,
    Selector(usize),
}

/// This body may contain credentials. Keep it out of diagnostics and IPC.
pub struct NativeOutbound {
    body: Json,
}

impl NativeOutbound {
    /// The caller resolves YAML merges on the working copy first. Trust must
    /// come from the host for this revision, never from a field in the YAML.
    pub fn preserve(node: &Yaml, trust: NativeTrust) -> Result<Self, OutboundIssue> {
        let fields = node.as_mapping().ok_or(OutboundIssue::InvalidShape)?;
        if node.get("kernel").and_then(Yaml::as_str) != Some(KernelKind::SingBox.id()) {
            return Err(OutboundIssue::WrongKernel);
        }
        if trust != NativeTrust::ApprovedSnapshot {
            return Err(OutboundIssue::NeedsApproval);
        }
        if node.get("type").and_then(Yaml::as_str) != Some(crate::canonical::NATIVE_TYPE)
            || fields.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    Some("name" | "type" | "kernel" | "outbound" | "x-origin")
                )
            })
        {
            return Err(OutboundIssue::InvalidShape);
        }
        let name = node
            .get("name")
            .and_then(Yaml::as_str)
            .filter(|name| !name.trim().is_empty())
            .ok_or(OutboundIssue::InvalidShape)?;
        let value = node
            .get("outbound")
            .filter(|body| json_compatible(body, 0))
            .ok_or(OutboundIssue::InvalidShape)?;
        let mut body = serde_json::to_value(value).map_err(|_error| OutboundIssue::InvalidShape)?;
        inspect_resources(&body, Section::Outbound).map_err(|_issue| OutboundIssue::Resource)?;
        if forbidden(&body) {
            return Err(OutboundIssue::Resource);
        }
        let outbound = body.as_object_mut().ok_or(OutboundIssue::InvalidShape)?;
        if !matches!(
            outbound.get("type").and_then(Json::as_str),
            Some(
                "ssh"
                    | "socks"
                    | "http"
                    | "shadowsocks"
                    | "tor"
                    | "naive"
                    | "trojan"
                    | "vmess"
                    | "vless"
                    | "hysteria"
                    | "hysteria2"
                    | "tuic"
                    | "anytls"
                    | "shadowtls"
            )
        ) || outbound.get("tag").is_some_and(|tag| !tag.is_string())
        {
            return Err(OutboundIssue::InvalidShape);
        }
        if let Some(detour) = outbound.get("detour") {
            if detour
                .as_str()
                .is_none_or(|target| target.trim().is_empty() || target == name)
            {
                return Err(OutboundIssue::Reference);
            }
        }
        outbound.insert("tag".to_owned(), Json::String(name.to_owned()));
        Ok(Self { body })
    }

    #[must_use]
    pub fn detour(&self) -> Option<&str> {
        self.body.get("detour").and_then(Json::as_str)
    }

    #[must_use]
    pub fn into_body(self) -> Json {
        self.body
    }
}

// Reject YAML-only forms that JSON serialization would coerce or discard.
fn json_compatible(value: &Yaml, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    match value {
        Yaml::Mapping(map) => map
            .iter()
            .all(|(key, item)| key.is_string() && json_compatible(item, depth + 1)),
        Yaml::Sequence(values) => values.iter().all(|item| json_compatible(item, depth + 1)),
        Yaml::Number(number) => number.as_f64().is_some_and(f64::is_finite),
        Yaml::Tagged(_) => false,
        Yaml::String(_) | Yaml::Bool(_) | Yaml::Null => true,
    }
}

fn forbidden(value: &Json) -> bool {
    match value {
        Json::Object(fields) => fields.iter().any(|(key, child)| {
            matches!(
                key.as_str(),
                "inbounds"
                    | "outbounds"
                    | "listen"
                    | "listen_port"
                    | "external_controller"
                    | "clash_api"
                    | "experimental"
                    | "route"
                    | "dns"
                    | "extra_args"
                    | "torrc"
                    | "bind_interface"
                    | "routing_mark"
                    | "netns"
                    | "set_system_proxy"
                    | "protect_path"
                    | "network_strategy"
            ) || (key != "headers" && forbidden(child))
        }),
        Json::Array(values) => values.iter().any(forbidden),
        Json::String(_) | Json::Bool(_) | Json::Number(_) | Json::Null => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(body: Json) -> Yaml {
        serde_yaml::to_value(
            json!({"name":"A", "type":"x-native", "kernel":"sing-box", "outbound":body}),
        )
        .unwrap_or_default()
    }

    #[test]
    fn preserves_nested_fields_and_overrides_only_the_tag() -> Result<(), OutboundIssue> {
        let mut body = json!({"tag":"original", "type":"ssh", "user":"alice", "detour":"B", "host_key":["a","b"], "server_port":22});
        let input = node(body.clone());
        let saved = input.clone();
        assert_eq!(
            NativeOutbound::preserve(&input, NativeTrust::Unconfirmed).err(),
            Some(OutboundIssue::NeedsApproval)
        );
        let outbound = NativeOutbound::preserve(&input, NativeTrust::ApprovedSnapshot)?;
        assert_eq!(outbound.detour(), Some("B"));
        body.as_object_mut()
            .ok_or(OutboundIssue::InvalidShape)?
            .insert("tag".to_owned(), json!("A"));
        assert_eq!(outbound.into_body(), body);
        assert_eq!(saved, input);
        Ok(())
    }

    #[test]
    fn http_request_fields_round_trip_without_treating_headers_as_policy(
    ) -> Result<(), OutboundIssue> {
        let body = json!({"type":"http", "tag":"A", "server":"127.0.0.1", "server_port":8080, "path":"/x", "headers":{"User-Agent":"sample", "route":["private"]}});
        let output = NativeOutbound::preserve(&node(body.clone()), NativeTrust::ApprovedSnapshot)?;
        assert_eq!(output.into_body(), body);
        Ok(())
    }

    #[test]
    fn rejects_local_resources_policy_and_malformed_dependencies() {
        for body in [
            json!({"type":"direct"}),
            json!({"type":"selector", "outbounds":["A"]}),
            json!({"type":"ssh", "private_key_path":"key.pem"}),
            json!({"type":"tor", "extra_args":["--DataDirectory", "local"]}),
            json!({"type":"ssh", "listen":"127.0.0.1"}),
            json!({"type":"ssh", "experimental":{"clash_api":{}}}),
            json!({"type":"ssh", "detour":"A"}),
            json!({"type":"ssh", "detour":false}),
        ] {
            assert!(NativeOutbound::preserve(&node(body), NativeTrust::ApprovedSnapshot).is_err());
        }
    }
}
