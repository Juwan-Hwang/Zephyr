//! Sending Clash API requests built by `zephyr_kernel::ClashRequest`.
//!
//! Call sites keep their own clients (timeouts, connect timeouts and the
//! mandatory `no_proxy()` differ between them); this module only turns a
//! request description into a request on that client, so every controller
//! URL and body in the app is built in one place.

mod global;
pub(crate) use global::{ModeRoute, RuleCarry};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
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

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) use ready::DispatchError;
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DispatchError {
    Unsent,
    Unconfirmed,
}

/// Borrow the lifecycle authorization for the entire interactive operation.
/// No caller receives the credential or a builder that can outlive it.
pub(crate) struct Writer<'a> {
    api: ClashApi<'a>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    peer: &'a crate::kernel::supervisor::PrimaryPeer,
    current: &'a (dyn Fn() -> bool + Sync),
}

impl<'a> Writer<'a> {
    pub(crate) const fn new(
        api: ClashApi<'a>,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        peer: &'a crate::kernel::supervisor::PrimaryPeer,
        current: &'a (dyn Fn() -> bool + Sync),
    ) -> Self {
        Self {
            api,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            peer,
            current,
        }
    }

    pub(crate) fn current(&self) -> bool {
        (self.current)()
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn send(
        &self,
        request: &ClashRequest,
        timeout: std::time::Duration,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), DispatchError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let (status, body) = tokio::runtime::Handle::current().block_on(ready::interactive(
            self.peer,
            self.api.port,
            self.api.secret,
            request,
            16 * 1024 * 1024,
            deadline,
            self.current,
        ))?;
        Ok((status, body.to_vec()))
    }

    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    pub(crate) fn send(
        &self,
        request: &ClashRequest,
        timeout: std::time::Duration,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), DispatchError> {
        use std::io::Read as _;
        const LIMIT: u64 = 16 * 1024 * 1024;
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|_error| DispatchError::Unsent)?;
        let request = self.api.request_blocking(&client, request);
        if !self.current() {
            return Err(DispatchError::Unsent);
        }
        let response = request.send().map_err(|error| {
            if error.is_connect() || error.is_builder() {
                DispatchError::Unsent
            } else {
                DispatchError::Unconfirmed
            }
        })?;
        let status = response.status();
        let mut body = Vec::new();
        response
            .take(LIMIT + 1)
            .read_to_end(&mut body)
            .map_err(|_error| DispatchError::Unconfirmed)?;
        if body.len() > 16 * 1024 * 1024 || !self.current() {
            return Err(DispatchError::Unconfirmed);
        }
        Ok((status, body))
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
