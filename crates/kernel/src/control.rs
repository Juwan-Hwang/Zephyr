//! The Clash REST API, sans-IO.
//!
//! Requests are described here as plain data ([`ClashRequest`]) and answers
//! are read here from parsed JSON; the desktop crate sends them with whichever
//! HTTP client and timeouts each call site needs. Keeping construction and
//! reading in one place is what lets a second dialect (sing-box's
//! Clash-compatible API) be added without touching the call sites.

mod facts;
mod global;
pub use facts::{Fact, Mode, ProxyEndpoint, ProxyScheme, RuntimeFacts};
pub use global::GlobalRoute;

use serde_json::Value;

use crate::reload::ReloadSource;

/// A repeated or empty entry cannot identify one controller object. Reject
/// it during deserialization, before a map can overwrite the earlier value.
pub(crate) fn unique<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(
    d: D,
) -> Result<std::collections::BTreeMap<String, T>, D::Error> {
    use serde::de::{self, MapAccess, Visitor};
    use std::{collections::BTreeMap, fmt};
    struct Entries<T>(std::marker::PhantomData<T>);
    impl<'de, T: serde::Deserialize<'de>> Visitor<'de> for Entries<T> {
        type Value = BTreeMap<String, T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("unique proxy entries")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut items = BTreeMap::new();
            while let Some((name, entry)) = map.next_entry::<String, T>()? {
                if name.is_empty() || items.insert(name, entry).is_some() {
                    return Err(de::Error::custom("ambiguous proxy entry"));
                }
            }
            Ok(items)
        }
    }
    d.deserialize_map(Entries(std::marker::PhantomData))
}

/// The HTTP methods the Clash API uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Put,
    Patch,
    Delete,
}

impl HttpMethod {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// One request to a kernel's Clash API, relative to its controller address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClashRequest {
    pub method: HttpMethod,
    /// The percent-encoded path, starting with `/`.
    pub path: String,
    /// Query pairs, not yet encoded.
    pub query: Vec<(String, String)>,
    /// A JSON body, sent with `Content-Type: application/json`.
    pub body: Option<Value>,
}

/// Percent-encode `segments` as URL path segments: each one is a single
/// segment, so a `/`, `?`, `#` or `%` inside a group name stays part of it.
fn encode_path(segments: &[&str]) -> String {
    let Ok(mut url) = url::Url::parse("http://127.0.0.1/") else {
        return String::from("/");
    };
    if let Ok(mut path) = url.path_segments_mut() {
        path.pop_if_empty().extend(segments);
    }
    url.path().to_owned()
}

impl ClashRequest {
    fn new(method: HttpMethod, segments: &[&str]) -> Self {
        Self {
            method,
            path: encode_path(segments),
            query: Vec::new(),
            body: None,
        }
    }

    #[must_use]
    fn with_query(mut self, key: &str, value: &str) -> Self {
        self.query.push((key.to_owned(), value.to_owned()));
        self
    }

    #[must_use]
    fn with_body(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    /// The path with its form-encoded query, as sent on the request line.
    #[must_use]
    pub fn path_and_query(&self) -> String {
        if self.query.is_empty() {
            return self.path.clone();
        }
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&self.query)
            .finish();
        format!("{}?{query}", self.path)
    }

    /// `GET /version`: the kernel's version; also the authenticated liveness probe.
    #[must_use]
    pub fn version() -> Self {
        Self::new(HttpMethod::Get, &["version"])
    }

    /// `GET /configs`: the running general settings (mode, listeners, TUN).
    #[must_use]
    pub fn get_configs() -> Self {
        Self::new(HttpMethod::Get, &["configs"])
    }

    /// `PATCH /configs {"mode": ...}`: switch the proxy mode at run time.
    #[must_use]
    pub fn patch_mode(mode: &str) -> Self {
        Self::new(HttpMethod::Patch, &["configs"]).with_body(serde_json::json!({ "mode": mode }))
    }

    /// `GET /proxies`: every proxy and group with its state.
    #[must_use]
    pub fn proxies() -> Self {
        Self::new(HttpMethod::Get, &["proxies"])
    }

    /// `GET /proxies/{name}`: one proxy or group.
    #[must_use]
    pub fn proxy(name: &str) -> Self {
        Self::new(HttpMethod::Get, &["proxies", name])
    }

    pub(crate) fn probe_delay(target: &url::Url, timeout_ms: u32) -> Self {
        Self::new(
            HttpMethod::Get,
            &["proxies", crate::comparison::PROBE_TAG, "delay"],
        )
        .with_query("url", target.as_str())
        .with_query("timeout", &timeout_ms.to_string())
    }

    /// `PUT /proxies/{group} {"name": member}`: select a member of a group.
    /// Use [`Self::try_select`] for names originating in configuration or UI.
    #[must_use]
    pub fn select(group: &str, member: &str) -> Self {
        Self::new(HttpMethod::Put, &["proxies", group])
            .with_body(serde_json::json!({ "name": member }))
    }

    /// Reject group names containing a percent-escape sequence before they
    /// reach controllers that may decode a path more than once.
    #[must_use]
    pub fn try_select(group: &str, member: &str) -> Option<Self> {
        let ambiguous = group.as_bytes().windows(3).any(|part| {
            matches!(part, [b'%', first, second] if first.is_ascii_hexdigit() && second.is_ascii_hexdigit())
        });
        (!ambiguous).then(|| Self::select(group, member))
    }

    /// Release a manual pin on an automatic group. Plain selectors do not
    /// support this operation.
    #[must_use]
    pub fn release_pin(group: &str) -> Self {
        Self::new(HttpMethod::Delete, &["proxies", group])
    }

    /// `GET /providers/proxies`: proxy providers and their members.
    #[must_use]
    pub fn proxy_providers() -> Self {
        Self::new(HttpMethod::Get, &["providers", "proxies"])
    }

    /// `GET /rules`: the rules the kernel runs, in order.
    #[must_use]
    pub fn rules() -> Self {
        Self::new(HttpMethod::Get, &["rules"])
    }

    /// `GET /connections`: open connections.
    #[must_use]
    pub fn connections() -> Self {
        Self::new(HttpMethod::Get, &["connections"])
    }

    /// `DELETE /connections`: close every open connection.
    #[must_use]
    pub fn close_all_connections() -> Self {
        Self::new(HttpMethod::Delete, &["connections"])
    }

    /// `GET /dns/query?name=..&type=..`: resolve through the kernel's DNS.
    #[must_use]
    pub fn dns_query(name: &str, qtype: &str) -> Self {
        Self::new(HttpMethod::Get, &["dns", "query"])
            .with_query("name", name)
            .with_query("type", qtype)
    }
}

/// A Clash API dialect: the requests that differ between kernels, and how
/// answers are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClashDialect {
    /// mihomo's Clash API.
    Mihomo,
    /// The authenticated Clash API on managed sing-box builds.
    SingBox,
}

impl ClashDialect {
    /// `PUT /configs?force=true`: replace the running config, from a file
    /// (`{"path": ...}`) or inline (`{"payload": ...}`). `None` for a kernel
    /// that cannot reload in process.
    #[must_use]
    pub fn put_configs(self, source: ReloadSource<'_>) -> Option<ClashRequest> {
        if self == Self::SingBox {
            return None;
        }
        let body = match source {
            ReloadSource::File(path) => serde_json::json!({ "path": path.to_string_lossy() }),
            ReloadSource::Inline(payload) => serde_json::json!({ "payload": payload }),
        };
        Some(
            ClashRequest::new(HttpMethod::Put, &["configs"])
                .with_query("force", "true")
                .with_body(body),
        )
    }

    /// `PATCH /configs {"tun": {"enable": ..}}`: switch TUN at run time.
    /// `None` for a kernel that needs a reload instead.
    #[must_use]
    pub fn patch_tun(self, enable: bool) -> Option<ClashRequest> {
        match self {
            Self::SingBox => None,
            Self::Mihomo => Some(
                ClashRequest::new(HttpMethod::Patch, &["configs"])
                    .with_body(serde_json::json!({ "tun": { "enable": enable } })),
            ),
        }
    }

    /// The mode in a `GET /configs` answer, normalized for managed sing-box.
    #[must_use]
    pub fn config_mode(self, configs: &Value) -> Option<&str> {
        match self {
            Self::Mihomo => configs.get("mode")?.as_str(),
            Self::SingBox => Mode::parse(configs.get("mode")?.as_str()?).map(Mode::as_str),
        }
    }

    /// `tun.enable` in a `GET /configs` answer.
    #[must_use]
    pub fn config_tun_enabled(self, configs: &Value) -> Option<bool> {
        match self {
            Self::SingBox => None,
            Self::Mihomo => configs.get("tun")?.get("enable")?.as_bool(),
        }
    }

    /// The member a group has selected (`now`) in a `GET /proxies/{name}` answer.
    #[must_use]
    pub fn proxy_now(self, proxy: &Value) -> Option<&str> {
        match self {
            Self::Mihomo => proxy.get("now")?.as_str(),
            // The synthetic GLOBAL fallback has no per-group API and cannot
            // be selected. Only a real selector can prove a writable choice.
            Self::SingBox => {
                if proxy.get("type")?.as_str()? != "Selector" {
                    return None;
                }
                let now = proxy.get("now")?.as_str().filter(|name| !name.is_empty())?;
                proxy
                    .get("all")?
                    .as_array()?
                    .iter()
                    .any(|name| name.as_str() == Some(now))
                    .then_some(now)
            }
        }
    }

    /// An unreadable sample is never evidence of an idle kernel. Only
    /// mihomo uses an explicit null for its empty connection list.
    #[must_use]
    pub fn connection_count(self, connections: &Value) -> Option<usize> {
        let open = connections.get("connections")?;
        if open.is_null() && self == Self::Mihomo {
            return Some(0);
        }
        open.as_array().map(Vec::len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_escaped_group_selection_is_rejected() {
        assert!(ClashRequest::try_select("group%2Fname", "node").is_none());
        assert!(ClashRequest::try_select("group%ZZ", "node").is_some());
        assert!(ClashRequest::try_select("group", "node%2Fname").is_some());
    }

    #[test]
    fn paths_are_encoded_one_segment_per_name() {
        assert_eq!(ClashRequest::proxies().path_and_query(), "/proxies");
        assert_eq!(
            ClashRequest::proxy("GLOBAL").path_and_query(),
            "/proxies/GLOBAL"
        );
        // The rule runtime_dns.rs has always used for group URLs.
        assert_eq!(
            ClashRequest::proxy("group/with ?#雪").path_and_query(),
            "/proxies/group%2Fwith%20%3F%23%E9%9B%AA"
        );
        assert_eq!(
            ClashRequest::proxy("🇭🇰 Hong Kong").path_and_query(),
            "/proxies/%F0%9F%87%AD%F0%9F%87%B0%20Hong%20Kong"
        );
    }

    #[test]
    fn dns_query_is_form_encoded() {
        let req = ClashRequest::dns_query("example.com", "AAAA");
        assert_eq!(req.method, HttpMethod::Get);
        assert_eq!(
            req.path_and_query(),
            "/dns/query?name=example.com&type=AAAA"
        );
        assert_eq!(
            ClashRequest::dns_query("a b&c", "A").path_and_query(),
            "/dns/query?name=a+b%26c&type=A"
        );
    }

    #[test]
    fn mihomo_reload_and_tun_requests() {
        let put = ClashDialect::Mihomo.put_configs(ReloadSource::File(std::path::Path::new(
            "/tmp/run_config.yaml",
        )));
        assert_eq!(
            put.as_ref().map(ClashRequest::path_and_query).as_deref(),
            Some("/configs?force=true")
        );
        assert_eq!(
            put.and_then(|r| r.body),
            Some(serde_json::json!({ "path": "/tmp/run_config.yaml" }))
        );
        assert_eq!(
            ClashDialect::Mihomo
                .put_configs(ReloadSource::Inline("mode: rule\n"))
                .and_then(|r| r.body),
            Some(serde_json::json!({ "payload": "mode: rule\n" }))
        );
        let tun = ClashDialect::Mihomo.patch_tun(true);
        assert_eq!(tun.as_ref().map(|r| r.method), Some(HttpMethod::Patch));
        assert_eq!(
            tun.and_then(|r| r.body),
            Some(serde_json::json!({ "tun": { "enable": true } }))
        );
        assert_eq!(
            ClashRequest::patch_mode("global").body,
            Some(serde_json::json!({ "mode": "global" }))
        );
        assert_eq!(
            ClashRequest::select("GLOBAL", "HK 01").body,
            Some(serde_json::json!({ "name": "HK 01" }))
        );
        assert_eq!(
            ClashRequest::close_all_connections().method.as_str(),
            "DELETE"
        );
    }
}
