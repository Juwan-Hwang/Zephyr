//! Sending Clash API requests built by `zephyr_kernel::ClashRequest`.
//!
//! Call sites keep their own clients (timeouts, connect timeouts and the
//! mandatory `no_proxy()` differ between them); this module only turns a
//! request description into a request on that client, so every controller
//! URL and body in the app is built in one place.

mod global;
pub(crate) use global::{ModeRoute, RuleCarry};
#[cfg(target_os = "linux")]
pub mod ready;

use zephyr_kernel::{ClashRequest, HttpMethod};

/// The controller of the running kernel: always loopback, with the secret
/// Zephyr generated for it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ClashApi<'a> {
    pub port: u16,
    pub secret: &'a str,
}

impl<'a> ClashApi<'a> {
    #[must_use]
    pub const fn new(port: u16, secret: &'a str) -> Self {
        Self { port, secret }
    }

    /// Raw TCP probes and reloads share the HTTP clients' authentication rule.
    pub(crate) fn authorization(self) -> String {
        if self.secret.is_empty() {
            String::new()
        } else {
            format!("Authorization: Bearer {}\r\n", self.secret)
        }
    }

    pub(crate) fn patch_tun(
        self,
        client: &reqwest::blocking::Client,
        enable: bool,
    ) -> Result<reqwest::blocking::RequestBuilder, String> {
        let request = zephyr_kernel::Kernel::default()
            .clash_dialect()
            .and_then(|dialect| dialect.patch_tun(enable))
            .ok_or("Kernel cannot toggle TUN at runtime")?;
        Ok(self.request_blocking(client, &request))
    }

    /// The absolute URL of `request` on this controller.
    #[must_use]
    pub fn url(&self, request: &ClashRequest) -> String {
        format!("http://127.0.0.1:{}{}", self.port, request.path_and_query())
    }

    /// `request` on an async client: method, URL, JSON body and, when there is
    /// a secret, the bearer token.
    pub fn request(
        &self,
        client: &reqwest::Client,
        request: &ClashRequest,
    ) -> reqwest::RequestBuilder {
        let mut builder = client.request(method(request.method), self.url(request));
        if let Some(body) = &request.body {
            builder = builder.json(body);
        }
        if !self.secret.is_empty() {
            builder = builder.bearer_auth(self.secret);
        }
        builder
    }

    /// `request` on a blocking client; see [`Self::request`].
    pub fn request_blocking(
        &self,
        client: &reqwest::blocking::Client,
        request: &ClashRequest,
    ) -> reqwest::blocking::RequestBuilder {
        let mut builder = client.request(method(request.method), self.url(request));
        if let Some(body) = &request.body {
            builder = builder.json(body);
        }
        if !self.secret.is_empty() {
            builder = builder.bearer_auth(self.secret);
        }
        builder
    }
}

const fn method(method: HttpMethod) -> reqwest::Method {
    match method {
        HttpMethod::Get => reqwest::Method::GET,
        HttpMethod::Put => reqwest::Method::PUT,
        HttpMethod::Patch => reqwest::Method::PATCH,
        HttpMethod::Delete => reqwest::Method::DELETE,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use zephyr_kernel::ClashDialect;

    #[test]
    fn urls_are_loopback_with_encoded_paths() {
        let api = ClashApi::new(9090, "s");
        assert_eq!(
            api.url(&ClashRequest::proxy("group/with ?#雪")),
            "http://127.0.0.1:9090/proxies/group%2Fwith%20%3F%23%E9%9B%AA"
        );
        assert_eq!(
            ClashDialect::Mihomo
                .put_configs(zephyr_kernel::ReloadSource::File(std::path::Path::new(
                    "/x"
                )))
                .map(|r| api.url(&r))
                .as_deref(),
            Some("http://127.0.0.1:9090/configs?force=true")
        );
    }

    #[test]
    fn requests_carry_method_body_and_bearer_only_with_a_secret() {
        let client = reqwest::Client::new();
        let built = ClashApi::new(9090, "secret")
            .request(&client, &ClashRequest::select("G", "N"))
            .build()
            .unwrap();
        assert_eq!(built.method(), reqwest::Method::PUT);
        assert_eq!(
            built
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer secret")
        );
        assert_eq!(
            built.body().and_then(reqwest::Body::as_bytes),
            Some(br#"{"name":"N"}"#.as_slice())
        );
        let anonymous = ClashApi::new(9090, "")
            .request(&client, &ClashRequest::proxies())
            .build()
            .unwrap();
        assert!(anonymous
            .headers()
            .get(reqwest::header::AUTHORIZATION)
            .is_none());
        assert!(anonymous.body().is_none());
    }
}
