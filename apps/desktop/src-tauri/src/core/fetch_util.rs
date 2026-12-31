/**
 * Unified remote fetching utilities with SSRF protection.
 *
 * This module provides a single, consistent way to perform HTTP requests
 * with proper security measures (SSRF protection, DNS pinning, redirect validation).
 *
 * Security measures aligned with subscription.rs original implementation:
 * - URL scheme validation (http/https only)
 * - Private host detection (localhost, .local, .localhost, private IPs)
 * - Private IP detection using stdlib methods (`is_private`, `is_loopback`, etc.)
 * - DNS resolution validation (public domain → private IP = SSRF block)
 * - DNS pinning for public addresses
 * - Redirect validation (blocks redirects to private hosts/IPs)
 * - Response size limiting (`MAX_RESPONSE_SIZE`)
 * - `.no_proxy()` by default to prevent system proxy leaks
 */
use std::time::Duration;

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) mod managed;
pub(super) mod verified;

use super::{ProxyEndpoint, MAX_RESPONSE_SIZE};
pub use zephyr_core::config::fetch_util::{
    check_redirect_target, LOCAL_DNS_SSRF_MARKER, SSRF_BLOCK_MARKER,
};
use zephyr_core::config::subscription::{
    is_literal_private_host, is_private_host, is_private_ip, is_single_label_host,
    PublicHostAddrError,
};

/// Error type distinguishing security policy rejections (SSRF) from transient transport failures.
#[derive(Debug)]
pub enum DownloadError {
    Ssrf(String),
    LocalDnsSsrf(String),
    /// Direct response returned a 4xx client error: a deterministic origin answer
    /// that must not be retried through the proxy.
    HttpStatus(u16, String),
    /// The decoded body exceeded its byte budget. Do not retry via another route.
    SizeLimit(usize),
    /// Other final response failures, including an excessive redirect chain.
    RouteIndependent(String),
    Transport(String),
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SizeLimit(limit) => write!(f, "Response exceeded size limit of {limit} bytes"),
            Self::Ssrf(msg)
            | Self::LocalDnsSsrf(msg)
            | Self::HttpStatus(_, msg)
            | Self::RouteIndependent(msg)
            | Self::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for DownloadError {}

/// Error text for a redirect chain over the five-hop limit (both the direct
/// client's redirect policy and the proxied manual hop loop).
const REDIRECT_LIMIT_MSG: &str = "Too many redirects (max 5)";

/// Check if an error message indicates an SSRF policy rejection.
#[must_use]
pub fn is_ssrf_error(err: &str) -> bool {
    err.contains(SSRF_BLOCK_MARKER)
        || err.contains(LOCAL_DNS_SSRF_MARKER)
        || err.contains("SSRF protection")
        || err.contains("Redirect to private")
        || err.contains("Direct DNS returned non-public address")
}

/// Configuration for HTTP client building.
#[derive(Debug, Clone)]
pub struct HttpClientConfig {
    pub user_agent: Option<String>,
    pub timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub proxy_url: Option<String>,
    pub resolve_pin: Option<(String, std::net::SocketAddr)>,
    pub allowed_private_host: Option<String>,
    /// Active fake-IP ranges the resolver rejects as synthetic.
    pub fake_ip_ranges: zephyr_core::config::FakeIpRanges,
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            user_agent: None,
            timeout_secs: 30,
            connect_timeout_secs: 30,
            proxy_url: None,
            resolve_pin: None,
            allowed_private_host: None,
            fake_ip_ranges: zephyr_core::config::FakeIpRanges::default(),
        }
    }
}

/// Format a host:port string, handling IPv6 bracket notation.
fn format_host_port(host: &str, port: u16) -> String {
    zephyr_core::config::fetch_util::format_host_port(host.to_owned(), port)
}

/// 全局 DNS 信号量，限制并发阻塞式 DNS 解析任务最多为 32 个，防止并发刷新时占满 Tokio 阻塞线程池。
///
/// 注意：permit 会随解析任务一起存活到 `getaddrinfo` 返回，而调用方的超时只结束
/// 等待、不回收 permit。因此当 32 次解析都被卡住时，后续解析会在这里快速失败
/// （"DNS deadline elapsed" / "DNS semaphore acquisition timed out"），而不是继续
/// 堆积阻塞任务。这是**有意为之的背压**：若改为在调用方超时时提前释放 permit，
/// 新的请求会再开一批同样卡死的解析，占满 Tokio 阻塞池并影响所有其它阻塞任务，
/// 把"快速失败"变成"资源耗尽"。
pub static DNS_SEMAPHORE: std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(32)));

/// Resolve a redirect destination before a shared deadline and reject empty results.
pub(crate) async fn resolve_host_addrs_before_deadline(
    host: &str,
    port: u16,
    deadline: tokio::time::Instant,
) -> Result<Vec<std::net::SocketAddr>, String> {
    let permit = tokio::time::timeout_at(deadline, DNS_SEMAPHORE.clone().acquire_owned())
        .await
        .map_err(|_elapsed| format!("DNS deadline elapsed while resolving '{host}'"))?
        .map_err(|e| format!("DNS semaphore acquisition failed: {e}"))?;

    let host_port = format_host_port(host, port);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let result = std::net::ToSocketAddrs::to_socket_addrs(&host_port)
            .map(std::iter::Iterator::collect::<Vec<_>>);
        let _ = tx.send(result);
    });
    drop(handle);

    let res = tokio::time::timeout_at(deadline, rx).await;

    let addrs = res
        .map_err(|_timeout| format!("DNS resolution timed out for '{host}'"))?
        .map_err(|_join_err| format!("DNS resolution task ended unexpectedly for '{host}'"))?
        .map_err(|e| format!("DNS resolution failed for '{host}': {e}"))?;
    if addrs.is_empty() {
        return Err(format!("DNS resolution returned no addresses for '{host}'"));
    }
    Ok(addrs)
}

type DnsBoxError = Box<dyn std::error::Error + Send + Sync>;

/// Safe DNS resolver that rejects private addresses at connection time.
#[derive(Clone, Default, Debug)]
pub struct SafeDnsResolver {
    /// Host explicitly entered by user as private/LAN destination.
    pub allowed_private_host: Option<String>,
    /// Active fake-IP ranges used to reject synthetic addresses.
    pub fake_ip_ranges: zephyr_core::config::FakeIpRanges,
}

impl reqwest::dns::Resolve for SafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allowed = self.allowed_private_host.clone();
        let fake_ip_ranges = self.fake_ip_ranges.clone();
        Box::pin(async move {
            let raw_host = name.as_str().trim_end_matches('.');
            let host = raw_host.to_owned();
            let is_allowed = allowed
                .as_deref()
                .is_some_and(|a| a.trim_end_matches('.').eq_ignore_ascii_case(&host));

            if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                if fake_ip_ranges.contains(ip) {
                    return Err(Box::new(std::io::Error::other(format!(
                        "DNS resolved to synthetic fake-IP for '{host}'; destination cannot be verified for direct connection"
                    ))) as DnsBoxError);
                }
                if !is_allowed && is_private_ip(ip) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("{SSRF_BLOCK_MARKER} Connection to private IP blocked: {ip}"),
                    )) as DnsBoxError);
                }
                let addr = std::net::SocketAddr::new(ip, 0);
                let addrs: Box<dyn Iterator<Item = std::net::SocketAddr> + Send> =
                    Box::new(std::iter::once(addr));
                return Ok(addrs);
            }

            if !is_allowed
                && (is_single_label_host(&host)
                    || (is_private_host(&host) && is_literal_private_host(&host)))
            {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{SSRF_BLOCK_MARKER} Connection to private host blocked: {host}"),
                )) as DnsBoxError);
            }

            let permit = match tokio::time::timeout(
                Duration::from_secs(5),
                DNS_SEMAPHORE.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(p)) => p,
                Ok(Err(e)) => {
                    return Err(Box::new(std::io::Error::other(format!(
                        "DNS semaphore acquisition error: {e}"
                    ))) as DnsBoxError);
                }
                Err(_) => {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("DNS semaphore acquisition timed out for '{host}'"),
                    )) as DnsBoxError);
                }
            };

            let host_port = format_host_port(&host, 0);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let handle = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let res = std::net::ToSocketAddrs::to_socket_addrs(&host_port)
                    .map(std::iter::Iterator::collect::<Vec<_>>);
                let _ = tx.send(res);
            });
            drop(handle);

            let res = tokio::time::timeout(Duration::from_secs(5), rx).await;

            let addrs = match res {
                Ok(Ok(Ok(addrs))) => addrs,
                Ok(Ok(Err(e))) => {
                    return Err(Box::new(e) as DnsBoxError);
                }
                Ok(Err(_)) => {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("DNS resolution task cancelled for '{host}'"),
                    )) as DnsBoxError);
                }
                Err(_) => {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("DNS resolution timed out for '{host}'"),
                    )) as DnsBoxError);
                }
            };

            let mut resolved_addrs = Vec::new();
            for addr in addrs {
                if fake_ip_ranges.contains(addr.ip()) {
                    return Err(Box::new(std::io::Error::other(format!(
                        "DNS resolved to synthetic fake-IP for '{host}'; destination cannot be verified for direct connection"
                    ))) as DnsBoxError);
                }
                if !is_allowed && is_private_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "{LOCAL_DNS_SSRF_MARKER} DNS resolved to private IP: {} -> {}",
                            host,
                            addr.ip()
                        ),
                    )) as DnsBoxError);
                }
                resolved_addrs.push(addr);
            }

            if resolved_addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("No IP addresses found for {host}"),
                )) as DnsBoxError);
            }

            let iter: Box<dyn Iterator<Item = std::net::SocketAddr> + Send> =
                Box::new(resolved_addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Custom redirect policy shared between direct and proxied HTTP client builders.
///
/// Strictly enforces SSRF protections on each redirect hop, including the
/// active fake-IP ranges (custom `dns.fake-ip-range` values).
pub(crate) fn safe_redirect_policy(
    allowed_private_host: Option<String>,
    fake_ip_ranges: zephyr_core::config::FakeIpRanges,
) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        // `previous()` includes the original URL, so it holds N entries when
        // the N-th redirect is being decided: allow five hops, reject the sixth
        // (the same limit as the manual hop loop in the subscription download).
        if attempt.previous().len() > 5 {
            return attempt.error(REDIRECT_LIMIT_MSG);
        }

        if let Err(e) = check_redirect_target(
            attempt.url(),
            allowed_private_host.as_deref(),
            &fake_ip_ranges,
        ) {
            return attempt.error(e);
        }

        attempt.follow()
    })
}

/// Build a configured reqwest HTTP client with:
/// - Custom redirect policy (max 5 hops, SSRF protection against private IPs)
/// - Strict timeouts
/// - Custom DNS resolver (`SafeDnsResolver`) for direct connections
/// - Optional DNS pinning (`resolve_pin`)
/// - `.no_proxy()` by default to prevent system proxy leaks
pub fn build_http_client(config: HttpClientConfig) -> Result<reqwest::Client, String> {
    build_client(config, Purpose::Text)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Text,
    Dependency(u64),
}

fn build_client(config: HttpClientConfig, purpose: Purpose) -> Result<reqwest::Client, String> {
    // .no_proxy() by default to prevent system proxy leaks (SSRF attack surface reduction).
    // A proxy is only added if explicitly configured via config.proxy_url.
    let mut client_builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(config.timeout_secs))
        .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
        .redirect(safe_redirect_policy(
            config.allowed_private_host.clone(),
            config.fake_ip_ranges.clone(),
        ))
        .no_proxy();

    // Register safe connection-time DNS resolver for direct clients only
    if config.proxy_url.is_none() {
        client_builder = client_builder.dns_resolver(std::sync::Arc::new(SafeDnsResolver {
            allowed_private_host: config.allowed_private_host.clone(),
            fake_ip_ranges: config.fake_ip_ranges.clone(),
        }));
    }
    if config.proxy_url.is_some() || matches!(purpose, Purpose::Dependency(_)) {
        // Check every hop before it can access another source or use a proxy.
        client_builder = client_builder.redirect(reqwest::redirect::Policy::none());
    }

    // Add proxy if configured
    if let Some(proxy_url) = config.proxy_url {
        let proxy =
            reqwest::Proxy::all(&proxy_url).map_err(|e| format!("Failed to create proxy: {e}"))?;
        client_builder = client_builder.proxy(proxy);
    }

    // Add DNS pinning if configured
    if let Some((host, addr)) = config.resolve_pin {
        client_builder = client_builder.resolve(&host, addr);
    }

    // Set User-Agent (simple default, no Shadowrocket handling here)
    // Shadowrocket and other custom UA handling is done in subscription.rs
    let ua = config
        .user_agent
        .unwrap_or_else(|| format!("Zephyr/{}", env!("CARGO_PKG_VERSION")));
    client_builder = client_builder.user_agent(ua);

    client_builder
        .build()
        .map_err(|e| format!("HTTP client build failed: {e}"))
}

/// Read the active `run_config.yaml` once and extract both the managed proxy
/// endpoint and the fake-IP ranges in effect.
///
/// Returns `None` when there is no app handle, the core is not running, or the
/// configuration cannot be read and parsed before `deadline`. Callers treat `None` as "no
/// proxy fallback possible", which fails closed: an unreadable configuration
/// must not let a proxy request through with unrecognized fake-IP ranges.
pub(crate) async fn read_active_runtime_config(
    app: Option<&tauri::AppHandle>,
    deadline: tokio::time::Instant,
) -> Option<(Option<ProxyEndpoint>, zephyr_core::config::FakeIpRanges)> {
    let app_handle = app?;
    if !super::subscription::is_core_running(app_handle) {
        return None;
    }
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        use tauri::Manager as _;
        let state = app_handle.state::<super::CoreState>();
        let core = state.0.lock().ok()?;
        if core.extension_session().is_some() {
            return crate::kernel::providers::download_ranges(&core).map(|ranges| (None, ranges));
        }
    }
    let paths = super::resolve_app_paths(app_handle).ok()?;
    let content = tokio::time::timeout_at(
        deadline,
        tokio::fs::read_to_string(paths.core_dir.join("run_config.yaml")),
    )
    .await
    .ok()?
    .ok()?;
    // A malformed file would otherwise yield no endpoint and the default
    // fake-IP ranges, silently dropping a custom range the core is using.
    serde_yaml::from_str::<serde_yaml::Value>(&content).ok()?;
    let endpoint = super::core_process::extract_configured_proxy_endpoint(&content);
    let ranges = zephyr_core::config::FakeIpRanges::from_config_yaml(&content);
    Some((endpoint, ranges))
}

/// Verdict from proxy DNS pre-flight verification.
#[derive(Debug)]
pub(crate) enum ProxyDnsVerdict {
    /// Destination resolved to private or synthetic address.
    Private(String),
    /// Destination could not be verified as public via DNS.
    Unverified,
    /// Destination was confirmed as a public IP.
    Public,
    /// Both DNS legs answered with synthetic fake-IP addresses only, which is
    /// the normal state while TUN hijacks DNS in `fake-ip` mode. No public
    /// address could be confirmed by any leg, so the destination stays
    /// unverified; the payload names the host for an actionable message.
    FakeIpOnly(String),
}

/// Actionable hint for a destination that only ever resolved to fake-IP answers.
///
/// Synthetic addresses are never treated as public (the core resolves the host
/// itself when proxying, so a fake-IP answer alone cannot rule out a private
/// destination). The preflight therefore fails closed; this message tells the
/// user which state they are in instead of a generic "unverified" failure.
///
/// The "synthetic fake-IP" wording is load-bearing: [`classify_sub_error`]
/// matches on it to report the failure as `SUB_DNS_FAILED`.
fn fake_ip_tun_hint(host: &str) -> String {
    format!(
        "DNS resolved to synthetic fake-IP address only for '{host}' (DNS is hijacked by TUN \
         fake-ip mode), so no public address can be confirmed. Disable TUN to download, \
         or switch the core's DNS enhanced-mode to redir-host"
    )
}

/// Decide whether a proxy fallback destination is verified public.
///
/// Combines the Mihomo DNS verdict with the local DNS leg of the preflight:
///
/// - `Public`: the core confirmed a real public address. This verdict alone is
///   sufficient — the local leg is a *veto* on this path (private answers still
///   reject the destination, canonical sinkhole answers are tolerated), not a
///   required confirmation, because local DNS can be broken or TUN-hijacked
///   while the core's own resolver answers correctly.
/// - `FakeIpOnly`: the core runs synthetic fake-IP DNS. Acceptable only when
///   the local resolver independently confirmed a public address; fake-IP
///   answers alone are never proof of a public destination (the core would
///   resolve the host itself, which could reach a private address).
/// - `Private` / `UnavailableOrFailed`: fail closed, including Mihomo DNS
///   timeouts and failures — local DNS alone can never verify a destination the
///   core is going to resolve itself.
#[must_use]
const fn is_proxy_destination_public(
    mihomo: super::subscription::MihomoDnsVerdict,
    local_verified_public: bool,
) -> bool {
    match mihomo {
        super::subscription::MihomoDnsVerdict::Public => true,
        super::subscription::MihomoDnsVerdict::FakeIpOnly => local_verified_public,
        super::subscription::MihomoDnsVerdict::Private
        | super::subscription::MihomoDnsVerdict::UnavailableOrFailed => false,
    }
}

/// Client error codes whose outcome can depend on the network path (client IP,
/// geo-blocking, WAF/CDN rules, per-IP rate limits, legal blocks) rather than
/// on the origin resource itself. These remain eligible for proxy fallback;
/// other 4xx codes are deterministic origin answers and must not be retried.
#[must_use]
pub(crate) const fn is_route_dependent_status(status: u16) -> bool {
    matches!(status, 403 | 407 | 408 | 429 | 451)
}

/// Concurrently check local DNS and proxy (Mihomo) DNS to classify destination eligibility.
pub(crate) async fn check_proxy_dns_destination(
    app: Option<&tauri::AppHandle>,
    host: &str,
    port: u16,
    deadline: tokio::time::Instant,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> Result<ProxyDnsVerdict, String> {
    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    if rem.is_zero() {
        return Err("Request deadline exceeded".to_owned());
    }

    let local_budget = Duration::from_millis(1000).min(rem);
    let local_dns_future =
        resolve_host_addrs_before_deadline(host, port, tokio::time::Instant::now() + local_budget);

    let proxy_budget = Duration::from_millis(1500).min(rem);
    let proxy_dns_future = async {
        if let Some(app_handle) = app {
            super::subscription::check_mihomo_dns_is_private(
                app_handle,
                host,
                proxy_budget,
                fake_ip_ranges,
            )
            .await
        } else {
            super::subscription::MihomoDnsVerdict::UnavailableOrFailed
        }
    };

    let (local_dns_res, mihomo_verdict) = tokio::join!(local_dns_future, proxy_dns_future);

    if mihomo_verdict == super::subscription::MihomoDnsVerdict::Private {
        return Ok(ProxyDnsVerdict::Private(
            "resolved to private IP via proxy DNS".to_owned(),
        ));
    }

    let mut local_verified_public = false;
    let mut local_synthetic_only = false;
    if let Ok(local_addrs) = &local_dns_res {
        match zephyr_core::config::subscription::validate_public_host_addrs_with_ranges(
            host,
            local_addrs,
            fake_ip_ranges,
        ) {
            Err(zephyr_core::config::PublicHostAddrError::SsrfBlocked(e)) => {
                // Tolerate only canonical sinkhole answers (0.0.0.0, 127.0.0.1, ::, ::1) when proxy DNS disagrees.
                // `is_loopback` is exact for IPv6 (::1) but covers all of
                // 127/8 for IPv4, so IPv4 is matched against 127.0.0.1 itself.
                let only_sinkhole = local_addrs.iter().all(|a| match a.ip() {
                    std::net::IpAddr::V4(v4) => {
                        v4.is_unspecified() || v4 == std::net::Ipv4Addr::LOCALHOST
                    }
                    std::net::IpAddr::V6(v6) => v6.is_unspecified() || v6.is_loopback(),
                });
                if mihomo_verdict == super::subscription::MihomoDnsVerdict::Public && only_sinkhole
                {
                    // fall through to Mihomo verdict
                } else {
                    return Ok(ProxyDnsVerdict::Private(format!(
                        "resolved to private IP: {e}"
                    )));
                }
            }
            Ok(_) => {
                local_verified_public = true;
            }
            // Every local answer is a synthetic fake-IP address: the local leg
            // cannot confirm a public destination, but this is a distinct,
            // explainable state rather than a plain resolution failure.
            Err(zephyr_core::config::PublicHostAddrError::NoAddresses(_)) => {
                local_synthetic_only = !local_addrs.is_empty()
                    && local_addrs.iter().all(|a| fake_ip_ranges.contains(a.ip()));
            }
            _ => {}
        }
    }

    // A destination is verified public if:
    // 1. Mihomo DNS positively confirmed it as public. Local DNS does not have
    //    to confirm on this path — it only vetoes: private local answers were
    //    already rejected above unless they are canonical sinkhole answers
    //    (tolerated when Mihomo agrees the host is public), and a failed or
    //    fake-IP-only local leg leaves the core's positive answer standing,
    //    because the core resolves the host itself when proxying.
    // 2. Mihomo DNS positively confirmed it operates in synthetic fake-IP mode (FakeIpOnly), AND local DNS
    //    independently confirmed a public address. A synthetic fake-IP answer alone never proves the
    //    destination is public: the core resolves the host itself when proxying, which could reach a
    //    private address, so TUN fake-IP-only setups fail closed here.
    // If the Mihomo DNS query failed or was unavailable, local DNS alone CANNOT verify a proxy
    // destination (prevents intranet split-horizon routing and DNS rebinding blind spots).
    let host_verified_public = is_proxy_destination_public(mihomo_verdict, local_verified_public);

    if host_verified_public {
        Ok(ProxyDnsVerdict::Public)
    } else if local_synthetic_only
        && mihomo_verdict == super::subscription::MihomoDnsVerdict::FakeIpOnly
    {
        // Both legs agree the host only has synthetic answers: report the cause
        // instead of a generic unverified result.
        Ok(ProxyDnsVerdict::FakeIpOnly(fake_ip_tun_hint(host)))
    } else {
        Ok(ProxyDnsVerdict::Unverified)
    }
}

/// Verify that a candidate host for proxy fallback resolves to a verified public destination.
///
/// Returns `Ok(())` on positive public confirmation, or [`DownloadError`] on rejection or failure.
pub(crate) async fn verify_proxy_destination(
    app: Option<&tauri::AppHandle>,
    host: &str,
    port: u16,
    deadline: tokio::time::Instant,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> Result<(), DownloadError> {
    let clean_host = host.trim_matches(['[', ']'].as_slice());
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        if fake_ip_ranges.contains(ip) || is_private_ip(ip) {
            return Err(DownloadError::Ssrf(format!(
                "{SSRF_BLOCK_MARKER} '{host}' is a private or synthetic IP address"
            )));
        }
        return Ok(());
    }

    match check_proxy_dns_destination(app, host, port, deadline, fake_ip_ranges).await {
        Ok(ProxyDnsVerdict::Public) => Ok(()),
        Ok(ProxyDnsVerdict::Private(detail)) => Err(DownloadError::Ssrf(format!(
            "SSRF protection: Domain '{host}' {detail}"
        ))),
        Ok(ProxyDnsVerdict::Unverified) => Err(DownloadError::Transport(format!(
            "destination '{host}' could not be verified as public via DNS"
        ))),
        Ok(ProxyDnsVerdict::FakeIpOnly(detail)) => Err(DownloadError::Transport(detail)),
        Err(e) => Err(DownloadError::Transport(e)),
    }
}

/// Fetch content from a URL via HTTP(S) with proxy fallback support.
///
/// Tries direct connection first; if that fails and a proxy is available,
/// retries through the proxy.
///
/// # Arguments
/// * `url` - The URL to fetch
/// * `host_app` - Host network policy and runtime proxy state
///
/// # Returns
/// * `Ok(String)` - The response body as a string
/// * `Err(String)` - Error message if fetch failed
pub async fn fetch_url_content(url: &str, host_app: &tauri::AppHandle) -> Result<String, String> {
    crate::kernel::prepared::native::startup::require_outbound(host_app).await?;
    let app = Some(host_app);
    let trimmed_url = url.trim();
    // Basic URL validation (scheme, host format) without DNS resolution
    // DNS resolution is deferred to allow proxy to handle it
    // `user_entered_private` covers private IPs, private-suffix names and
    // single-label intranet names: all direct-only, pinned destinations.
    let (host, port, user_entered_private) = validate_url_basic(trimmed_url)?;
    let trusted_private_literal = is_literal_private_host(&host);

    let overall_deadline = tokio::time::Instant::now() + Duration::from_secs(30);

    let is_single_label = zephyr_core::config::is_single_label_host(&host);
    // Active fake-IP ranges (custom `dns.fake-ip-range` values from the running
    // core configuration) and the managed proxy endpoint come from ONE read of
    // the active configuration, bounded by the overall deadline. When the read
    // fails while the core runs, a custom range cannot be recognised, so the
    // fetch fails closed. With no core running there is no fake-IP DNS and the
    // built-in default ranges apply.
    let (effective_proxy_endpoint, fake_ip_ranges) =
        match read_active_runtime_config(app, overall_deadline).await {
            Some((endpoint, ranges)) => (endpoint, ranges),
            None if app.is_some_and(super::subscription::is_core_running) => {
                return Err(
                    "Could not read the running core's configuration to verify the destination"
                        .to_owned(),
                );
            }
            None => (None, zephyr_core::config::FakeIpRanges::default()),
        };
    let proxy_possible =
        !user_entered_private && !is_single_label && effective_proxy_endpoint.is_some();

    // See `FakeIpRanges::contains_host_literal`. Rejecting here rather than at the
    // tier that would use the literal keeps the synthetic case out of *both* private-host
    // exemptions below.
    if fake_ip_ranges.contains_host_literal(&host) {
        return Err(format!(
            "Invalid URL: synthetic fake-IP address '{host}' is not a routable destination"
        ));
    }

    let (direct_deadline, direct_body_deadline, direct_conn_timeout_secs) = if proxy_possible {
        // Reserve ample budget for proxy tier. Fast-fail direct connection on blocked domains
        // with 3s connect timeout and 10s request window. The body may take longer, but
        // stops 10s before the overall deadline so a direct server that sends headers and
        // then stalls cannot use up the time the proxy tier needs.
        let now = tokio::time::Instant::now();
        let deadline = (now + Duration::from_secs(10)).min(overall_deadline);
        let body_deadline = overall_deadline
            .checked_sub(Duration::from_secs(10))
            .map_or(deadline, |d| d.max(deadline));
        (deadline, body_deadline, 3)
    } else {
        let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
        let secs = remaining.as_secs().max(1);
        (overall_deadline, overall_deadline, secs)
    };

    // Try direct connection first (with DNS pinning for public and private-suffix hostnames).
    let direct_result = try_direct_download(
        trimmed_url,
        &host,
        port,
        trusted_private_literal,
        user_entered_private,
        direct_deadline,
        direct_conn_timeout_secs,
        direct_body_deadline,
        &fake_ip_ranges,
        Purpose::Text,
    )
    .await;

    // Route-dependent client errors (geo/WAF blocks, per-IP rate limits, legal
    // blocks) can succeed through the managed proxy, so when a proxy tier is
    // available they join the fallback path instead of short-circuiting.
    let direct_outcome = match direct_result {
        Err(DownloadError::HttpStatus(status, err))
            if proxy_possible && is_route_dependent_status(status) =>
        {
            Err(DownloadError::Transport(err))
        }
        other => other,
    };

    match direct_outcome {
        Ok(content) => Ok(String::from_utf8_lossy(&content).into_owned()),
        Err(DownloadError::Ssrf(direct_err)) => {
            crate::emit_warn!(
                Subscription,
                SUB_DIRECT_DOWNLOAD_FAILED,
                "Direct download failed (SSRF blocked): {direct_err}"
            );

            // Connect-time or redirect SSRF rejection is a security policy decision,
            // not a transient transport failure or sinkhole. Reject immediately instead of retrying through proxy.
            Err(direct_err)
        }
        Err(DownloadError::HttpStatus(status, direct_err)) => {
            crate::emit_warn!(
                Subscription,
                SUB_DIRECT_DOWNLOAD_FAILED,
                "Direct download returned {status}: {direct_err}"
            );

            // A deterministic 4xx client error (or no proxy tier available) is a
            // final origin answer. Retrying through the proxy would only repeat it.
            Err(direct_err)
        }
        Err(err @ (DownloadError::RouteIndependent(_) | DownloadError::SizeLimit(_))) => {
            let direct_err = err.to_string();
            crate::emit_warn!(
                Subscription,
                SUB_DIRECT_DOWNLOAD_FAILED,
                "Direct download failed: {direct_err}"
            );
            Err(direct_err)
        }
        Err(DownloadError::LocalDnsSsrf(direct_err))
        | Err(DownloadError::Transport(direct_err)) => {
            crate::emit_warn!(
                Subscription,
                SUB_DIRECT_DOWNLOAD_FAILED,
                "Direct download failed: {direct_err}"
            );

            // `proxy_possible` already excludes private-suffix names, single-label
            // hosts and a missing managed endpoint; those stay direct-only.
            let Some(proxy_endpoint) = effective_proxy_endpoint.filter(|_| proxy_possible) else {
                return Err(direct_err);
            };
            let remaining = overall_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining < Duration::from_millis(500) {
                return Err(format!(
                    "Direct: {direct_err}; Proxy: skipped due to deadline exhaustion"
                ));
            }
            if let Err(e) =
                verify_proxy_destination(app, &host, port, overall_deadline, &fake_ip_ranges).await
            {
                return match e {
                    DownloadError::Ssrf(msg) | DownloadError::LocalDnsSsrf(msg) => Err(msg),
                    msg @ (DownloadError::Transport(_)
                    | DownloadError::HttpStatus(..)
                    | DownloadError::SizeLimit(_)
                    | DownloadError::RouteIndependent(_)) => {
                        Err(format!("Direct: {direct_err}; Proxy: skipped, {msg}"))
                    }
                };
            }

            // Proxy-tier DNS rebinding residual risk: the proxy resolves the host
            // itself (remote DNS, virtual hosting), so the preflight above narrows
            // but cannot close a rebinding race between the check and the
            // connection. Accepted trade-off for proxy compatibility.
            crate::emit_info!(
                Subscription,
                SUB_PROXY_RETRY,
                "Retrying with proxy on port {} ({})...",
                proxy_endpoint.port,
                proxy_endpoint.scheme.as_str()
            );
            try_proxy_download(
                trimmed_url,
                proxy_endpoint,
                app,
                overall_deadline,
                &fake_ip_ranges,
                Purpose::Text,
            )
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .map_err(|proxy_err| format!("Direct: {direct_err}; Proxy: {proxy_err}"))
        }
    }
}

/// A dependency may be binary. Keep transport details and signed URLs out
/// of errors and leave fallback decisions to the preparation owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyError {
    SizeLimit,
    Policy,
    Response,
    Transport,
    Deadline,
}

impl From<DownloadError> for DependencyError {
    fn from(error: DownloadError) -> Self {
        match error {
            DownloadError::Ssrf(_) | DownloadError::LocalDnsSsrf(_) => Self::Policy,
            DownloadError::SizeLimit(_) => Self::SizeLimit,
            DownloadError::RouteIndependent(_) => Self::Response,
            DownloadError::HttpStatus(status, _) if !is_route_dependent_status(status) => {
                Self::Response
            }
            DownloadError::Transport(_) | DownloadError::HttpStatus(_, _) => Self::Transport,
        }
    }
}

#[derive(Clone, Copy)]
pub enum DependencyRoute<'a> {
    /// Only an independent, exact grant can authorize a private source.
    Direct {
        approved_private_url: Option<&'a str>,
    },
    /// The caller must own a confirmed, normal-mode endpoint for this run.
    Proxy(ProxyEndpoint),
}

pub async fn fetch_dependency(
    app: Option<&tauri::AppHandle>,
    url: &str,
    route: DependencyRoute<'_>,
    deadline: tokio::time::Instant,
    ranges: &zephyr_core::config::FakeIpRanges,
    max_bytes: u64,
) -> Result<Vec<u8>, DependencyError> {
    let (host, port, private) =
        validate_url_basic(url).map_err(|_error| DependencyError::Policy)?;
    let parsed = reqwest::Url::parse(url).map_err(|_error| DependencyError::Policy)?;
    if ranges.contains_host_literal(&host)
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || (private
            && !matches!(route, DependencyRoute::Direct { approved_private_url: Some(allowed) } if allowed == url))
    {
        return Err(DependencyError::Policy);
    }
    let request = async {
        match route {
            DependencyRoute::Direct { .. } => try_direct_download(
                url,
                &host,
                port,
                is_literal_private_host(&host),
                private,
                deadline,
                5,
                deadline,
                ranges,
                Purpose::Dependency(max_bytes),
            )
            .await
            .map_err(DependencyError::from),
            DependencyRoute::Proxy(endpoint) => {
                verify_proxy_destination(app, &host, port, deadline, ranges).await?;
                try_proxy_download(
                    url,
                    endpoint,
                    app,
                    deadline,
                    ranges,
                    Purpose::Dependency(max_bytes),
                )
                .await
                .map_err(DependencyError::from)
            }
        }
    };
    let bytes = tokio::time::timeout_at(deadline, request)
        .await
        .map_err(|_elapsed| DependencyError::Deadline)??;
    if bytes.is_empty() {
        return Err(DependencyError::Response);
    }
    Ok(bytes)
}

/// Basic URL validation without DNS resolution.
///
/// Returns `(host, port, user_entered_private)` for further processing.
fn validate_url_basic(url: &str) -> Result<(String, u16, bool), String> {
    zephyr_core::config::subscription::validate_subscription_url_basic(url)
}

/// Try direct download with DNS pinning for public and private-suffix hostnames.
///
/// `deadline` bounds connection setup and response headers only; `body_deadline`
/// (the overall request deadline) bounds the streaming body read, so a slow but
/// reachable direct download is not cut off by the short direct budget.
#[allow(clippy::too_many_arguments)]
async fn try_direct_download(
    url: &str,
    host: &str,
    port: u16,
    trusted_private_literal: bool,
    user_entered_private: bool,
    deadline: tokio::time::Instant,
    conn_timeout_secs: u64,
    body_deadline: tokio::time::Instant,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
    purpose: Purpose,
) -> Result<Vec<u8>, DownloadError> {
    let private_suffix_host = user_entered_private && !trusted_private_literal;
    let resolve_pin = if trusted_private_literal {
        None
    } else if private_suffix_host {
        let addrs = resolve_host_addrs_before_deadline(host, port, deadline)
            .await
            .map_err(DownloadError::Transport)?;
        let valid_addr = addrs
            .into_iter()
            .find(|addr| !fake_ip_ranges.contains(addr.ip()))
            .ok_or_else(|| {
                DownloadError::Transport(format!(
                    "Private host '{host}' resolved only to synthetic fake-IP addresses"
                ))
            })?;
        Some((host.to_owned(), valid_addr))
    } else {
        let addr = resolve_and_pin(host, port, deadline, fake_ip_ranges).await?;
        Some((host.to_owned(), addr))
    };

    let allowed_private_host = user_entered_private.then(|| host.to_owned());

    // The client's total timeout follows the overall deadline; only the connect
    // timeout keeps the short direct budget.
    let overall_remaining = body_deadline.saturating_duration_since(tokio::time::Instant::now());
    let timeout_secs = overall_remaining.as_secs().max(1);

    let config = HttpClientConfig {
        resolve_pin,
        allowed_private_host: allowed_private_host.clone(),
        timeout_secs,
        connect_timeout_secs: conn_timeout_secs.min(timeout_secs),
        fake_ip_ranges: fake_ip_ranges.clone(),
        ..Default::default()
    };
    let client = build_client(config, purpose).map_err(DownloadError::Transport)?;
    fetch_body(
        &client,
        url,
        deadline,
        body_deadline,
        false,
        None,
        allowed_private_host.as_deref(),
        fake_ip_ranges,
        purpose,
    )
    .await
}

/// Resolve host and return first valid public address for DNS pinning.
///
/// The port is included in resolution to ensure the returned `SocketAddr`
/// matches the request port (e.g., 443 for HTTPS).
///
/// Security: If ANY resolved address is private, the request is blocked.
/// This prevents DNS rebinding attacks where a public domain resolves to
/// both public and private IPs.
async fn resolve_and_pin(
    host: &str,
    port: u16,
    deadline: tokio::time::Instant,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> Result<std::net::SocketAddr, DownloadError> {
    let addrs = resolve_host_addrs_before_deadline(host, port, deadline)
        .await
        .map_err(DownloadError::Transport)?;

    match zephyr_core::config::subscription::validate_public_host_addrs_with_ranges(
        host,
        &addrs,
        fake_ip_ranges,
    ) {
        Ok((_, Some(addr), _)) => Ok(addr),
        Ok((_, None, _)) => Err(DownloadError::Transport(
            "Could not resolve any IP address for the host".to_owned(),
        )),
        Err(PublicHostAddrError::SsrfBlocked(msg)) => {
            let sanitized = msg.strip_prefix("SSRF protection: ").unwrap_or(&msg);
            Err(DownloadError::LocalDnsSsrf(format!(
                "Direct DNS returned non-public address: {sanitized}"
            )))
        }
        Err(PublicHostAddrError::NoAddresses(msg)) => {
            // Every answer was synthetic: the direct pin cannot use a fake-IP
            // address, and the usual cause is TUN hijacking DNS in fake-ip
            // mode. Name that state instead of a generic resolution failure.
            if !addrs.is_empty() && addrs.iter().all(|a| fake_ip_ranges.contains(a.ip())) {
                Err(DownloadError::Transport(fake_ip_tun_hint(host)))
            } else {
                Err(DownloadError::Transport(msg))
            }
        }
        Err(e) => Err(DownloadError::Transport(e.to_string())),
    }
}

/// Try proxy download without DNS pinning.
///
/// SSRF protection for proxy path:
/// - Initial URL host validated (private host check)
/// - Redirect policy blocks redirects to private hosts/IPs
/// - Proxy-side SSRF is NOT preventable client-side — inherent to proxy architecture
async fn try_proxy_download(
    url: &str,
    proxy_endpoint: super::ProxyEndpoint,
    app: Option<&tauri::AppHandle>,
    deadline: tokio::time::Instant,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
    purpose: Purpose,
) -> Result<Vec<u8>, DownloadError> {
    let proxy_url = proxy_endpoint.proxy_url();
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(DownloadError::Transport(
            "skipped due to deadline exhaustion".to_owned(),
        ));
    }
    let timeout_secs = remaining.as_secs().max(1);

    // No DNS pinning for proxy - let proxy handle DNS resolution
    let config = HttpClientConfig {
        proxy_url: Some(proxy_url),
        resolve_pin: None,
        timeout_secs,
        connect_timeout_secs: timeout_secs,
        ..Default::default()
    };
    let client = build_client(config, purpose).map_err(DownloadError::Transport)?;
    fetch_body(
        &client,
        url,
        deadline,
        deadline,
        true,
        app,
        None,
        fake_ip_ranges,
        purpose,
    )
    .await
}

/// Format an error and its source chain into a combined string.
pub(crate) fn format_error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut messages = Vec::new();
    let mut current = Some(e);
    while let Some(error) = current {
        let msg = error.to_string();
        if !messages.contains(&msg) {
            messages.push(msg);
        }
        current = error.source();
    }
    messages.join(": ")
}

#[derive(Debug)]
pub(crate) enum RedirectHopError {
    Ssrf(String),
    Transport(String),
}

/// Validates a single redirect hop for scheme, destination IP safety, and DNS verification.
/// Concurrently checks local DNS and proxy DNS on proxied hops to avoid stalls.
pub(crate) async fn validate_redirect_hop(
    current_url: &str,
    location_header: &str,
    is_proxied: bool,
    app: Option<&tauri::AppHandle>,
    allowed_private_host: Option<&str>,
    deadline: tokio::time::Instant,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> Result<reqwest::Url, RedirectHopError> {
    let parsed_base =
        reqwest::Url::parse(current_url).map_err(|e| RedirectHopError::Transport(e.to_string()))?;
    let next_url = parsed_base
        .join(location_header)
        .map_err(|e| RedirectHopError::Transport(e.to_string()))?;

    zephyr_core::config::fetch_util::check_redirect_target(
        &next_url,
        allowed_private_host,
        fake_ip_ranges,
    )
    .map_err(RedirectHopError::Ssrf)?;

    let next_host = next_url.host_str().ok_or_else(|| {
        RedirectHopError::Ssrf(format!("{SSRF_BLOCK_MARKER} Redirect URL has no host"))
    })?;

    let clean_next_host = next_host.trim_matches(['[', ']'].as_slice());
    if let Ok(ip) = clean_next_host.parse::<std::net::IpAddr>() {
        // Literal-IP redirects bypass DNS: check them against the active
        // fake-IP ranges here, since a synthetic address from a custom range is
        // not a real destination.
        if fake_ip_ranges.contains(ip) {
            return Err(RedirectHopError::Ssrf(format!(
                "{SSRF_BLOCK_MARKER} Redirect to fake IP blocked: {next_host}"
            )));
        }
        return Ok(next_url);
    }

    let port = next_url.port_or_known_default().unwrap_or(80);

    if is_proxied {
        match check_proxy_dns_destination(app, next_host, port, deadline, fake_ip_ranges).await {
            Ok(ProxyDnsVerdict::Public) => {}
            Ok(ProxyDnsVerdict::Private(detail)) => {
                return Err(RedirectHopError::Ssrf(format!(
                    "{SSRF_BLOCK_MARKER} Redirect destination '{next_host}' {detail}"
                )));
            }
            Ok(ProxyDnsVerdict::Unverified) => {
                return Err(RedirectHopError::Transport(format!(
                    "Redirect destination could not be verified as public via DNS: {next_host}"
                )));
            }
            Ok(ProxyDnsVerdict::FakeIpOnly(detail)) => {
                return Err(RedirectHopError::Transport(detail));
            }
            Err(e) => return Err(RedirectHopError::Transport(e)),
        }
    }
    // Direct clients handle redirect hops automatically via safe_redirect_policy and SafeDnsResolver.

    Ok(next_url)
}

/// Classify a failed request by its error chain.
fn classify_send_error(chain: &str) -> DownloadError {
    let msg = format!("Download failed: {chain}");
    if chain.contains(LOCAL_DNS_SSRF_MARKER) {
        let sanitized = chain.replace(LOCAL_DNS_SSRF_MARKER, "").trim().to_owned();
        DownloadError::LocalDnsSsrf(format!(
            "Direct DNS returned non-public address: {sanitized}"
        ))
    } else if is_ssrf_error(chain) {
        DownloadError::Ssrf(msg)
    } else if chain.contains(REDIRECT_LIMIT_MSG) {
        // The direct client's redirect policy hit the hop limit: that is the
        // origin's redirect chain, which the proxy would follow the same way.
        DownloadError::RouteIndependent(msg)
    } else {
        DownloadError::Transport(msg)
    }
}

/// A private grant is for one exact URL. Even a relative redirect on that
/// server would allow the remote document to choose a different resource.
fn check_dependency_redirect(
    current: &reqwest::Url,
    location: &str,
    private: bool,
) -> Result<(), DownloadError> {
    let denied = || DownloadError::Ssrf("Unauthorized dependency redirect".to_owned());
    let next = current.join(location).map_err(|_err| denied())?;
    if private
        || (current.scheme() == "https" && next.scheme() != "https")
        || !next.username().is_empty()
        || next.password().is_some()
        || next.fragment().is_some()
    {
        return Err(denied());
    }
    Ok(())
}

/// Fetch body from a response with size limiting.
///
/// `header_deadline` bounds connection setup and response headers (including
/// redirect hops); `body_deadline` bounds the streaming body read.
#[allow(clippy::too_many_arguments)]
async fn fetch_body(
    client: &reqwest::Client,
    url: &str,
    header_deadline: tokio::time::Instant,
    body_deadline: tokio::time::Instant,
    is_proxied: bool,
    app: Option<&tauri::AppHandle>,
    allowed_private_host: Option<&str>,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
    purpose: Purpose,
) -> Result<Vec<u8>, DownloadError> {
    let mut current_url = url.to_owned();
    let mut redirect_count = 0;
    let response = loop {
        let request = client.get(&current_url).send();
        let resp = tokio::time::timeout_at(header_deadline, request)
            .await
            .map_err(|_elapsed| DownloadError::Transport("Request deadline exceeded".to_owned()))?
            .map_err(|e| classify_send_error(&format_error_chain(&e)))?;

        if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if redirect_count >= 5 {
                return Err(DownloadError::RouteIndependent(
                    REDIRECT_LIMIT_MSG.to_owned(),
                ));
            }
            redirect_count += 1;
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .ok_or_else(|| {
                    DownloadError::Transport("Redirect missing Location header".to_owned())
                })?
                .to_str()
                .map_err(|_err| {
                    DownloadError::Transport("Invalid Location header encoding".to_owned())
                })?;
            if matches!(purpose, Purpose::Dependency(_)) {
                check_dependency_redirect(resp.url(), loc, allowed_private_host.is_some())?;
            }
            let next_url = validate_redirect_hop(
                &current_url,
                loc,
                is_proxied,
                app,
                allowed_private_host,
                header_deadline,
                fake_ip_ranges,
            )
            .await
            .map_err(|e| match e {
                RedirectHopError::Ssrf(msg) => DownloadError::Ssrf(msg),
                RedirectHopError::Transport(msg) => DownloadError::Transport(msg),
            })?;
            current_url = next_url.to_string();
            continue;
        }

        break resp;
    };

    read_response(response, body_deadline, purpose).await
}

async fn read_response(
    response: reqwest::Response,
    body_deadline: tokio::time::Instant,
    purpose: Purpose,
) -> Result<Vec<u8>, DownloadError> {
    if !response.status().is_success() {
        let status = response.status();
        // Keep the `HTTP ` token: classify_sub_error recognizes HTTP failures
        // through `contains_http_status`, which requires "HTTP " + 3 digits.
        let msg = format!("Download returned HTTP {status}");
        return if status.is_client_error() {
            // A 4xx response is a deterministic origin answer: retrying through
            // the proxy would only repeat it, so short-circuit the fallback.
            Err(DownloadError::HttpStatus(status.as_u16(), msg))
        } else {
            Err(DownloadError::Transport(msg))
        };
    }

    // An unsolicited partial success could silently truncate a rule list.
    if matches!(purpose, Purpose::Dependency(_))
        && (response.status() != reqwest::StatusCode::OK
            || response
                .headers()
                .contains_key(reqwest::header::CONTENT_RANGE))
    {
        return Err(DownloadError::RouteIndependent(
            "Incomplete dependency".to_owned(),
        ));
    }

    let limit = match purpose {
        Purpose::Text => MAX_RESPONSE_SIZE,
        Purpose::Dependency(max_bytes) => usize::try_from(max_bytes)
            .unwrap_or(usize::MAX)
            .min(MAX_RESPONSE_SIZE),
    };
    // Check Content-Length before reading body
    // Use unwrap_or(usize::MAX) so that on 32-bit systems where u64 > usize::MAX,
    // the check correctly triggers an error instead of passing.
    if let Some(len) = response.content_length() {
        if usize::try_from(len).unwrap_or(usize::MAX) > limit {
            return Err(DownloadError::SizeLimit(limit));
        }
    }

    // Stream read with size limit
    use futures_util::StreamExt as _;

    // Pre-allocate buffer if Content-Length is known
    let content_length = response.content_length();
    let initial_capacity = content_length
        .and_then(|l| usize::try_from(l).ok())
        .unwrap_or(0)
        .min(limit);
    let mut bytes = Vec::with_capacity(initial_capacity);

    let mut stream = response.bytes_stream();

    while let Some(chunk_result) = tokio::time::timeout_at(body_deadline, stream.next())
        .await
        .map_err(|_elapsed| {
            DownloadError::Transport("Download deadline exceeded during body read".to_owned())
        })?
    {
        let chunk = chunk_result
            .map_err(|e| DownloadError::Transport(format!("Failed to read chunk: {e}")))?;
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(DownloadError::SizeLimit(limit));
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_dependency_requires_exact_grant_and_preserves_binary() -> std::io::Result<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/rules?private=token", server.local_addr()?);
        let ranges = zephyr_core::config::FakeIpRanges::default();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        for route in [
            DependencyRoute::Direct {
                approved_private_url: None,
            },
            DependencyRoute::Direct {
                approved_private_url: Some("http://localhost/"),
            },
            DependencyRoute::Proxy(ProxyEndpoint::http(1)),
        ] {
            assert_eq!(
                fetch_dependency(None, &url, route, deadline, &ranges, u64::MAX).await,
                Err(DependencyError::Policy)
            );
        }
        let receive = async {
            let (mut conn, _) = server.accept().await?;
            let mut bytes = [0; 2048];
            let _count = conn.read(&mut bytes).await?;
            conn.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nSRS\x00\xff",
            )
            .await
        };
        let download = fetch_dependency(
            None,
            &url,
            DependencyRoute::Direct {
                approved_private_url: Some(&url),
            },
            deadline,
            &ranges,
            5,
        );
        let (sent, result) =
            tokio::time::timeout_at(deadline, async { tokio::join!(receive, download) }).await?;
        sent?;
        assert_eq!(result, Ok(b"SRS\x00\xff".to_vec()));
        Ok(())
    }

    #[test]
    fn dependency_redirect_checks_precede_follow_up_dns() {
        let base = reqwest::Url::parse("https://example.org/file?secret=1").unwrap();
        assert!(check_dependency_redirect(&base, "../next", false).is_ok());
        assert!(check_dependency_redirect(&base, "../next", true).is_err());
        for next in [
            "http://example.org",
            "//user:pass@example.org/",
            "/#fragment",
        ] {
            assert!(check_dependency_redirect(&base, next, false).is_err());
        }
    }

    #[tokio::test]
    async fn private_dependency_stops_on_oversized_headers_or_chunk_before_eof(
    ) -> std::io::Result<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        for response in [
            "Content-Length: 6\r\n\r\n",
            "Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n",
        ] {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/list", server.local_addr()?);
            let ranges = zephyr_core::config::FakeIpRanges::default();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let send = async {
                let (mut conn, _) = server.accept().await?;
                let mut request = [0; 2048];
                let _count = conn.read(&mut request).await?;
                conn.write_all(format!("HTTP/1.1 200 OK\r\n{response}").as_bytes())
                    .await?;
                // Keep the incomplete response open until the client decides.
                Ok::<_, std::io::Error>(conn)
            };
            let download = fetch_dependency(
                None,
                &url,
                DependencyRoute::Direct {
                    approved_private_url: Some(&url),
                },
                deadline,
                &ranges,
                5,
            );
            let (socket, result) =
                tokio::time::timeout_at(deadline, async { tokio::join!(send, download) }).await?;
            drop(socket?);
            assert_eq!(result, Err(DependencyError::SizeLimit));
        }
        Ok(())
    }

    #[tokio::test]
    async fn private_dependency_does_not_follow_or_accept_partial_responses() -> std::io::Result<()>
    {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        for (status, issue) in [
            ("302 Found\r\nLocation: /another", DependencyError::Policy),
            ("206 Partial Content", DependencyError::Response),
            (
                "200 OK\r\nContent-Range: bytes 0-0/5",
                DependencyError::Response,
            ),
        ] {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let url = format!("http://{}/allowed", server.local_addr()?);
            let ranges = zephyr_core::config::FakeIpRanges::default();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let receive = async {
                let (mut conn, _) = server.accept().await?;
                let mut request = [0; 2048];
                let _count = conn.read(&mut request).await?;
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 1\r\nConnection: close\r\n\r\na");
                conn.write_all(response.as_bytes()).await
            };
            let download = fetch_dependency(
                None,
                &url,
                DependencyRoute::Direct {
                    approved_private_url: Some(&url),
                },
                deadline,
                &ranges,
                u64::MAX,
            );
            let (sent, result) =
                tokio::time::timeout_at(deadline, async { tokio::join!(receive, download) })
                    .await?;
            sent?;
            assert_eq!(result, Err(issue));
        }
        Ok(())
    }

    #[test]
    fn test_format_host_port() {
        assert_eq!(format_host_port("example.com", 443), "example.com:443");
        assert_eq!(format_host_port("::1", 80), "[::1]:80");
        assert_eq!(format_host_port("[::1]", 80), "[::1]:80");
        assert_eq!(format_host_port("2001:db8::1", 443), "[2001:db8::1]:443");
        assert_eq!(format_host_port("[2001:db8::1]", 443), "[2001:db8::1]:443");
    }

    #[test]
    fn test_validate_url_basic_rejects_invalid_schemes() {
        assert!(validate_url_basic("ftp://example.com/file").is_err());
        assert!(validate_url_basic("file:///etc/passwd").is_err());
        assert!(validate_url_basic("javascript:alert(1)").is_err());
    }

    #[test]
    fn test_private_suffix_is_not_trusted_as_private_literal() {
        assert!(!is_literal_private_host("nas.local"));
        assert!(!is_literal_private_host("service.internal"));
        assert!(is_private_host("nas.local"));
        assert!(is_private_host("service.internal"));
    }

    #[test]
    fn test_proxy_destination_verdict_fake_ip_mode() {
        use super::super::subscription::MihomoDnsVerdict;
        use super::is_proxy_destination_public;

        // Core confirmed a real public address: allowed regardless of local DNS.
        assert!(is_proxy_destination_public(MihomoDnsVerdict::Public, false));

        // Fake-IP mode with a local public answer: allowed.
        assert!(is_proxy_destination_public(
            MihomoDnsVerdict::FakeIpOnly,
            true
        ));

        // Fake-IP mode with a fake-IP-only local answer: fail closed. No real
        // address was ever verified, and the core resolves the host itself when
        // proxying, so a private destination could be reached.
        assert!(!is_proxy_destination_public(
            MihomoDnsVerdict::FakeIpOnly,
            false
        ));

        // Core confirmed private: never allowed, even with public local DNS.
        assert!(!is_proxy_destination_public(
            MihomoDnsVerdict::Private,
            true
        ));

        // Core DNS failed/unavailable: local DNS alone cannot authorize proxying.
        assert!(!is_proxy_destination_public(
            MihomoDnsVerdict::UnavailableOrFailed,
            true
        ));
    }

    #[test]
    fn test_route_dependent_status_classification() {
        use super::is_route_dependent_status;

        // Route-dependent client errors remain eligible for proxy fallback.
        for status in [403, 407, 408, 429, 451] {
            assert!(is_route_dependent_status(status));
        }

        // Deterministic origin answers must short-circuit the fallback.
        for status in [400, 401, 404, 405, 410, 411, 413, 414, 415, 422] {
            assert!(!is_route_dependent_status(status));
        }
    }

    #[test]
    fn test_validate_url_basic_extracts_port() {
        match validate_url_basic("http://example.com") {
            Ok((host, port, _)) => {
                assert_eq!(host, "example.com");
                assert_eq!(port, 80);
            }
            Err(_) => unreachable!("http://example.com should be valid"),
        }

        match validate_url_basic("https://example.com") {
            Ok((host, port, _)) => {
                assert_eq!(host, "example.com");
                assert_eq!(port, 443);
            }
            Err(_) => unreachable!("https://example.com should be valid"),
        }

        match validate_url_basic("http://example.com:8080") {
            Ok((host, port, _)) => {
                assert_eq!(host, "example.com");
                assert_eq!(port, 8080);
            }
            Err(_) => unreachable!("http://example.com:8080 should be valid"),
        }
    }

    // -- Snapshot tests for host:port formatting ---------------------------

    #[test]
    fn snapshot_format_host_port_ipv4() {
        insta::assert_snapshot!(format_host_port("192.0.2.1", 443));
    }

    #[test]
    fn snapshot_format_host_port_ipv6_loopback() {
        insta::assert_snapshot!(format_host_port("::1", 80));
    }

    #[test]
    fn snapshot_format_host_port_ipv6_full() {
        insta::assert_snapshot!(format_host_port("2001:db8::1", 443));
    }

    #[test]
    fn test_is_ssrf_error_detection() {
        assert!(is_ssrf_error(
            "[SSRF_BLOCKED] Redirect to private host blocked: 127.0.0.1"
        ));
        assert!(is_ssrf_error(
            "SSRF protection: host 'attacker.com' resolved to private IP"
        ));
        assert!(is_ssrf_error("Redirect to private host blocked: localhost"));
        // Local DNS rejections are SSRF policy rejections too (fail closed).
        assert!(is_ssrf_error(
            "[LOCAL_DNS_SSRF] DNS resolved to private IP: evil.com -> 10.0.0.5"
        ));
        assert!(is_ssrf_error(
            "Direct DNS returned non-public address: host 'evil.com' resolved to private IP"
        ));
        assert!(!is_ssrf_error("connection refused"));
        assert!(!is_ssrf_error("timed out"));
    }

    #[test]
    fn test_redirect_limit_is_route_independent() {
        let chain = format!("error following redirect: {REDIRECT_LIMIT_MSG}");
        assert!(matches!(
            classify_send_error(&chain),
            DownloadError::RouteIndependent(_)
        ));
        assert!(matches!(
            classify_send_error("connection reset"),
            DownloadError::Transport(_)
        ));
    }

    #[test]
    fn test_download_error_display() {
        let err = DownloadError::Ssrf("blocked".to_owned());
        assert_eq!(err.to_string(), "blocked");
        let err = DownloadError::LocalDnsSsrf("dns sinkholed".to_owned());
        assert_eq!(err.to_string(), "dns sinkholed");
        let err = DownloadError::Transport("connection reset".to_owned());
        assert_eq!(err.to_string(), "connection reset");
        let err = DownloadError::RouteIndependent("too big".to_owned());
        assert_eq!(err.to_string(), "too big");
    }
}
