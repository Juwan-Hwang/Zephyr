pub(super) mod answers;
mod private;

use std::time::Duration;
use tauri::{AppHandle, Manager as _, State};

use super::fetch_util::fetch_url_content;
use zephyr_core::config::sanitizer::remove_dangerous_keys_internal_pub as remove_dangerous_keys;
use zephyr_core::config::subscription::{
    classify_sub_error, disposition_profile_stem, extract_name_from_rules, is_literal_private_host,
    is_private_ip, parse_content_disposition_filename, parse_json_clash_config,
    quote_short_id_values, redact_url_in_string, select_global_candidate,
    try_decode_base64_content, validate_subscription_name, validate_subscription_url_basic,
};

use super::core_process::ensure_app_storage;
use super::crypto::{lock_metadata, require_persistent_machine_key, write_profile_file};
use super::{CoreState, MAX_RESPONSE_SIZE};
#[allow(unused_imports)]
use crate::emit_warn;
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
use crate::kernel::control::ClashApi;
use crate::kernel::{
    control::{DispatchError, Writer},
    state::RunRef,
};
use zephyr_kernel::{control::GlobalRoute, mihomo::Choices, ClashDialect, ClashRequest};

/// Exercise the production merge with two local response bodies. No request
/// can leave the test process, even if the request policy regresses.
#[cfg(all(test, target_os = "linux"))]
pub(crate) async fn federated_answers(
    primary: String,
    secondary: String,
    expected_added: usize,
) -> Result<String, String> {
    use zephyr_kernel::{subscription::FetchPlan, KernelSelection};
    let plan = FetchPlan::new(
        Some("test-primary".into()),
        super::FetchAs::Auto,
        KernelSelection::MIHOMO,
        None,
        true,
        || None,
    );
    let mut pending = [primary, secondary].into_iter().enumerate();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let saved = answers::fetch(&plan, deadline, |agent, until| {
        let (index, body) = pending.next().expect("unexpected subscription request");
        if index == 0 {
            assert_eq!(agent, Some("test-primary"));
            assert_eq!(until, deadline);
        } else {
            assert!(agent.is_some_and(|ua| ua.starts_with("SFM (")));
            assert!(until < deadline);
        }
        std::future::ready(Ok((
            body.into_bytes(),
            index.to_string(),
            String::new(),
            None,
        )))
    })
    .await?;
    assert!(pending.next().is_none());
    assert_eq!(saved.info, "0");
    let report = saved.report.ok_or("missing subscription report")?;
    assert_eq!(report.warning, None);
    assert_eq!((report.added, report.variants), (expected_added, 0));
    Ok(saved.content)
}

fn build_http_client_with_proxy(
    user_agent: Option<&str>,
    resolve_pin: Option<&(String, std::net::SocketAddr)>,
    proxy_url: Option<String>,
    allowed_private_host: Option<&str>,
    connect_timeout: Duration,
    timeout: Duration,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> Result<reqwest::Client, String> {
    let mut client_builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(connect_timeout)
        .redirect(super::fetch_util::safe_redirect_policy(
            allowed_private_host.map(str::to_owned),
            fake_ip_ranges.clone(),
        ))
        .no_proxy();

    if proxy_url.is_none() {
        client_builder =
            client_builder.dns_resolver(std::sync::Arc::new(super::fetch_util::SafeDnsResolver {
                allowed_private_host: allowed_private_host.map(str::to_owned),
                fake_ip_ranges: fake_ip_ranges.clone(),
            }));
    } else {
        // Disable automatic redirects on proxied clients to enforce hop-by-hop destination validation
        client_builder = client_builder.redirect(reqwest::redirect::Policy::none());
    }

    if let Some(proxy_url_inner) = proxy_url {
        let proxy = reqwest::Proxy::all(proxy_url_inner)
            .map_err(|e| format!("Failed to create proxy: {e}"))?;
        client_builder = client_builder.proxy(proxy);
    }

    if let Some((host, addr)) = resolve_pin {
        client_builder = client_builder.resolve(host, *addr);
    }

    client_builder = client_builder.default_headers(subscription_headers(user_agent)?);
    client_builder.build().map_err(|e| e.to_string())
}

fn subscription_headers(user_agent: Option<&str>) -> Result<reqwest::header::HeaderMap, String> {
    use reqwest::header::{
        HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CACHE_CONTROL, USER_AGENT,
    };
    // Determine User-Agent: use provided UA if valid, or default to Zephyr.
    // Trim and validate once: the guard used to call `trim()` three times
    // and hide the fallback condition.
    let trimmed_ua = user_agent.map(str::trim).filter(|s| !s.is_empty());
    let ua_to_use = match trimmed_ua {
        Some(ua) if zephyr_core::config::subscription::validate_user_agent(ua).is_ok() => {
            ua.to_owned()
        }
        _ => {
            // A saved UA that no longer passes validation (e.g. over the
            // 512-byte cap) used to be sent as-is; it is now replaced, so
            // say so instead of silently swapping in the default on every
            // download.
            if trimmed_ua.is_some() {
                crate::emit_warn!(
                    Subscription,
                    SUB_UA_INVALID,
                    "Saved User-Agent failed validation, using default Zephyr User-Agent"
                );
            }
            // Default Zephyr User-Agent with version
            let version = env!("CARGO_PKG_VERSION");
            format!("Zephyr/{version}")
        }
    };

    let mut headers = HeaderMap::new();
    if ua_to_use.contains("Shadowrocket") {
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static(
                "Shadowrocket/3082 CFNetwork/3826.600.41 Darwin/24.6.0 iPhone11,6",
            ),
        );
        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        headers.insert(
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("zh-CN,zh-Hans;q=0.9"),
        );
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    } else {
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&ua_to_use).map_err(|_e| "Invalid user agent")?,
        );
        headers.insert(ACCEPT, HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.9"));
    }
    Ok(headers)
}

async fn read_response_body(resp: reqwest::Response) -> Result<Vec<u8>, String> {
    if let Some(content_length) = resp.content_length() {
        if usize::try_from(content_length).unwrap_or(0) > MAX_RESPONSE_SIZE {
            return Err(format!(
                "Response too large: {content_length} bytes (max {MAX_RESPONSE_SIZE} bytes)"
            ));
        }
    }

    use futures_util::StreamExt as _;
    let capacity = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .unwrap_or(0)
        .min(MAX_RESPONSE_SIZE);
    let mut bytes = Vec::with_capacity(capacity);
    let mut stream = resp.bytes_stream();
    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result.map_err(|e| format!("Failed to read chunk: {e}"))?;
        if bytes.len() + chunk.len() > MAX_RESPONSE_SIZE {
            return Err(format!(
                "Response exceeded size limit of {MAX_RESPONSE_SIZE} bytes"
            ));
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(bytes)
}

/// Resolve the subscription URL: use the provided URL if given, otherwise look up from metadata.
fn resolve_url_from_metadata(
    app: &AppHandle,
    name: &str,
    provided_url: Option<String>,
) -> Result<String, String> {
    if let Some(url) = provided_url {
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return Err("URL must not be empty".to_owned());
        }
        return Ok(trimmed.to_owned());
    }

    // Reuse the existing, sanitized logic from config_manager
    super::config_manager::get_config_url(app, name)
}

/// Check whether the mihomo core is currently active.
///
/// In normal mode, `process` is `Some`. In macOS TUN mode, the core is started externally
/// Helper to determine if the core is currently running without holding the `CoreState` lock
/// during blocking OS process inspections on macOS TUN mode.
pub(crate) fn is_core_running(app: &AppHandle) -> bool {
    let (started, has_process, has_port) = {
        let state = app.state::<CoreState>();
        let guard = state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            guard.started_at().is_some(),
            guard.process().is_some(),
            guard.last_port().is_some(),
        )
    };
    core_running_from(started, has_process, has_port)
}

/// Running verdict from one `CoreState` snapshot. Callers that also read
/// other fields take them under the same lock and pass the flags here, so the
/// verdict and those fields describe the same core instance.
// Not `const`: the macOS branch calls the non-const TUN-mode check.
#[allow(clippy::missing_const_for_fn)]
pub(crate) fn core_running_from(started: bool, has_process: bool, has_port: bool) -> bool {
    if !started {
        return false;
    }
    if has_process {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        has_port && super::tun_manager::is_tun_mode()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = has_port;
        false
    }
}

/// A controller can only be used by the generation which supplied its
/// authenticated delivery. A privileged launch has no ordinary Child.
struct CoreController {
    app: AppHandle,
    run: RunRef,
    text: std::sync::Arc<crate::kernel::state::AcceptedText>,
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    client: reqwest::Client,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    peer: crate::kernel::supervisor::PrimaryPeer,
    port: u16,
    secret: String,
    #[cfg(target_os = "macos")]
    privileged: Option<crate::kernel::supervisor::OwnedPid>,
}

impl CoreController {
    fn current(&self) -> bool {
        let state = self.app.state::<CoreState>();
        state.0.lock().is_ok_and(|core| {
            if core.run_ref() != Some(self.run)
                || core.runtime_reload_unconfirmed()
                || core.started_at().is_none()
                || core.instance_revision() != self.run.instance
                || core.last_port() != Some(self.port)
                || core.last_secret() != self.secret
                || core.extension_session().is_some()
            {
                return false;
            }
            #[cfg(target_os = "macos")]
            if let Some(owner) = self.privileged {
                return core.process().is_none()
                    && super::tun_manager::is_tun_mode()
                    && core.privileged_owner() == Some(owner);
            }
            core.process()
                .is_some_and(|child| child.bundled_current(self.run))
        })
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    async fn send(
        &self,
        request: &ClashRequest,
        timeout: Duration,
    ) -> Result<reqwest::Response, GroupSwitchFailure> {
        use crate::kernel::control::ready::interactive;
        let (status, bytes) = Box::pin(interactive(
            &self.peer,
            self.port,
            &self.secret,
            request,
            MAX_RESPONSE_SIZE,
            tokio::time::Instant::now() + timeout,
            || self.current(),
        ))
        .await
        .map_err(|failure| match failure {
            DispatchError::Unsent => GroupSwitchFailure::NotApplied,
            DispatchError::Unconfirmed => GroupSwitchFailure::Unconfirmed,
        })?;
        // Reuse the status and body parsers without opening another socket.
        let response = hyper::Response::builder()
            .status(status)
            .body(bytes)
            .map_err(|_response| GroupSwitchFailure::Unconfirmed)?;
        Ok(response.into())
    }

    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    async fn send(
        &self,
        request: &ClashRequest,
        timeout: Duration,
    ) -> Result<reqwest::Response, GroupSwitchFailure> {
        if !self.current() {
            return Err(GroupSwitchFailure::NotApplied);
        }
        let response = ClashApi::new(self.port, &self.secret)
            .request(&self.client, request)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() || error.is_builder() {
                    GroupSwitchFailure::NotApplied
                } else {
                    GroupSwitchFailure::Unconfirmed
                }
            })?;
        self.current()
            .then_some(response)
            .ok_or(GroupSwitchFailure::Unconfirmed)
    }
}

fn mihomo_base_api(app: &AppHandle) -> Option<CoreController> {
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(1))
        .build()
        .ok()?;
    let state = app.state::<CoreState>();
    let core = state.0.lock().ok()?;
    let run = core.run_ref()?;
    if core.kernel() != zephyr_kernel::KernelKind::Mihomo || core.last_secret().is_empty() {
        return None;
    }
    // An automatic download must not temporarily change the mode or
    // selection on which the paired delivery and its UDP rejection depend.
    #[cfg(target_os = "linux")]
    if core
        .process()
        .is_some_and(crate::kernel::supervisor::ManagedChild::federated)
    {
        return None;
    }
    let controller = CoreController {
        app: app.clone(),
        run,
        text: std::sync::Arc::clone(&core.applied().filter(|a| a.run == run)?.text),
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        client,
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        peer: match core.process() {
            Some(child) => child.primary_peer(run),
            #[cfg(target_os = "macos")]
            None => {
                crate::kernel::supervisor::PrimaryPeer::privileged(run, core.privileged_owner()?)
            }
            #[cfg(not(target_os = "macos"))]
            None => return None,
        },
        port: core.last_port().filter(|port| *port != 0)?,
        secret: core.last_secret().to_owned(),
        #[cfg(target_os = "macos")]
        privileged: core.privileged_owner(),
    };
    drop(core);
    controller.current().then_some(controller)
}

/// 获取 mihomo 当前的代理模式（rule / global / direct）。
/// 失败时返回 None，调用方可据此跳过 global 回退。
async fn get_mihomo_mode(app: &AppHandle) -> Option<String> {
    let controller = mihomo_base_api(app)?;
    mode_at(&controller).await
}

async fn mode_at(controller: &CoreController) -> Option<String> {
    let resp = controller
        .send(&ClashRequest::get_configs(), Duration::from_secs(1))
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    ClashDialect::Mihomo
        .config_mode(&body)
        .map(std::borrow::ToOwned::to_owned)
}

const fn canonicalize_mode(mode: &str) -> Option<&'static str> {
    if mode.eq_ignore_ascii_case("rule") {
        Some("rule")
    } else if mode.eq_ignore_ascii_case("global") {
        Some("global")
    } else if mode.eq_ignore_ascii_case("direct") {
        Some("direct")
    } else {
        None
    }
}

/// 通过 mihomo API 切换代理模式。失败时返回 None。
async fn set_mihomo_mode(controller: &CoreController, mode: &str) -> Option<()> {
    let canonical = canonicalize_mode(mode)?;
    let resp = controller
        .send(&ClashRequest::patch_mode(canonical), Duration::from_secs(1))
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    (mode_at(controller).await.as_deref() == Some(canonical)).then_some(())
}

async fn global_sample(controller: &CoreController) -> Option<(Vec<u8>, Choices)> {
    let proxies = routing_sample(controller, &ClashRequest::proxies()).await?;
    let providers = routing_sample(controller, &ClashRequest::proxy_providers()).await?;
    let text = std::sync::Arc::clone(&controller.text);
    tokio::task::spawn_blocking(move || {
        let choices = Choices::read(text.delivered(), &proxies, &providers)?;
        Some((proxies, choices))
    })
    .await
    .ok()?
}

async fn routing_sample(controller: &CoreController, request: &ClashRequest) -> Option<Vec<u8>> {
    let mut response = controller
        .send(request, Duration::from_secs(1))
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().checked_add(chunk.len())? > MAX_RESPONSE_SIZE {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

/// Why a proxy group switch did not go through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupSwitchFailure {
    /// 404 / 400: the group is gone or the node is not one of its members.
    Missing,
    /// Never reached the core (none runs, or the connection failed) or the
    /// core answered with an error: nothing changed.
    NotApplied,
    /// Sent, but no answer came back (a timeout, a lost reply): the core may
    /// have switched.
    Unconfirmed,
}

async fn set_mihomo_proxy_group_at(
    controller: &CoreController,
    group: &str,
    name: &str,
) -> Result<(), GroupSwitchFailure> {
    let resp = controller
        .send(&ClashRequest::select(group, name), Duration::from_secs(1))
        .await?;
    group_switch_status_outcome(resp.status())
}

/// What the core's answer to a proxy group switch says.
fn group_switch_status_outcome(status: reqwest::StatusCode) -> Result<(), GroupSwitchFailure> {
    if status.is_success() {
        Ok(())
    } else if matches!(
        status,
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::BAD_REQUEST
    ) {
        // 404: group missing; 400: selector rejected the node (not a member)
        Err(GroupSwitchFailure::Missing)
    } else {
        Err(GroupSwitchFailure::NotApplied)
    }
}

/// Start of the error a GLOBAL switch returns when it was sent but no answer
/// came back. The frontend matches it (`GLOBAL_SWITCH_UNCONFIRMED` in api.js)
/// to treat the switch as maybe taken: keep the two in step.
pub(crate) const GLOBAL_SWITCH_UNCONFIRMED: &str = "Failed to switch GLOBAL proxy group";

/// 查询指定策略组当前的活动选中项（now）。
async fn get_mihomo_proxy_group_at(controller: &CoreController, group: &str) -> Option<String> {
    let resp = controller
        .send(&ClashRequest::proxy(group), Duration::from_secs(1))
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    ClashDialect::Mihomo.proxy_now(&body).map(str::to_owned)
}

/// Verdict from querying Mihomo's `/dns/query` endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MihomoDnsVerdict {
    /// Confirmed private address (SSRF risk).
    Private,
    /// Positively confirmed real public address.
    Public,
    /// Returned valid address records, but only synthetic fake-IP addresses (e.g. 198.18.0.0/15).
    FakeIpOnly,
    /// Core is stopped, query failed/timed out, or returned no address records.
    UnavailableOrFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DnsAnswerVerdict {
    Private,
    Public,
    FakeIpOnly,
    Empty,
}

fn mihomo_dns_classify_answer(
    json: &serde_json::Value,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> DnsAnswerVerdict {
    let Some(answers) = json.get("Answer").and_then(|a| a.as_array()) else {
        return DnsAnswerVerdict::Empty;
    };
    let mut saw_real_public = false;
    let mut saw_fake_ip = false;

    for answer in answers {
        let record_type = answer.get("type");
        let is_address_record = match record_type {
            Some(serde_json::Value::Number(value)) => {
                matches!(value.as_u64(), Some(1 | 28))
            }
            Some(serde_json::Value::String(value)) => {
                value.eq_ignore_ascii_case("A") || value.eq_ignore_ascii_case("AAAA")
            }
            _ => continue,
        };
        if !is_address_record {
            continue;
        }
        let Some(data) = answer.get("data").and_then(|d| d.as_str()) else {
            continue;
        };
        let Ok(ip) = data.parse::<std::net::IpAddr>() else {
            continue;
        };
        if fake_ip_ranges.contains(ip) {
            saw_fake_ip = true;
            continue;
        }
        if is_private_ip(ip) {
            return DnsAnswerVerdict::Private;
        }
        saw_real_public = true;
    }

    if saw_real_public {
        DnsAnswerVerdict::Public
    } else if saw_fake_ip {
        DnsAnswerVerdict::FakeIpOnly
    } else {
        DnsAnswerVerdict::Empty
    }
}

#[derive(Debug)]
enum MihomoDnsQuery {
    Success(serde_json::Value),
    Unavailable,
    Failed,
}

async fn query_mihomo_dns_type(
    controller: &CoreController,
    host: &str,
    qtype: &str,
    timeout_dur: Duration,
) -> MihomoDnsQuery {
    let resp = match controller
        .send(&ClashRequest::dns_query(host, qtype), timeout_dur)
        .await
    {
        Ok(r) => r,
        Err(_) => return MihomoDnsQuery::Failed,
    };
    // Only a 4xx means the core does not serve this query type (e.g. IPv6
    // disabled), which the caller tolerates. Any other non-2xx status leaves the
    // address family unverified and must fail closed like a transport error.
    if resp.status().is_client_error() {
        return MihomoDnsQuery::Unavailable;
    }
    if !resp.status().is_success() {
        return MihomoDnsQuery::Failed;
    }
    // A 2xx body that is not JSON leaves this family unverified: only an
    // explicit 4xx means "not served", so a garbled answer must fail closed.
    resp.json::<serde_json::Value>()
        .await
        .map_or(MihomoDnsQuery::Failed, MihomoDnsQuery::Success)
}

/// 查询 Mihomo DNS 解析接口（同时检查 A 与 AAAA 记录），分类解析结果：
/// - `MihomoDnsVerdict::Private`: 确认为私网地址（判定为 SSRF 风险）
/// - `MihomoDnsVerdict::Public`: 确认为真实公网地址
/// - `MihomoDnsVerdict::FakeIpOnly`: 仅包含 fake-IP 地址（核心运行在合成 Fake-IP 模式下）
/// - `MihomoDnsVerdict::UnavailableOrFailed`: 核心未运行、请求超时/失败、或未返回地址记录
pub(crate) async fn check_mihomo_dns_is_private(
    app: &AppHandle,
    host: &str,
    timeout_dur: Duration,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> MihomoDnsVerdict {
    let clean_host = host.trim_matches(['[', ']'].as_slice());
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        if fake_ip_ranges.contains(ip) {
            return MihomoDnsVerdict::FakeIpOnly;
        }
        if is_private_ip(ip) {
            return MihomoDnsVerdict::Private;
        }
        return MihomoDnsVerdict::Public;
    }

    let Some(controller) = mihomo_base_api(app) else {
        return MihomoDnsVerdict::UnavailableOrFailed;
    };
    let (res_a, res_aaaa) = tokio::join!(
        query_mihomo_dns_type(&controller, host, "A", timeout_dur),
        query_mihomo_dns_type(&controller, host, "AAAA", timeout_dur)
    );

    let ans_a = match &res_a {
        MihomoDnsQuery::Success(v) => Some(mihomo_dns_classify_answer(v, fake_ip_ranges)),
        MihomoDnsQuery::Unavailable | MihomoDnsQuery::Failed => None,
    };
    let ans_aaaa = match &res_aaaa {
        MihomoDnsQuery::Success(v) => Some(mihomo_dns_classify_answer(v, fake_ip_ranges)),
        MihomoDnsQuery::Unavailable | MihomoDnsQuery::Failed => None,
    };

    if ans_a == Some(DnsAnswerVerdict::Private) || ans_aaaa == Some(DnsAnswerVerdict::Private) {
        return MihomoDnsVerdict::Private;
    }

    // Transport failures mean safety cannot be verified (remain unverified)
    if matches!(res_a, MihomoDnsQuery::Failed) || matches!(res_aaaa, MihomoDnsQuery::Failed) {
        return MihomoDnsVerdict::UnavailableOrFailed;
    }

    // A confirmed public address is accepted if the other query either confirmed public
    // or returned an unavailable/unsupported response (e.g. disabled IPv6 resolver operation)
    if ans_a == Some(DnsAnswerVerdict::Public)
        && matches!(
            res_aaaa,
            MihomoDnsQuery::Unavailable | MihomoDnsQuery::Success(_)
        )
    {
        return MihomoDnsVerdict::Public;
    }
    if ans_aaaa == Some(DnsAnswerVerdict::Public)
        && matches!(
            res_a,
            MihomoDnsQuery::Unavailable | MihomoDnsQuery::Success(_)
        )
    {
        return MihomoDnsVerdict::Public;
    }

    // If queries succeeded (or one was unavailable like AAAA) and at least one produced FakeIpOnly
    if (ans_a == Some(DnsAnswerVerdict::FakeIpOnly)
        || ans_aaaa == Some(DnsAnswerVerdict::FakeIpOnly))
        && matches!(
            res_a,
            MihomoDnsQuery::Success(_) | MihomoDnsQuery::Unavailable
        )
        && matches!(
            res_aaaa,
            MihomoDnsQuery::Success(_) | MihomoDnsQuery::Unavailable
        )
    {
        return MihomoDnsVerdict::FakeIpOnly;
    }

    MihomoDnsVerdict::UnavailableOrFailed
}

/// 全局互斥锁，确保并发的订阅下载任务在尝试临时切换 Mihomo global 模式时不发生竞态。
static GLOBAL_MODE_LOCK: std::sync::LazyLock<std::sync::Arc<tokio::sync::Mutex<()>>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Mutex::new(())));

// Only the subscription fallback needs to yield to active normal downloads.
// Neither user intent nor lifecycle operations wait for network I/O.
static NORMAL_DOWNLOADS: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Poll the controller and the entire response under the same read lease.
/// Cancelling the last shared waiter drops the transfer and its lease.
pub(crate) async fn with_normal_download<T>(
    marker: Option<std::path::PathBuf>,
    transfer: impl std::future::Future<Output = T> + Send,
) -> Result<T, String> {
    let mode = lock_mode_for_marker(marker).await?;
    let lease = NORMAL_DOWNLOADS
        .try_read()
        .map_err(|_e| "Proxy route is changing".to_owned())?;
    drop(mode);
    let result = transfer.await;
    drop(lease);
    Ok(result)
}

#[derive(Debug)]
pub(crate) enum ModeLockError {
    Busy(&'static str),
    Unverified(String),
}

impl From<ModeLockError> for String {
    fn from(issue: ModeLockError) -> Self {
        match issue {
            ModeLockError::Busy(message) => message.to_owned(),
            ModeLockError::Unverified(message) => message,
        }
    }
}

/// Keep a full runtime overlay ordered with user and temporary mode changes.
pub(crate) async fn lock_mode_for_overlay(
    app: &AppHandle,
) -> Result<tokio::sync::OwnedMutexGuard<()>, ModeLockError> {
    lock_mode_for_marker(global_mode_restore_path(app)).await
}

async fn lock_mode_for_marker(
    path: Option<std::path::PathBuf>,
) -> Result<tokio::sync::OwnedMutexGuard<()>, ModeLockError> {
    let guard = tokio::time::timeout(
        Duration::from_millis(1500),
        GLOBAL_MODE_LOCK.clone().lock_owned(),
    )
    .await
    .map_err(|_elapsed| ModeLockError::Busy("Proxy mode is changing; retry the runtime update"))?;
    // Temporary downloads release the mode lock while streaming. A full
    // reload would reset their selected route, so wait for their restore.
    if GLOBAL_FALLBACK_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(ModeLockError::Busy(
            "Subscription fallback is active; retry the runtime update",
        ));
    }
    let marker = path.ok_or_else(|| {
        ModeLockError::Unverified("Cannot determine subscription mode restoration state".to_owned())
    })?;
    tokio::task::spawn_blocking(move || {
        // Keep mode ownership even if the awaiting overlay is cancelled.
        let marker_guard = lock_marker_io();
        require_absent_restore_markers(&marker).map_err(ModeLockError::Unverified)?;
        drop(marker_guard);
        Ok(guard)
    })
    .await
    .map_err(|error| {
        ModeLockError::Unverified(format!("Subscription restoration check failed: {error}"))
    })?
}

#[allow(clippy::filetype_is_file)] // Only regular readable files may prove neutralization.
fn require_absent_restore_markers(path: &std::path::Path) -> Result<(), String> {
    for candidate in [path.to_path_buf(), restore_marker_tmp_path(path)] {
        match std::fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(metadata) => {
                if metadata.is_file() {
                    let content = std::fs::read_to_string(&candidate).map_err(|error| {
                        format!("Cannot read subscription mode restoration state: {error}")
                    })?;
                    // A completed restoration can blank a marker when unlink
                    // fails. Still inspect the temporary marker before admission.
                    if content.trim().is_empty() {
                        continue;
                    }
                }
                return Err(
                    "Subscription mode restoration is pending; retry the runtime update".to_owned(),
                );
            }
            Err(error) => {
                return Err(format!(
                    "Cannot inspect subscription mode restoration state: {error}"
                ));
            }
        }
    }
    Ok(())
}

/// Set while a global-mode fallback is in progress (switches done, download
/// running, restore pending).
///
/// The mode lock is released during the fallback download so user switches do
/// not block; this flag keeps the mutual exclusion a single in-flight fallback
/// needs.
static GLOBAL_FALLBACK_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

static USER_MODE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static USER_NODE_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Identifier of the current process instance.
///
/// In-memory generation counters reset when the app restarts, so a restore
/// marker must record which process wrote it: only a marker from the *current*
/// process can meaningfully compare generation counters. Markers left by a
/// previous instance rely on live-state comparisons instead.
fn process_instance_id() -> u64 {
    static PROCESS_INSTANCE_ID: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(0))
            .unwrap_or(0);
        nanos ^ (u64::from(std::process::id()) << 32)
    });
    *PROCESS_INSTANCE_ID
}

/// 记录用户主动切换模式的计数器，用于防止回退逻辑在恢复时覆盖用户在下载期间的主动选择。
pub fn notify_user_mode_changed() {
    USER_MODE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// 记录用户主动切换 GLOBAL 节点的计数器，用于防止回退逻辑在恢复时覆盖用户在下载期间的主动选择。
pub fn notify_user_node_changed() {
    USER_NODE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Unlike an overlay, user intent is admitted while a temporary fallback is
/// downloading. Its generation bump prevents restoration over this choice.
pub(crate) async fn lock_mode_for_user() -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    tokio::time::timeout(
        Duration::from_millis(1500),
        GLOBAL_MODE_LOCK.clone().lock_owned(),
    )
    .await
    .map_err(|_timeout| "Subscription update in progress, please try again".to_owned())
}

/// Called under the lifecycle and configuration guards in `write_bundled`.
/// Use one controller for both requests and recheck the run after the GET.
pub(crate) fn user_switch_global_node(controller: &Writer<'_>, name: &str) -> Result<bool, String> {
    use crate::kernel::commands::STALE_WRITE;
    let already_current = controller
        .send(&ClashRequest::proxy("GLOBAL"), Duration::from_millis(250))
        .ok()
        .filter(|(status, _)| status.is_success())
        .and_then(|(_, bytes)| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|body| ClashDialect::Mihomo.proxy_now(&body) == Some(name));
    if !controller.current() {
        return Err(STALE_WRITE.to_owned());
    }
    let outcome = match controller.send(
        &ClashRequest::select("GLOBAL", name),
        Duration::from_secs(1),
    ) {
        Ok((status, _)) => group_switch_status_outcome(status),
        Err(DispatchError::Unsent) => Err(GroupSwitchFailure::NotApplied),
        Err(DispatchError::Unconfirmed) => Err(GroupSwitchFailure::Unconfirmed),
    };
    match outcome {
        Ok(()) => {
            notify_user_node_changed();
            Ok(already_current)
        }
        Err(GroupSwitchFailure::Missing) => {
            Err("GLOBAL proxy group no longer contains the selected node".to_owned())
        }
        Err(GroupSwitchFailure::NotApplied) => {
            Err("The core did not switch the GLOBAL proxy group".to_owned())
        }
        Err(GroupSwitchFailure::Unconfirmed) => {
            notify_user_node_changed();
            Err(format!(
                "{GLOBAL_SWITCH_UNCONFIRMED} (no answer from the core)"
            ))
        }
    }
}

/// Revert to the original profile of the run shown in the UI. Never read
/// a newer draft or a preference-injected copy. The write checks the same
/// generation again under all three guards after parsing.
pub(crate) async fn profile_default_mode(
    app: &AppHandle,
    expected: &crate::kernel::commands::ExpectedRun,
) -> Result<String, String> {
    use crate::kernel::commands::STALE_WRITE;
    let accepted = {
        let state = app.state::<CoreState>();
        let core = state.0.lock().map_err(|_lock| STALE_WRITE)?;
        expected.bundled(&core).ok_or(STALE_WRITE)?;
        core.profile_input().ok_or(STALE_WRITE)?
    };
    tokio::task::spawn_blocking(move || {
        let profile = accepted.profile.as_ref()?;
        zephyr_kernel::mihomo::profile_mode(&profile.original)
    })
    .await
    .map_err(|_join| STALE_WRITE)?
    .map(|mode| mode.as_str().to_owned())
    .ok_or_else(|| "Cannot determine the active profile's default mode".to_owned())
}

/// Persist only after the controller for this run has reported the requested
/// mode. A concurrent subscription restore observes the generation bump even
/// if a reply was lost. The caller retains all three lifecycle guards.
pub(crate) fn user_switch_mode(
    app: &AppHandle,
    controller: &Writer<'_>,
    mode: &str,
    selection: Option<crate::kernel::control::ModeRoute<'_>>,
    clear_preference: bool,
) -> Result<(), String> {
    use crate::kernel::commands::STALE_WRITE;
    const UNKNOWN: &str = "Mode switch outcome is unconfirmed";
    if !matches!(mode, "rule" | "global" | "direct") {
        return Err("Invalid proxy mode".to_owned());
    }
    if !controller.current() {
        return Err(STALE_WRITE.to_owned());
    }
    if let Some(route) = selection {
        let text = {
            let core = app.state::<CoreState>();
            let guard = core.0.lock().map_err(|_lock| STALE_WRITE)?;
            let applied = guard
                .applied()
                .filter(|a| Some(a.run) == guard.run_ref())
                .ok_or(STALE_WRITE)?;
            let accepted = std::sync::Arc::clone(&applied.text);
            drop(guard);
            accepted
        };
        controller.prepare_selection(text.delivered(), route, notify_user_node_changed)?;
        if !controller.current() {
            return Err(STALE_WRITE.to_owned());
        }
    }
    match controller.send(&ClashRequest::patch_mode(mode), Duration::from_secs(1)) {
        Ok((status, _)) if status.is_success() => notify_user_mode_changed(),
        Err(DispatchError::Unconfirmed) => {
            notify_user_mode_changed();
            return Err(UNKNOWN.to_owned());
        }
        _ => return Err("Failed to switch proxy mode".to_owned()),
    }
    let confirmed = controller
        .send(&ClashRequest::get_configs(), Duration::from_secs(1))
        .ok()
        .filter(|(status, _)| status.is_success())
        .and_then(|(_, bytes)| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|body| ClashDialect::Mihomo.config_mode(&body) == Some(mode));
    if !confirmed || !controller.current() {
        return Err(UNKNOWN.to_owned());
    }
    persist_mode_setting(app, (!clear_preference).then_some(mode))
}

/// Persist a user-initiated mode change into `SettingsState` + `settings.json`.
///
/// The disk write happens while the settings lock is held so a concurrent
/// `save_settings` snapshot cannot land a stale mode after this one.
///
/// Returns an error when the change could not be persisted, so the caller can
/// report it instead of presenting a switch that is lost on the next start. The
/// live core is already switched at that point, hence the wording.
fn persist_mode_setting(app: &AppHandle, mode: Option<&str>) -> Result<(), String> {
    let state = app.state::<crate::SettingsState>();
    let snapshot = match state.0.lock() {
        Ok(mut guard) => {
            // Persist a copy and publish only after the write succeeds, the same
            // order `save_settings` / `patch_settings` use. Assigning first would
            // leave memory holding a mode that `settings.json` does not: the
            // live core has already been switched, and every later read and
            // full-snapshot save would then carry a value the disk never got.
            let mut next = guard.clone();
            next.mode = mode.map(str::to_owned);
            // persist_settings performs plain file I/O and takes no locks.
            #[allow(clippy::significant_drop_tightening)]
            {
                if let Err(e) = crate::persist_settings(app, &next) {
                    crate::emit_warn!(
                        Config,
                        CONFIG_PERSIST_FAILED,
                        "Failed to persist mode setting after user mode switch: {e}"
                    );
                    return Err(format!(
                        "Mode applied to the running core but could not be saved: {e}"
                    ));
                }
            }
            *guard = next.clone();
            next
        }
        Err(e) => {
            crate::emit_warn!(
                Config,
                CONFIG_PERSIST_FAILED,
                "Failed to lock settings after user mode switch: {e}"
            );
            return Err(format!(
                "Mode applied to the running core but could not be saved: {e}"
            ));
        }
    };
    drop(snapshot);
    Ok(())
}

/// 执行单项 Mihomo 状态恢复的重试逻辑。
/// 返回 (是否成功, 是否因时间不足且未尝试而 defer 给 drop guard)。
async fn retry_restore_step<F, Fut>(
    deadline: Option<std::time::Instant>,
    mut action: F,
) -> (bool, bool)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<()>>,
{
    let mut ok = false;
    let mut deferred = false;
    for attempt in 0..2 {
        let call_timeout = if let Some(dl) = deadline {
            let rem = dl.saturating_duration_since(std::time::Instant::now());
            if rem < Duration::from_millis(300) {
                if attempt == 0 {
                    deferred = true;
                }
                break;
            }
            Duration::from_millis(1000).min(rem)
        } else {
            Duration::from_millis(1000)
        };

        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        if tokio::time::timeout(call_timeout, action())
            .await
            .ok()
            .flatten()
            .is_some()
        {
            ok = true;
            break;
        }
    }
    (ok, deferred)
}

/// Captured under the mode lock before the first marker. A successful mode
/// restore or user adoption clears a pending step, never its dispatch history.
#[derive(Clone, Copy)]
struct RestoreOrigin {
    run: RunRef,
    mode_generation: Option<u64>,
    node_generation: Option<u64>,
    mode_switched: bool,
}

impl RestoreOrigin {
    fn capture(run: RunRef) -> Self {
        Self {
            run,
            mode_generation: Some(USER_MODE_GENERATION.load(std::sync::atomic::Ordering::SeqCst)),
            node_generation: Some(USER_NODE_GENERATION.load(std::sync::atomic::Ordering::SeqCst)),
            mode_switched: false,
        }
    }

    fn discard_superseded(
        self,
        current: Self,
        mode: &mut Option<String>,
        selection: &mut Option<String>,
    ) -> bool {
        let mut changed = false;
        if self.mode_generation != current.mode_generation {
            changed |= mode.take().is_some();
        }
        if self.node_generation != current.node_generation {
            changed |= selection.take().is_some();
        }
        changed
    }
}

/// 恢复 Mihomo 的原模式和原 GLOBAL 策略组选择。
/// 支持在 inline 流程中受 deadline 约束，若时间耗尽则提前退出，由 `ModeRestoreGuard` 的 `Drop` 实现接管在后台异步完成。
#[allow(clippy::cognitive_complexity, clippy::too_many_arguments)]
async fn restore_core_state(
    app: &AppHandle,
    orig_global_now: &mut Option<String>,
    orig_mode: &mut Option<String>,
    candidate_node: Option<&str>,
    deadline: Option<std::time::Instant>,
    on_drop: bool,
    origin: RestoreOrigin,
) {
    if !app
        .state::<CoreState>()
        .0
        .lock()
        .is_ok_and(|core| core.run_ref() == Some(origin.run))
    {
        return;
    }
    // Both decisions precede any marker rewrite or await. In particular,
    // adopting the temporary route can change both generations without a PUT.
    if origin.discard_superseded(
        RestoreOrigin::capture(origin.run),
        orig_mode,
        orig_global_now,
    ) {
        if let Err(error) = write_global_mode_restore_marker(
            app,
            origin,
            orig_mode.as_deref(),
            orig_global_now.as_deref(),
            candidate_node,
            orig_global_now.is_some(),
        ) {
            crate::emit_warn!(
                Core,
                CORE_MODE_RESTORE_FAILED,
                "Failed to retire superseded subscription recovery steps: {error}"
            );
        }
    }
    if orig_mode.is_none() && orig_global_now.is_none() {
        return;
    }
    let Some(controller) = mihomo_base_api(app) else {
        return;
    };
    let check_core_alive = || controller.run == origin.run && controller.current();
    if !check_core_alive() {
        return;
    }

    // Restore captured `orig_mode` (the live mode immediately before global fallback was engaged).
    // If this tier never changed the mode (orig_mode is None), mode must not be modified.
    let target_mode = if orig_mode.is_some() {
        orig_mode
            .as_deref()
            .and_then(canonicalize_mode)
            .map(String::from)
            .or_else(|| orig_mode.clone())
    } else {
        None
    };
    let mut mode_is_safe = orig_mode.is_none();

    let is_special_target = |s: &str| {
        matches!(
            s,
            "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "PASS-RULE" | "COMPATIBLE"
        )
    };

    // 1. 先恢复原模式（如 rule），使用户常规流量立即脱离 global 路由
    if let Some(target) = target_mode.as_deref() {
        if target.eq_ignore_ascii_case("global") {
            // Mihomo remains in global mode.
            *orig_mode = None;
            if let Some(orig_node) = orig_global_now.as_deref() {
                if origin.mode_switched && is_special_target(orig_node) {
                    // Do not restore a DIRECT/REJECT selection while global mode is active
                    // if this tier was the one that switched the mode to global.
                    *orig_global_now = None;
                    mode_is_safe = false;
                } else {
                    // Restoring a real proxy node in global mode is safe and intended,
                    // as is restoring the user's original selection if the core was already in global mode.
                    mode_is_safe = true;
                }
            } else {
                mode_is_safe = false;
            }
        } else {
            let (ok, deferred) = retry_restore_step(deadline, || async {
                if !check_core_alive() {
                    return None;
                }
                // If user changed Mihomo's mode away from "global" during download, do not overwrite it.
                let live_mode = mode_at(&controller).await?;
                if canonicalize_mode(&live_mode)? != "global" {
                    return Some(());
                }
                if !check_core_alive() {
                    return None;
                }
                set_mihomo_mode(&controller, target).await
            })
            .await;

            if !check_core_alive() {
                *orig_mode = None;
                *orig_global_now = None;
                return;
            }

            mode_is_safe = ok;
            if ok {
                *orig_mode = None;
            } else if on_drop {
                crate::emit_warn!(
                    Core,
                    CORE_MODE_RESTORE_DROPPED,
                    "Failed to restore mihomo mode '{target}' on drop"
                );
            } else if !deferred {
                crate::emit_warn!(
                    Core,
                    CORE_MODE_RESTORE_FAILED,
                    "Failed to restore mihomo mode '{target}'"
                );
            }
        }
    }

    // 2. 模式恢复成功后再恢复原 GLOBAL 策略组选择。
    // 注意：若模式恢复未成功（仍停留在 global 模式），则跳过节点恢复，
    // 避免在 global 模式下将节点切换回原节点（如 DIRECT）导致流量直接直连泄露。
    if mode_is_safe && orig_mode.is_none() {
        if let Some(orig_node) = orig_global_now.clone() {
            let Some(live_mode) = mode_at(&controller)
                .await
                .as_deref()
                .and_then(canonicalize_mode)
            else {
                // Keep the marker until restoring a direct choice is safe.
                return;
            };
            if live_mode == "global" && origin.mode_switched && is_special_target(&orig_node) {
                *orig_global_now = None;
            }
            if !check_core_alive() {
                *orig_mode = None;
                *orig_global_now = None;
                return;
            }
            // If user selected a new GLOBAL node during download, preserve their choice.
            let user_changed_node = origin.node_generation.is_some_and(|g| {
                USER_NODE_GENERATION.load(std::sync::atomic::Ordering::SeqCst) != g
            });
            if user_changed_node {
                *orig_global_now = None;
            } else if let Some(live_now) = get_mihomo_proxy_group_at(&controller, "GLOBAL").await {
                if let Some(cand) = candidate_node {
                    if live_now != cand {
                        *orig_global_now = None;
                    }
                } else if live_now == orig_node {
                    // Node is already the original selection; nothing to restore.
                    *orig_global_now = None;
                }
            }
            if orig_global_now.is_none() {
                let _ = remove_global_mode_restore_marker(app);
                return;
            }
            let is_missing_flag = std::sync::atomic::AtomicBool::new(false);
            let (ok, deferred) = retry_restore_step(deadline, || async {
                if !check_core_alive() {
                    return None;
                }
                if origin.node_generation.is_some_and(|g| {
                    USER_NODE_GENERATION.load(std::sync::atomic::Ordering::SeqCst) != g
                }) {
                    return Some(());
                }
                let current_selection = get_mihomo_proxy_group_at(&controller, "GLOBAL").await;
                let Some(live_now) = current_selection else {
                    // Failed to read current selection; retry verification rather than blindly issuing PUT
                    return None;
                };
                if let Some(cand) = candidate_node {
                    if live_now != cand {
                        return Some(());
                    }
                } else if live_now == orig_node {
                    return Some(());
                }
                if !check_core_alive() {
                    return None;
                }
                // A retry may run after a lost reply. Revalidate the mode
                // immediately before each potentially bypassing selection.
                if origin.mode_switched && is_special_target(&orig_node) {
                    let mode = mode_at(&controller).await?;
                    if canonicalize_mode(&mode)? == "global" {
                        return Some(());
                    }
                }
                match set_mihomo_proxy_group_at(&controller, "GLOBAL", &orig_node).await {
                    Ok(()) => {
                        // Defense in depth: the restore PUT and user switches are
                        // serialized by `GLOBAL_MODE_LOCK`, but re-check the
                        // generation after writing so a change that slipped
                        // through any gap stops further restore attempts.
                        if origin.node_generation.is_some_and(|g| {
                            USER_NODE_GENERATION.load(std::sync::atomic::Ordering::SeqCst) != g
                        }) {
                            return Some(());
                        }
                        let selected = get_mihomo_proxy_group_at(&controller, "GLOBAL").await?;
                        (selected == orig_node && check_core_alive()).then_some(())
                    }
                    Err(GroupSwitchFailure::Missing) => {
                        is_missing_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                        None
                    }
                    Err(GroupSwitchFailure::Unconfirmed | GroupSwitchFailure::NotApplied) => None,
                }
            })
            .await;
            let is_missing = is_missing_flag.load(std::sync::atomic::Ordering::Relaxed);

            if !check_core_alive() {
                *orig_mode = None;
                *orig_global_now = None;
                return;
            }

            if ok || is_missing {
                if is_missing {
                    crate::emit_warn!(
                        Core,
                        CORE_GLOBAL_RESTORE_FAILED,
                        "Original GLOBAL proxy group selection no longer exists in proxies; clearing restore marker"
                    );
                }
                *orig_global_now = None;
            } else if on_drop {
                crate::emit_warn!(
                    Core,
                    CORE_GLOBAL_RESTORE_DROPPED,
                    "Failed to restore original GLOBAL proxy group selection on drop"
                );
            } else if !deferred {
                crate::emit_warn!(
                    Core,
                    CORE_GLOBAL_RESTORE_FAILED,
                    "Failed to restore original GLOBAL proxy group selection"
                );
            }
        }
    }

    // 3. 同步更新或移除持久化恢复标记
    if orig_mode.is_none() && orig_global_now.is_none() {
        // A stale marker would make a later reconciliation reapply the state we
        // just restored. `remove_global_mode_restore_marker` neutralizes the file
        // (empty write) even when the delete itself fails, so warn on error.
        if let Err(e) = remove_global_mode_restore_marker(app) {
            crate::emit_warn!(
                Core,
                CORE_MODE_RESTORE_FAILED,
                "Failed to remove global mode restore marker after restore: {e}"
            );
        }
    } else if let Err(e) = write_global_mode_restore_marker(
        app,
        origin,
        orig_mode.as_deref(),
        orig_global_now.as_deref(),
        candidate_node,
        orig_global_now.is_some(),
    ) {
        crate::emit_warn!(
            Core,
            CORE_MODE_RESTORE_FAILED,
            "Failed to update global mode restore marker during restoration: {e}"
        );
    }
}

/// Name of the global-mode restore marker file (stored in app data dir).
const GLOBAL_MODE_RESTORE_FILE: &str = ".subscription-global-restore";
const GLOBAL_MODE_RESTORE_TMP_FILE: &str = ".subscription-global-restore.tmp";

#[inline]
pub(crate) fn restore_marker_tmp_path(path: &std::path::Path) -> std::path::PathBuf {
    path.with_file_name(GLOBAL_MODE_RESTORE_TMP_FILE)
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GlobalModeRestoreMarker {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<zephyr_kernel::recovery::Run>,
    pub orig_mode: Option<String>,
    pub orig_global_now: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_config: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mode_switched: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub node_switched: bool,
    /// Process instance that wrote this marker (`process_instance_id()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_id: Option<u64>,
    /// Node generation captured before the first temporary switch.
    /// Only node changes that happened *after* this value may discard the
    /// saved original GLOBAL selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_generation: Option<u64>,
    /// Mode generation captured before the first temporary switch.
    /// Only mode changes that happened *after* this value may discard the
    /// saved original mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_generation: Option<u64>,
}

impl GlobalModeRestoreMarker {
    fn obsolete(&self, active: Option<RunRef>) -> bool {
        let Some(owner) = self.owner else {
            return true;
        };
        if let Some(run) = active {
            return !self.owns(run);
        }
        // With no published configuration, never assume this process has
        // retired a run merely because the state is temporarily unavailable.
        RunRef::new(0, 0)
            .durable()
            .is_ok_and(|current| current.session != owner.session)
    }

    fn owns(&self, run: RunRef) -> bool {
        run.durable().is_ok_and(|owner| self.owner == Some(owner))
    }
}

#[must_use]
pub fn global_mode_restore_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    super::resolve_app_paths(app)
        .ok()
        .map(|p| p.app_data_dir.join(GLOBAL_MODE_RESTORE_FILE))
}

/// Serializes every marker write and removal, and orders them by ticket.
///
/// The async writer runs on the blocking pool, and that write keeps going when
/// the awaiting future is cancelled. Without ordering, a cancelled fallback's
/// restore could remove the marker and the orphaned write land afterwards,
/// leaving a marker that a later recovery pass would act on. Every operation
/// takes its own ticket (the async writer when it is called, the sync ones
/// under the lock), and an async write whose ticket is older than the last
/// applied one fails instead of landing, so the newest operation always wins
/// and no caller mistakes a dropped write for a saved marker.
static MARKER_IO: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Last ticket handed out; every marker operation takes a unique one.
static MARKER_ISSUED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Ticket of the newest operation that ran; changed only while `MARKER_IO` is held.
static MARKER_APPLIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn issue_marker_ticket() -> u64 {
    MARKER_ISSUED.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

fn lock_marker_io() -> std::sync::MutexGuard<'static, ()> {
    MARKER_IO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Locks `MARKER_IO` for a sync operation, which is always the newest one.
fn claim_marker_io() -> std::sync::MutexGuard<'static, ()> {
    let io = lock_marker_io();
    MARKER_APPLIED.store(issue_marker_ticket(), std::sync::atomic::Ordering::SeqCst);
    io
}

// Synced siblings only. On Unix the transaction syncs the parent before
// narrowing its write-ahead record; Windows needs a write-through move.
fn replace_synced(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let from: Vec<_> = from.as_os_str().encode_wide().chain([0]).collect();
        let to: Vec<_> = to.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: both buffers remain live and NUL-terminated through the move.
        let ok = unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    std::fs::rename(from, to)
}

fn write_global_mode_restore_marker(
    app: &AppHandle,
    origin: RestoreOrigin,
    orig_mode: Option<&str>,
    orig_global_now: Option<&str>,
    candidate_node: Option<&str>,
    node_switched: bool,
) -> Result<(), String> {
    let io = claim_marker_io();
    let result = write_marker_locked(
        app,
        origin,
        orig_mode,
        orig_global_now,
        candidate_node,
        node_switched,
    );
    drop(io);
    result
}

/// Caller holds `MARKER_IO`.
fn write_marker_locked(
    app: &AppHandle,
    origin: RestoreOrigin,
    orig_mode: Option<&str>,
    orig_global_now: Option<&str>,
    candidate_node: Option<&str>,
    node_switched: bool,
) -> Result<(), String> {
    if orig_mode.is_none() && orig_global_now.is_none() {
        return remove_marker_locked(app);
    }
    let path = global_mode_restore_path(app)
        .ok_or_else(|| "Failed to resolve app data path for restore marker".to_owned())?;
    let active_config = {
        let state = app.state::<CoreState>();
        let core = state
            .0
            .lock()
            .map_err(|_lock| "Controller ownership unavailable")?;
        if core.run_ref() != Some(origin.run) || core.runtime_reload_unconfirmed() {
            return Err("Controller ownership changed".to_owned());
        }
        core.last_config_path().map(str::to_owned)
    };
    let marker = GlobalModeRestoreMarker {
        owner: Some(
            origin
                .run
                .durable()
                .map_err(|_error| "Controller session unavailable")?,
        ),
        orig_mode: orig_mode.map(str::to_owned),
        orig_global_now: orig_global_now.map(str::to_owned),
        candidate_node: candidate_node.map(str::to_owned),
        active_config,
        mode_switched: origin.mode_switched,
        node_switched,
        process_id: Some(process_instance_id()),
        node_generation: origin.node_generation,
        mode_generation: origin.mode_generation,
    };
    let data = serde_json::to_string(&marker)
        .map_err(|e| format!("Failed to serialize restore marker: {e}"))?;
    let tmp_path = restore_marker_tmp_path(&path);
    let persisted = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        std::io::Write::write_all(&mut file, data.as_bytes())?;
        file.sync_all()?;
        drop(file);
        replace_synced(&tmp_path, &path)?;
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })();
    if let Err(e) = persisted {
        // A failed write leaves the previous marker authoritative: callers see
        // the error and several abort the switch it describes, so a leftover
        // temporary copy must not be read back later as the newer state. Only
        // a crash mid-write (which never reaches here) leaves one behind, and
        // `read_restore_marker_at` falls back to it for exactly that case.
        let _ = std::fs::remove_file(&tmp_path);
        crate::emit_warn!(
            Core,
            CORE_MODE_RESTORE_FAILED,
            "Failed to persist mihomo restore marker: {e}"
        );
        return Err(e.to_string());
    }
    Ok(())
}

pub fn remove_global_mode_restore_marker(app: &AppHandle) -> Result<(), String> {
    let io = claim_marker_io();
    let result = remove_marker_locked(app);
    drop(io);
    result
}

/// Caller holds `MARKER_IO`.
fn remove_marker_locked(app: &AppHandle) -> Result<(), String> {
    let Some(path) = global_mode_restore_path(app) else {
        return Ok(());
    };
    // The temporary marker too: `read_restore_marker_at` falls back to it when the
    // primary is missing or empty, so a leftover one would bring back a restore
    // that has already completed.
    // Both removals always run: a failure on the tmp marker must not leave the
    // primary in place, or a completed restore would run again on next start.
    let tmp = remove_restore_marker_file(&restore_marker_tmp_path(&path));
    let primary = remove_restore_marker_file(&path);
    primary.and(tmp)
}

/// Delete a marker file; when that fails, blank it (the reader treats an empty
/// marker as absent) and report the failure.
fn remove_restore_marker_file(path: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            let _ = std::fs::write(path, b"");
            crate::emit_warn!(
                Core,
                CORE_MODE_RESTORE_FAILED,
                "Failed to remove mihomo restore marker at {}: {e}",
                path.display()
            );
            Err(e.to_string())
        }
        _ => Ok(()),
    }
}

#[must_use]
pub fn read_restore_marker_at(path: &std::path::Path) -> Option<GlobalModeRestoreMarker> {
    let (data, used_path) = match std::fs::read_to_string(path) {
        Ok(d) if !d.trim().is_empty() => (d, path.to_path_buf()),
        _ => {
            let tmp_path = restore_marker_tmp_path(path);
            let tmp_data = std::fs::read_to_string(&tmp_path).ok()?;
            if tmp_data.trim().is_empty() {
                let _ = std::fs::remove_file(tmp_path);
                return None;
            }
            (tmp_data, tmp_path)
        }
    };
    let marker = if let Ok(marker) = serde_json::from_str::<GlobalModeRestoreMarker>(&data) {
        marker
    } else {
        let _ = std::fs::remove_file(&used_path);
        // Malformed content is no more authoritative than absent content.
        // A crash partway through a write leaves a truncated primary beside
        // the complete temporary marker, and the read above already falls
        // back to that temporary when the primary is missing or empty — so
        // returning `None` here made one bad byte cost the user the mode and
        // node selection the marker exists to restore. Fall back the same way.
        if used_path.as_path() != path {
            return None;
        }
        let tmp_path = restore_marker_tmp_path(path);
        let Ok(tmp_data) = std::fs::read_to_string(&tmp_path) else {
            return None;
        };
        let Ok(fallback) = serde_json::from_str::<GlobalModeRestoreMarker>(&tmp_data) else {
            let _ = std::fs::remove_file(&tmp_path);
            return None;
        };
        fallback
    };
    if marker.orig_mode.is_none() && marker.orig_global_now.is_none() {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(restore_marker_tmp_path(path));
        return None;
    }
    Some(marker)
}

#[must_use]
pub fn read_global_mode_restore_marker(app: &AppHandle) -> Option<GlobalModeRestoreMarker> {
    let path = global_mode_restore_path(app)?;
    // The reader deletes an empty or malformed temporary marker, which is
    // exactly what a writer's temporary looks like between its create and its
    // write: unserialized, a concurrent read (a scheduler reconcile does not
    // hold `GLOBAL_MODE_LOCK` for its first check) could delete it and make the
    // writer's rename fail.
    let io = lock_marker_io();
    let marker = read_restore_marker_at(&path);
    drop(io);
    marker
}

/// Whether the user has already changed the GLOBAL selection in this process.
///
/// The in-memory counter starts at 0 for every process and only a user switch
/// bumps it, so a non-zero count is proof that a user choice was made after the
/// last restart. A restore marker left behind by a *previous* process instance
/// cannot compare generations (the counter since reset), and the live-state
/// comparison against the fallback's candidate cannot tell the two situations
/// apart: the crashed fallback leaving that node selected, and the user
/// re-selecting that very node after the restart. This predicate resolves the
/// ambiguity in the user's favour.
const fn user_changed_node_since_start(current_generation: u64) -> bool {
    current_generation > 0
}

/// Whether a user choice (GLOBAL node or mode) made after a restore marker was
/// written must win over the marker's saved value. `marker_generation` and
/// `current_generation` come from the same counter (node or mode).
#[must_use]
fn marker_choice_is_stale(
    marker_process_id: Option<u64>,
    marker_generation: Option<u64>,
    current_generation: u64,
) -> bool {
    if marker_process_id == Some(process_instance_id()) {
        // Same process: the captured generation is authoritative. The counter is
        // monotonic within a process, so only a value *above* the recorded one
        // can mean a change that happened after the marker was written. Changes
        // that preceded the fallback are already included in the recorded value
        // and must not discard the saved selection.
        return marker_generation.is_some_and(|recorded| current_generation > recorded);
    }
    user_changed_node_since_start(current_generation)
}

// Old versions could persist a temporary GLOBAL selection in mihomo's
// cache. A retired run cannot distinguish that from a later user choice.
// Keep the evidence in the same private directory, outside the set of
// executable markers. A replacement marker must never be moved by this pass.
fn quarantine_selection(path: &std::path::Path, expected: &GlobalModeRestoreMarker) -> bool {
    let _io = claim_marker_io();
    if read_restore_marker_at(path).as_ref() != Some(expected) {
        return false;
    }
    for source in [restore_marker_tmp_path(path), path.to_path_buf()] {
        let target = path.with_file_name(format!(
            "{GLOBAL_MODE_RESTORE_FILE}.pending-{}",
            uuid::Uuid::new_v4()
        ));
        match std::fs::rename(source, target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    true
}

async fn reconcile_global_mode_restore_inner(
    app: &AppHandle,
    deadline: Option<std::time::Instant>,
) -> InnerReconcileOutcome {
    let Some(marker) = read_global_mode_restore_marker(app) else {
        return InnerReconcileOutcome::Completed;
    };

    // Check ownership before requiring a controller. A previous session's
    // marker must not block an extension or a fresh start with no controller.
    let active = app
        .state::<CoreState>()
        .0
        .lock()
        .ok()
        .and_then(|core| core.run_ref());
    if marker.obsolete(active) {
        if marker.node_switched && marker.orig_global_now.is_some() {
            if !global_mode_restore_path(app)
                .is_some_and(|path| quarantine_selection(&path, &marker))
            {
                return InnerReconcileOutcome::TimedOut;
            }
            crate::emit_warn!(
                Core,
                CORE_GLOBAL_RESTORE_FAILED,
                "Interrupted subscription update from an earlier session. Check the GLOBAL selection before using global mode."
            );
            return InnerReconcileOutcome::NeedsReview;
        }
        let _ = remove_global_mode_restore_marker(app);
        return InnerReconcileOutcome::Completed;
    }
    let Some(controller) = mihomo_base_api(app) else {
        return InnerReconcileOutcome::CoreUnavailable;
    };
    let run = controller.run;
    if !marker.owns(run) || !controller.current() {
        return InnerReconcileOutcome::CoreUnavailable;
    }
    let mut orig_mode = marker.orig_mode.filter(|_| marker.mode_switched);
    let mut orig_global_now = marker.orig_global_now.filter(|_| marker.node_switched);
    let candidate_node = marker.candidate_node;

    let current_generation = USER_NODE_GENERATION.load(std::sync::atomic::Ordering::SeqCst);
    // A node change may only discard the saved original GLOBAL selection when it
    // happened AFTER this marker was written (i.e. after the fallback captured
    // the original selection). Changes that preceded the fallback are unrelated
    // and must not leave the fallback candidate selected.
    //
    // For a marker written by the same process, the captured generation decides.
    // A marker left by a previous process instance cannot be compared (the
    // counter resets with the process), and the live-state comparison against
    // `candidate_node` alone cannot tell "the crashed fallback left the candidate
    // selected" apart from "the user re-selected that very node after the
    // restart". Since the counter starts at 0 in a fresh process and only a user
    // switch bumps it, a non-zero count proves the user chose in this process,
    // and that choice must never be overwritten by the restore.
    let user_changed_after_marker = marker_choice_is_stale(
        marker.process_id,
        marker.node_generation,
        current_generation,
    );
    if user_changed_after_marker {
        orig_global_now = None;
    }

    // The same rule for the mode, including a marker from a previous process: a
    // user mode switch in this process postdates it, even when the switch's
    // preference write failed and the saved setting does not show it.
    let user_mode_changed_after_marker = marker_choice_is_stale(
        marker.process_id,
        marker.mode_generation,
        USER_MODE_GENERATION.load(std::sync::atomic::Ordering::SeqCst),
    );
    if user_mode_changed_after_marker {
        orig_mode = None;
    }

    if orig_mode.is_none() && orig_global_now.is_none() {
        let _ = remove_global_mode_restore_marker(app);
        return InnerReconcileOutcome::Completed;
    }

    // Always verify the live core mode, not only when the marker says the
    // switch never completed: after a crash and restart the user may have
    // picked a different mode (e.g. Direct via `switch_mode`) before this
    // marker is reconciled, and the fallback's global mode must never
    // overwrite that choice.
    if let Some(dl) = deadline {
        if dl
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            return InnerReconcileOutcome::TimedOut;
        }
    }
    let Ok(current_mode) = query_before_deadline(deadline, mode_at(&controller)).await else {
        return InnerReconcileOutcome::TimedOut;
    };
    match current_mode.as_deref() {
        Some(m) if !m.eq_ignore_ascii_case("global") => {
            // The core is not in the fallback's global mode: either the switch
            // never happened or the user changed the mode afterwards. Either
            // way there is nothing to restore.
            orig_mode = None;
        }
        Some(_) => {}
        None => {
            // Controller query failed: cannot confirm, retain marker for future reconciliation.
            return InnerReconcileOutcome::CoreUnavailable;
        }
    }

    // Always verify the live GLOBAL selection, not only when the marker says
    // the node switch never completed: after a crash and restart the user may
    // have picked a different node before this marker is reconciled, and the
    // fallback's original selection must never overwrite that choice.
    if let Some(dl) = deadline {
        if dl
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            return InnerReconcileOutcome::TimedOut;
        }
    }
    // The GLOBAL selection only matters when the marker actually saved one. A
    // mode-only marker (the fallback switched mode but not node) must not depend
    // on the GLOBAL group being queryable: otherwise a failing `/proxies/GLOBAL`
    // would block the saved mode from ever being restored.
    if orig_global_now.is_some() {
        let Ok(current_node) =
            query_before_deadline(deadline, get_mihomo_proxy_group_at(&controller, "GLOBAL")).await
        else {
            return InnerReconcileOutcome::TimedOut;
        };
        match current_node.as_deref() {
            Some(curr) => {
                if let Some(cand) = &candidate_node {
                    if curr != cand {
                        orig_global_now = None;
                    }
                } else {
                    orig_global_now = None;
                }
            }
            None => {
                // Controller query failed: cannot confirm, retain marker for future reconciliation.
                return InnerReconcileOutcome::CoreUnavailable;
            }
        }
    }

    let current_cfg = app
        .state::<CoreState>()
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .last_config_path()
        .map(str::to_owned);
    // The GLOBAL selection is profile-specific: keep it only when the active
    // profile is known to be the marker's. A changed profile, or an unnamed one
    // on either side (the minimal fallback config), drops it. The mode is
    // core-wide, so it is still restored below.
    let same_profile = matches!(
        (marker.active_config.as_deref(), current_cfg.as_deref()),
        (Some(saved), Some(current)) if saved == current
    );
    if !same_profile {
        orig_global_now = None;
    }

    let configured_mode = app
        .state::<crate::SettingsState>()
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .mode
        .clone();
    if let Some(cfg_mode) = configured_mode {
        if cfg_mode.eq_ignore_ascii_case("global") {
            orig_mode = None;
        }
    }

    if orig_mode.is_none() && orig_global_now.is_none() {
        let _ = remove_global_mode_restore_marker(app);
        return InnerReconcileOutcome::Completed;
    }

    if let Some(dl) = deadline {
        if dl
            .saturating_duration_since(std::time::Instant::now())
            .is_zero()
        {
            return InnerReconcileOutcome::TimedOut;
        }
    }

    restore_core_state(
        app,
        &mut orig_global_now,
        &mut orig_mode,
        candidate_node.as_deref(),
        deadline,
        false,
        RestoreOrigin {
            run,
            mode_generation: marker.mode_generation,
            node_generation: marker.node_generation,
            mode_switched: marker.mode_switched,
        },
    )
    .await;

    InnerReconcileOutcome::Completed
}

/// Result of reconciling a global mode / candidate node restore marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileResult {
    /// No restore marker present on disk; no action needed.
    NotNeeded,
    /// Restore marker was successfully reconciled and cleared.
    Reconciled,
    /// An earlier session may have persisted a temporary selection.
    NeedsReview,
    /// Core is not running or API is unavailable; marker remains on disk for future reconciliation.
    CoreUnavailable,
    /// Timed out acquiring the lock or waiting for the deadline; marker remains
    /// on disk.
    TimedOut,
    /// A global-mode fallback is in flight and owns the marker; its own drop
    /// guard restores it, so reconciliation was skipped.
    Busy,
}

/// Run a controller query, bounded by `deadline` when one is given.
///
/// `Err(())` means the deadline expired, kept apart from the query's own `None`
/// (controller unreachable or the request failed): a slow controller is a
/// timeout, which the scheduler defers on, not an absent core.
async fn query_before_deadline<T>(
    deadline: Option<std::time::Instant>,
    query: impl std::future::Future<Output = Option<T>>,
) -> Result<Option<T>, ()> {
    match deadline {
        Some(dl) => {
            let rem = dl.saturating_duration_since(std::time::Instant::now());
            tokio::time::timeout(rem, query)
                .await
                .map_err(|_elapsed| ())
        }
        None => Ok(query.await),
    }
}

/// Outcome of the inner reconciliation logic, distinguishing a genuine
/// completion from a back-off (controller unavailable or deadline exhausted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InnerReconcileOutcome {
    NeedsReview,
    /// Reconciliation ran to completion (restore attempted or nothing left to do).
    Completed,
    /// Backed off because the controller/API was unavailable.
    CoreUnavailable,
    /// Backed off because the deadline was exhausted.
    TimedOut,
}

/// Reconcile and restore any un-restored global mode / GLOBAL selection marker left by an abrupt termination.
pub async fn reconcile_global_mode_restore(app: &AppHandle) -> ReconcileResult {
    reconcile_global_mode_restore_with_deadline(
        app,
        std::time::Instant::now() + Duration::from_secs(5),
    )
    .await
}

/// Reconcile with an explicit cumulative deadline.
pub async fn reconcile_global_mode_restore_with_deadline(
    app: &AppHandle,
    deadline: std::time::Instant,
) -> ReconcileResult {
    if read_global_mode_restore_marker(app).is_none() {
        return ReconcileResult::NotNeeded;
    }

    // An in-flight Global-mode fallback owns the current mode and GLOBAL
    // selection and deliberately releases `GLOBAL_MODE_LOCK` for the download
    // window (only `GLOBAL_FALLBACK_ACTIVE` keeps fallbacks exclusive). Its
    // marker therefore looks exactly like a crash left behind: same process,
    // unchanged generations, mode and node matching what the fallback set. The
    // scheduler tick runs on its own cadence and would restore the pre-fallback
    // routing mid-download, so the request then goes out under rule routing it
    // was explicitly meant to bypass. The in-flight fallback restores on its own
    // drop guard, so nothing is left to reconcile.
    if GLOBAL_FALLBACK_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
        return ReconcileResult::Busy;
    }

    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return ReconcileResult::TimedOut;
    }

    // No fallback is in flight (checked above), so whoever holds the lock — a
    // user mode/node switch, or another reconciliation — will not restore this
    // marker. Expiry is therefore a timeout: the marker is still pending.
    let Ok(lock_guard) = tokio::time::timeout(
        remaining.min(Duration::from_secs(5)),
        GLOBAL_MODE_LOCK.clone().lock_owned(),
    )
    .await
    else {
        return ReconcileResult::TimedOut;
    };
    // A fallback may have started while this waited for the lock: it set the
    // flag, switched to global, wrote its marker and released the lock for the
    // download. That marker is not a leftover; its own guard restores it.
    if GLOBAL_FALLBACK_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
        drop(lock_guard);
        return ReconcileResult::Busy;
    }

    let outcome = reconcile_global_mode_restore_inner(app, Some(deadline)).await;

    drop(lock_guard);
    match outcome {
        InnerReconcileOutcome::NeedsReview => ReconcileResult::NeedsReview,
        InnerReconcileOutcome::CoreUnavailable => ReconcileResult::CoreUnavailable,
        InnerReconcileOutcome::TimedOut => ReconcileResult::TimedOut,
        InnerReconcileOutcome::Completed => {
            if read_global_mode_restore_marker(app).is_none() {
                ReconcileResult::Reconciled
            } else {
                ReconcileResult::TimedOut
            }
        }
    }
}

// Only the interrupted legacy download fixture can create a temporary
// GLOBAL selection. Production subscription transfers use a private route.
#[cfg(all(test, target_os = "linux"))]
struct ModeRestoreGuard {
    app: tauri::AppHandle,
    orig_mode: Option<String>,
    orig_global_now: Option<String>,
    candidate_node: Option<String>,
    lock_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    origin: RestoreOrigin,
    switch_dispatched: bool,
}

#[cfg(all(test, target_os = "linux"))]
impl Drop for ModeRestoreGuard {
    fn drop(&mut self) {
        let app = self.app.clone();
        let mut orig_mode = self.orig_mode.take();
        let mut orig_global_now = self.orig_global_now.take();
        let candidate_node = self.candidate_node.take();
        let lock_guard = self.lock_guard.take();
        let origin = self.origin;
        if orig_mode.is_some() || orig_global_now.is_some() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    // Hold the mode lock across the whole restore: reuse the
                    // guard we already hold, or wait for it here (the inline
                    // path may have released it for the download). The fallback
                    // stays marked active until the restore finishes, so no
                    // second fallback can overlap it.
                    let _held_lock = match lock_guard {
                        Some(guard) => Some(guard),
                        // A tokio Mutex lock never fails, so this simply waits.
                        None => Some(GLOBAL_MODE_LOCK.clone().lock_owned().await),
                    };
                    restore_core_state(
                        &app,
                        &mut orig_global_now,
                        &mut orig_mode,
                        candidate_node.as_deref(),
                        None,
                        true,
                        origin,
                    )
                    .await;
                    GLOBAL_FALLBACK_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                });
            } else {
                drop(lock_guard);
                GLOBAL_FALLBACK_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                crate::emit_warn!(
                    Core,
                    CORE_MODE_RESTORE_DROPPED,
                    "No runtime available for restoring the previous mode and selection"
                );
            }
        } else {
            // Before any switch, cancellation may leave the initial marker
            // writer queued. Retire it before releasing the mode lock. After
            // a switch, empty fields can instead mean recovery was handed to
            // a replacement core; keep that core's marker.
            if !self.switch_dispatched {
                let _ = remove_global_mode_restore_marker(&app);
            }
            drop(lock_guard);
            // Nothing left to restore: the fallback is over.
            GLOBAL_FALLBACK_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) struct FailMetadataOnce(pub std::sync::atomic::AtomicBool);

#[derive(serde::Serialize)]
pub struct DownloadSubResult {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[serde(skip)]
    pub(crate) refresh: Option<Box<crate::kernel::prepared::refresh::Target>>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[serde(skip)]
    pub(crate) revision: [u8; 32],
    pub name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) graft: Option<answers::Report>,
}

/// Join per-tier failures with `"; "`, the separator `classify_sub_error` and
/// the shared fetch path (`Direct: …; Proxy: …`) both use, so the classifier can
/// tell a direct-leg verdict apart from a proxy-leg failure.
fn append_error(acc: &mut String, msg: &str) {
    if !acc.is_empty() {
        acc.push_str("; ");
    }
    acc.push_str(msg);
}

fn is_deterministic_download_error(err: &str) -> bool {
    // "exceeds maximum size" is the shared fetch_util wording; the subscription
    // downloader emits "Response too large: ..." (Content-Length check) and
    // "Response exceeded size limit ..." (streaming read). All three mean the
    // body can never succeed, so they must not trigger the global-mode tier.
    err.contains("exceeds maximum size")
        || err.contains("Response too large")
        || err.contains("exceeded size limit")
        || err.contains("Too many redirects")
        || err.contains("missing Location header")
        || err.contains("Invalid Location header")
        || err.contains("Redirect destination could not be verified")
        // Fake-IP-only DNS: global mode resolves through the same DNS, so the
        // destination stays unverifiable there too.
        || err.contains("synthetic fake-IP address only")
}

#[derive(Debug)]
enum DownloadStreamError {
    Http(reqwest::StatusCode, String),
    Transport(String),
    Ssrf(String),
}

impl std::fmt::Display for DownloadStreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(_, msg) | Self::Transport(msg) | Self::Ssrf(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for DownloadStreamError {}

#[allow(clippy::too_many_arguments)]
async fn do_download_stream(
    client: &reqwest::Client,
    url: &str,
    header_deadline: std::time::Instant,
    tier_deadline: std::time::Instant,
    is_proxied: bool,
    app: Option<&AppHandle>,
    allowed_private_host: Option<&str>,
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> Result<(Vec<u8>, String, String, Option<String>), DownloadStreamError> {
    let mut current_url = url.to_owned();
    let mut redirect_count = 0;
    let resp = loop {
        let request = client.get(&current_url).send();
        let r = tokio::time::timeout_at(tokio::time::Instant::from_std(header_deadline), request)
            .await
            .map_err(|_elapsed| {
                DownloadStreamError::Transport("Request deadline exceeded".to_owned())
            })?
            .map_err(|e| {
                let chain = super::fetch_util::format_error_chain(&e);
                if super::fetch_util::is_ssrf_error(&chain) {
                    return DownloadStreamError::Ssrf(chain);
                }
                let msg = if e.is_timeout() {
                    format!("Request timeout: {chain}")
                } else if e.is_connect() {
                    format!("Connection failed: {chain}")
                } else if e.is_request() {
                    format!("Request error: {chain}")
                } else if e.is_body() {
                    format!("Body error: {chain}")
                } else if e.is_decode() {
                    format!("Decode error: {chain}")
                } else {
                    format!("Network error: {chain}")
                };
                DownloadStreamError::Transport(msg)
            })?;

        if matches!(r.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if redirect_count >= 5 {
                return Err(DownloadStreamError::Transport(
                    "Too many redirects (max 5)".to_owned(),
                ));
            }
            redirect_count += 1;
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .ok_or_else(|| {
                    DownloadStreamError::Transport("Redirect missing Location header".to_owned())
                })?
                .to_str()
                .map_err(|_err| {
                    DownloadStreamError::Transport("Invalid Location header encoding".to_owned())
                })?;
            let next_url = super::fetch_util::validate_redirect_hop(
                &current_url,
                loc,
                is_proxied,
                app,
                allowed_private_host,
                tokio::time::Instant::from_std(header_deadline),
                fake_ip_ranges,
            )
            .await
            .map_err(|e| match e {
                super::fetch_util::RedirectHopError::Ssrf(msg) => DownloadStreamError::Ssrf(msg),
                super::fetch_util::RedirectHopError::Transport(msg) => {
                    DownloadStreamError::Transport(msg)
                }
            })?;
            current_url = next_url.to_string();
            continue;
        }

        break r;
    };

    if !resp.status().is_success() {
        let status = resp.status();
        let url_display = super::config_manager::mask_url(resp.url().as_ref());
        return Err(DownloadStreamError::Http(
            status,
            format!("HTTP {status} from {url_display}"),
        ));
    }

    finish_download(resp, url, tier_deadline).await
}

async fn finish_download(
    resp: reqwest::Response,
    url: &str,
    tier_deadline: std::time::Instant,
) -> Result<(Vec<u8>, String, String, Option<String>), DownloadStreamError> {
    if let Some(content_length) = resp.content_length() {
        if usize::try_from(content_length).unwrap_or(0) > MAX_RESPONSE_SIZE {
            return Err(DownloadStreamError::Transport(format!(
                "Response too large: {content_length} bytes (max {MAX_RESPONSE_SIZE} bytes)"
            )));
        }
    }

    let sub_info_header = resp
        .headers()
        .get("subscription-userinfo")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_owned();

    // Persist the requested URL, not `resp.url()`. Redirect targets are often
    // one-time signed URLs that would break later subscription updates.
    let requested_url = url.to_owned();

    let disp_filename = resp
        .headers()
        .get("content-disposition")
        .and_then(|h| h.to_str().ok())
        .and_then(parse_content_disposition_filename);

    let remaining = tier_deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Err(DownloadStreamError::Transport(
            "Response body deadline exceeded".to_owned(),
        ));
    }
    let bytes = tokio::time::timeout(remaining, read_response_body(resp))
        .await
        .map_err(|_elapsed| {
            DownloadStreamError::Transport("Response body deadline exceeded".to_owned())
        })?
        .map_err(DownloadStreamError::Transport)?;

    Ok((bytes, sub_info_header, requested_url, disp_filename))
}

#[cfg(test)]
async fn admit_global_download(
    lock_wait: Duration,
) -> Result<tokio::sync::OwnedMutexGuard<()>, DownloadStreamError> {
    let lock_guard = tokio::time::timeout(lock_wait, GLOBAL_MODE_LOCK.clone().lock_owned())
        .await
        .map_err(|_timeout| {
            DownloadStreamError::Transport("Global-mode: Skipped due to lock contention".to_owned())
        })?;

    // Both admissions hold GLOBAL_MODE_LOCK. No new reader can enter
    // between this check and publication of GLOBAL_FALLBACK_ACTIVE.
    if NORMAL_DOWNLOADS.try_write().is_err() {
        return Err(DownloadStreamError::Transport(
            "Global-mode: A normal proxy download is in progress".to_owned(),
        ));
    }

    Ok(lock_guard)
}

pub(crate) async fn download_sub_inner(
    app: &AppHandle,
    url: String,
    name: String,
    user_agent: Option<String>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    scheduled: crate::kernel::prepared::refresh::ScheduledSave,
) -> Result<DownloadSubResult, String> {
    download_sub_inner_with_budget(
        app,
        url,
        name,
        DownloadSubOptions {
            user_agent,
            overwrite: true,
            new_allow_private_network: false,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            scheduled: Some(scheduled),
        },
        Duration::from_millis(14000),
    )
    .await
}

/// Budget kept back from a direct body read when a proxy tier can still run
/// (tier 2 needs ~4.5 s plus the 3.5 s tier-3 floor; 6 s keeps tier 2 viable).
const DIRECT_BODY_PROXY_RESERVE: Duration = Duration::from_millis(6000);

pub(super) const SUBSCRIPTION_SAVE_TIMEOUT: &str =
    "SUBSCRIPTION_TIMEOUT_BEFORE_SAVE: download deadline expired before profile save";

#[derive(Default)]
struct SubscriptionSaveAdmission(std::sync::atomic::AtomicU8);

impl SubscriptionSaveAdmission {
    fn cancel_pending(&self) -> bool {
        self.0
            .compare_exchange(
                0,
                2,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
    }

    fn begin_commit(&self, deadline: std::time::Instant) -> Result<(), String> {
        if std::time::Instant::now() >= deadline {
            self.cancel_pending();
            return Err(SUBSCRIPTION_SAVE_TIMEOUT.to_owned());
        }
        self.0
            .compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .map(|_| ())
            .map_err(|_current_admission| SUBSCRIPTION_SAVE_TIMEOUT.to_owned())?;
        if std::time::Instant::now() >= deadline {
            self.0.store(2, std::sync::atomic::Ordering::SeqCst);
            return Err(SUBSCRIPTION_SAVE_TIMEOUT.to_owned());
        }
        Ok(())
    }
}

struct PendingSubscriptionSave(std::sync::Arc<SubscriptionSaveAdmission>);

impl Drop for PendingSubscriptionSave {
    fn drop(&mut self) {
        self.0.cancel_pending();
    }
}

async fn download_sub_inner_with_budget(
    app: &AppHandle,
    url: String,
    name: String,
    options: DownloadSubOptions,
    budget: Duration,
) -> Result<DownloadSubResult, String> {
    crate::kernel::prepared::native::startup::require_network(app)?;
    // The budget bounds download/preparation and admission to the save. Once
    // admitted, await the complete commit or rollback instead of reporting a
    // timeout while a detached blocking worker can still publish the profile.
    let total_deadline = std::time::Instant::now() + budget;
    // Reject a download that cannot be saved before recovery queries or mode writes.
    require_persistent_machine_key()?;
    // Cap reconciliation work to 2500ms (or at most half of budget) so lock contention cannot consume
    // the shared budget needed by downstream download tiers.
    let max_reconcile = Duration::from_millis(2500).min(budget / 2);
    let reconcile_deadline = std::time::Instant::now() + max_reconcile;
    let _ =
        reconcile_global_mode_restore_with_deadline(app, reconcile_deadline.min(total_deadline))
            .await;
    let admission = std::sync::Arc::new(SubscriptionSaveAdmission::default());
    let _pending_save = PendingSubscriptionSave(std::sync::Arc::clone(&admission));
    let download = download_sub_inner_raw(
        app,
        url,
        name,
        options,
        total_deadline,
        std::sync::Arc::clone(&admission),
    );
    tokio::pin!(download);
    let result = tokio::select! {
        result = &mut download => result,
        () = tokio::time::sleep_until(tokio::time::Instant::from_std(total_deadline)) => {
            if admission.cancel_pending() {
                Err(SUBSCRIPTION_SAVE_TIMEOUT.to_owned())
            } else {
                download.await
            }
        }
    };
    result.map_err(redact_url_in_string)
}

/// Whether `content` may supply a rule-derived name: either it went through
/// the YAML validation step below, or it parses on its own as a
/// mapping with a `rules` sequence. Content kept unparsed is a node list,
/// which fails this parse and keeps `None`, matching the full parser.
fn content_may_supply_rule_name(content_is_parsed_yaml: bool, content: &str) -> bool {
    content_is_parsed_yaml
        || serde_yaml::from_str::<serde_yaml::Value>(content)
            .ok()
            .is_some_and(|v| v.get("rules").is_some_and(serde_yaml::Value::is_sequence))
}

/// Turn a downloaded subscription body into the text saved as the profile.
///
/// Base64-wrapped configs are decoded first. A Clash config, whether YAML
/// or JSON, is parsed, stripped of dangerous keys and written back as YAML:
/// the profile is a `.yaml` file and every later reader (the editor, the
/// rule and provider readers, the runtime config merge) expects YAML text.
/// Unchanged safe YAML and URL lists keep their source text. Other
/// content that has a Clash marker, or whose first key starts with `http`
/// (`http-port:`), must parse to a mapping. Content without them is
/// accepted only as a YAML mapping holding a `proxies` or `proxy-groups`
/// list (keys spelled `"proxies":` or `proxies :`); other formats must pass the
/// independent managed import and replay checks.
///
/// Returns the text and whether it went through the parse step, which is
/// what [`content_may_supply_rule_name`] needs.
fn normalize_subscription_content(mut content: String) -> Result<(String, bool), String> {
    // Base64 content is decoded only when it holds a mapping with a
    // `proxies` or `proxy-groups` list, so the decoded text is a config
    // even when it spells its keys in a way the markers below miss
    // (`"proxy-groups":`, `proxies :`).
    let mut decoded_config = false;
    if !content.contains("proxies:") && !content.contains("port:") {
        if let Some(decoded) = try_decode_base64_content(&content) {
            content = decoded;
            decoded_config = true;
        }
    }

    // A JSON body is checked first: its text has no `proxies:` marker, and
    // when a value happens to contain one, the JSON parser still reads the
    // whole document exactly. Other JSON goes through managed import.
    // Never use a marker inside one of its strings as a YAML fallback.
    let json = parse_json_clash_config(&content);
    let from_json = json.is_some();
    let mut yaml_val = if let Some(json_config) = json {
        json_config
    } else if is_json_document(&content) {
        return import_managed_subscription(&content);
    } else if is_url_list(&content) {
        // Checked before the markers: a URL may contain `proxies:`.
        return Ok((content, false));
    } else if decoded_config
        || content.contains("proxies:")
        || content.contains("proxy-groups:")
        || content.trim_start().starts_with("http")
    {
        // Quote short-id values before parsing to prevent scientific
        // notation corruption. A config must parse to a mapping, so its
        // dangerous keys can be removed.
        match serde_yaml::from_str::<serde_yaml::Value>(&quote_short_id_values(&content)) {
            Ok(value) if value.is_mapping() => value,
            Ok(_) => return Err(UNSUPPORTED_SUBSCRIPTION_CONTENT.to_owned()),
            Err(e) => return Err(format!("Invalid YAML structure in subscription: {e}")),
        }
    } else if content.trim().is_empty() {
        return Ok((content, false));
    } else if let Some(config) = parse_yaml_clash_config(&content) {
        // Keys spelled so the text markers miss them (`"proxy-groups":`,
        // `proxies :`), as a Base64-wrapped config may have them too.
        config
    } else {
        return import_managed_subscription(&content);
    };

    // Use module-level function to remove dangerous keys
    remove_dangerous_keys(&mut yaml_val, false);
    // Preserve comments, spacing and line endings only when the original
    // YAML parses to exactly the sanitized mapping. In particular a short-id
    // that needed quoting or an inherited unsafe key must force a rewrite.
    if !from_json
        && serde_yaml::from_str::<serde_yaml::Value>(&content)
            .ok()
            .as_ref()
            == Some(&yaml_val)
    {
        return Ok((content, true));
    }
    let content = serde_yaml::to_string(&yaml_val)
        .map_err(|e| format!("Failed to serialize sanitized subscription: {e}"))?;
    // Only parsed YAML may supply a rule-derived name: unvalidated
    // node-list content never yielded one from the full parser, and
    // must not gain one from the fast path. See
    // `content_may_supply_rule_name`.
    Ok((content, true))
}

// The subscription path may create only managed YAML. No native attachment
// or local trust decision can be inferred from the response format.
fn import_managed_subscription(content: &str) -> Result<(String, bool), String> {
    let yaml = zephyr_kernel::canonical::graft::managed_subscription(content)
        .map_err(|_issue| UNSUPPORTED_SUBSCRIPTION_CONTENT.to_owned())?;
    if yaml.len() > MAX_RESPONSE_SIZE {
        return Err(UNSUPPORTED_SUBSCRIPTION_CONTENT.to_owned());
    }
    Ok((yaml, true))
}

/// Whether `content` is a JSON object or array (a leading byte order mark
/// and surrounding whitespace aside).
fn is_json_document(content: &str) -> bool {
    let body = content.trim_start_matches('\u{feff}').trim();
    body.starts_with(['{', '[']) && serde_json::from_str::<serde::de::IgnoredAny>(body).is_ok()
}

/// A YAML mapping holding a `proxies` or `proxy-groups` list, the test a
/// Base64-wrapped config passes in `try_decode_base64_content`.
fn parse_yaml_clash_config(content: &str) -> Option<serde_yaml::Value> {
    let value: serde_yaml::Value = serde_yaml::from_str(&quote_short_id_values(content)).ok()?;
    let is_list = |key: &str| value.get(key).is_some_and(serde_yaml::Value::is_sequence);
    (is_list("proxies") || is_list("proxy-groups")).then_some(value)
}

/// Whether `body` is shaped like JSON, so that its invalid bytes, which the
/// lossy conversion turned into U+FFFD, are not read as YAML text. It opens
/// with `{` or `[`, and outside double-quoted strings it has none of the
/// syntax only YAML has: a plain key (`{"port": 1, proxies: [...]}`), a
/// plain text value (`{"password": abc}`), a single-quoted string or a
/// comment. No attempt is made to repair the text: a byte can stand
/// anywhere (`tru\u{fffd}`, `0\u{fffd}`), and a repair that fails says
/// nothing about whether the body is YAML.
fn looks_like_json(body: &str) -> bool {
    let text = body.trim_start_matches('\u{feff}').trim_start();
    if !text.starts_with(['{', '[']) {
        return false;
    }
    let mut in_string = false;
    let mut escaped = false;
    // The last character outside a string that is not white space.
    let mut last = ' ';
    // The text outside strings since the last delimiter: a number or a
    // literal in JSON.
    let mut word = String::new();
    for c in text.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
                last = '"';
            }
            continue;
        }
        let delimiter =
            c == '"' || c.is_whitespace() || matches!(c, '{' | '}' | '[' | ']' | ',' | ':');
        if delimiter {
            let taken = std::mem::take(&mut word);
            // An invalid byte that took the place of a string's opening
            // quote (`"mode": \u{fffd}rule"`) leaves a damaged JSON string,
            // not a YAML plain scalar.
            if c == '"' && taken.contains('\u{fffd}') {
                return true;
            }
            if !is_json_word(&taken) {
                return false;
            }
        }
        match c {
            '"' => in_string = true,
            '\'' | '#' => return false,
            ':' if last != '"' => return false,
            c if c.is_whitespace() => continue,
            c if !delimiter => word.push(c),
            _ => {}
        }
        last = c;
    }
    is_json_word(&word)
}

/// Whether `word`, text outside strings between delimiters, can be a JSON
/// number or literal whose bytes an invalid byte (U+FFFD) replaced or
/// broke up: a U+FFFD stands for any run of characters, so `fa\u{fffd}se`
/// and `tru\u{fffd}` can be `false` and `true`, and `0\u{fffd}` a number.
/// Anything else (`abc`) is a plain YAML scalar.
fn is_json_word(word: &str) -> bool {
    let number = if word.is_empty() {
        true
    } else if word.contains('\u{fffd}') {
        word.chars().all(|c| {
            c == '\u{fffd}' || c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E')
        })
    } else {
        // An intact word must be a JSON number: YAML-only forms (`+10`,
        // `.5`, `1.`) are YAML.
        is_json_number(word)
    };
    number
        || ["true", "false", "null"]
            .iter()
            .any(|literal| matches_with_gaps(word.as_bytes(), literal.as_bytes()))
}

/// Whether `word` is a JSON number: `-`?, `0` or digits not starting with
/// `0`, then an optional `.digits` and an optional exponent.
fn is_json_number(word: &str) -> bool {
    fn digits(s: &[u8]) -> usize {
        s.iter().take_while(|b| b.is_ascii_digit()).count()
    }
    let mut s = word.as_bytes();
    if let Some(rest) = s.strip_prefix(b"-") {
        s = rest;
    }
    let int = digits(s);
    if int == 0 || (int > 1 && s.first() == Some(&b'0')) {
        return false;
    }
    s = s.get(int..).unwrap_or_default();
    if let Some(rest) = s.strip_prefix(b".") {
        let frac = digits(rest);
        if frac == 0 {
            return false;
        }
        s = rest.get(frac..).unwrap_or_default();
    }
    if let Some(after_e) = s.strip_prefix(b"e").or_else(|| s.strip_prefix(b"E")) {
        let unsigned = after_e
            .strip_prefix(b"+")
            .or_else(|| after_e.strip_prefix(b"-"))
            .unwrap_or(after_e);
        let exp = digits(unsigned);
        if exp == 0 {
            return false;
        }
        s = unsigned.get(exp..).unwrap_or_default();
    }
    s.is_empty()
}

/// Whether `text` matches `literal` when each U+FFFD in `text` stands for
/// any run of characters, none included.
///
/// Runs in one pass over `text`, tracking which positions in `literal`
/// (at most a few bytes) the text read so far can reach, so a long run of
/// invalid bytes costs no more than its length.
fn matches_with_gaps(text: &[u8], literal: &[u8]) -> bool {
    const GAP: &[u8] = "\u{fffd}".as_bytes();
    // reachable[i]: the text read so far can match `literal[..i]`.
    let mut reachable = vec![false; literal.len() + 1];
    if let Some(first) = reachable.first_mut() {
        *first = true;
    }
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(GAP) {
            // A gap reaches every position at or after the first reachable.
            if let Some(lowest) = reachable.iter().position(|&r| r) {
                reachable.iter_mut().skip(lowest).for_each(|r| *r = true);
            }
            rest = after;
        } else {
            let byte = rest.first().copied();
            let mut next = vec![false; literal.len() + 1];
            for (i, &r) in reachable.iter().enumerate() {
                if r && literal.get(i).copied() == byte {
                    if let Some(slot) = next.get_mut(i + 1) {
                        *slot = true;
                    }
                }
            }
            reachable = next;
            rest = rest.get(1..).unwrap_or_default();
        }
        if !reachable.contains(&true) {
            return false;
        }
    }
    reachable.last().copied().unwrap_or(false)
}

/// The downloaded subscription as text. JSON must be UTF-8, so content
/// shaped like JSON (see [`looks_like_json`]) with bytes that are not is
/// rejected: replacing them would change a value such as a password
/// without notice, and the changed text may still read as YAML. Other
/// content, a YAML flow mapping with plain keys included, keeps the lossy
/// conversion.
fn subscription_body(bytes: Vec<u8>) -> Result<String, String> {
    match String::from_utf8(bytes) {
        Ok(body) => Ok(body),
        Err(error) => {
            let body = String::from_utf8_lossy(error.as_bytes()).into_owned();
            if looks_like_json(&body) {
                Err("The subscription content is JSON that is not valid UTF-8".to_owned())
            } else {
                Ok(body)
            }
        }
    }
}

/// The error for content that is neither a Clash config nor a node list.
const UNSUPPORTED_SUBSCRIPTION_CONTENT: &str =
    "The subscription content is neither a valid Clash YAML nor a supported node list";

/// Whether `content` is a node list, the one kind of content that is saved
/// as downloaded: it starts with an `http://` or `https://` URL (the scheme
/// in any case), and every other line that is not blank or a `#` comment
/// is a URL too (`scheme://...`, see [`is_url_line`]). Lines end where the
/// YAML parser ends them: at LF, CR, NEL, LS and PS.
///
/// Content that only starts with a URL may still be a YAML mapping
/// (`https://x: 1` is a key) followed by any keys, which must be cleaned.
/// When every line starts with a URL, every top-level key does too, so none
/// of them is a key that has to be removed.
fn is_url_list(content: &str) -> bool {
    let start = content.trim_start();
    let starts_with_scheme = |scheme: &str| {
        start
            .get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    };
    if !(starts_with_scheme("http://") || starts_with_scheme("https://")) {
        return false;
    }
    start
        .split(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .all(|line| line.is_empty() || line.starts_with('#') || is_url_line(line))
}

/// Whether a node list line is a URL: a scheme, `://` and something after
/// it. An `http` or `https` URL must also parse and name a host. Before its
/// `#` label, a URL has no YAML mapping separator (a `:` followed by a blank
/// or ending the line): `https://example.com/path: 1` is a mapping entry,
/// even though a URL parser accepts it. The node name after `#` and a
/// comment after ` #` are not checked: a separator there (`#HK: 01`) can at
/// most make the URL itself a key, which sets nothing in a config, since
/// every line of a kept list is such a URL line.
fn is_url_line(line: &str) -> bool {
    let body = line
        .split_once('#')
        .map_or(line, |(body, _)| body)
        .trim_end_matches([' ', '\t']);
    if body.ends_with(':') || body.contains(": ") || body.contains(":\t") {
        return false;
    }
    let Some((scheme, rest)) = body.split_once("://") else {
        return false;
    };
    let scheme_ok = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !scheme_ok || rest.is_empty() {
        return false;
    }
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        return url::Url::parse(body)
            .is_ok_and(|url| url.host_str().is_some_and(|h| !h.is_empty()));
    }
    true
}

/// Read a profile file dropped on the window. Only a regular file of at
/// most [`MAX_RESPONSE_SIZE`] bytes is read, the same cap a downloaded
/// subscription has; the read itself also stops past the cap, in case the
/// file grows after the size check. Returns `None` for anything else, or
/// for text that is not UTF-8.
pub(crate) fn read_dropped_profile(path: &std::path::Path) -> Option<String> {
    use std::io::Read as _;

    let metadata = std::fs::metadata(path).ok()?;
    let fits = usize::try_from(metadata.len()).is_ok_and(|len| len <= MAX_RESPONSE_SIZE);
    if !metadata.is_file() || !fits {
        return None;
    }
    let limit = u64::try_from(MAX_RESPONSE_SIZE)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_RESPONSE_SIZE {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Save a dropped profile as `name` at `target` and drop any metadata
/// still kept for that name, under the metadata lock new subscriptions use.
///
/// `name` was free when it was chosen, but the metadata can still hold an
/// entry for it (a profile deleted outside the app), and that entry would
/// make the local file look like a subscription with a URL to update from.
/// An entry spelled another way counts too when it now resolves to the
/// written file (a file system that ignores case or Unicode normalization);
/// an entry that is a symlink is a separate profile and stays. When the
/// metadata cannot be saved, the written file is removed again. With a
/// session-only key, plaintext imports choose an unreserved name instead.
pub(crate) fn save_dropped_profile(
    paths: &super::AppPaths,
    target: &std::path::Path,
    name: &str,
    content: &str,
    encrypt: bool,
) -> Result<(), String> {
    save_dropped_profile_with_key_status(
        paths,
        target,
        name,
        content,
        encrypt,
        super::crypto::is_machine_key_persisted,
    )
}

fn save_dropped_profile_with_key_status(
    paths: &super::AppPaths,
    target: &std::path::Path,
    name: &str,
    content: &str,
    encrypt: bool,
    key_persisted: impl FnOnce() -> bool,
) -> Result<(), String> {
    let _metadata_guard = lock_metadata();
    if !key_persisted() {
        if encrypt {
            return Err(
                "Cannot import an encrypted profile because the machine key could not be persisted. Repair key storage and restart Zephyr before retrying."
                    .to_owned(),
            );
        }
        let mut reservations = super::crypto::read_metadata_raw(paths)
            .and_then(|document| {
                document.map_or_else(
                    || Ok(super::crypto::ProfilesMetadata::default()),
                    |(raw, _)| serde_json::from_value(raw).map_err(|error| error.to_string()),
                )
            })
            .map_err(|error| format!("Cannot read subscription name reservations: {error}"))?;
        match std::fs::read(paths.profiles_dir.join("metadata.json.bak")) {
            Ok(bytes) => {
                let backup: super::crypto::ProfilesMetadata = serde_json::from_slice(&bytes)
                    .map_err(|error| {
                        format!("Cannot read backup subscription name reservations: {error}")
                    })?;
                reservations.configs.extend(backup.configs);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "Cannot read backup subscription name reservations: {error}"
                ));
            }
        }
        let free_name =
            dropped_profile_name_without_metadata(&paths.profiles_dir, name, &reservations);
        let free_target = paths.profiles_dir.join(free_name);
        return write_profile_file(&free_target, content, false);
    }
    // A decode failure is never evidence that a subscription name is free.
    let document = super::crypto::read_metadata_raw(paths)
        .map_err(|_invalid| "Cannot verify subscription name reservations")?;
    if document.as_ref().is_some_and(|(_, recovered)| *recovered)
        && paths
            .profiles_dir
            .join("metadata.json")
            .try_exists()
            .unwrap_or(true)
    {
        return Err("Repair subscription metadata before importing a local profile".to_owned());
    }
    if target != paths.profiles_dir.join(name)
        || !matches!(target.symlink_metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Err("Profile name is no longer available".to_owned());
    }
    write_profile_file(target, content, encrypt)?;
    if let Some((raw, recovered)) = document {
        if let Err(error) = detach_dropped_profile(paths, target, name, raw, recovered) {
            // Never expose a local file as the target of an old scheduled URL.
            return Err(match std::fs::remove_file(target) {
                Ok(()) => error,
                Err(_) => "Subscription metadata and imported file require repair".to_owned(),
            });
        }
    }
    Ok(())
}

fn detach_dropped_profile(
    paths: &super::AppPaths,
    target: &std::path::Path,
    name: &str,
    mut raw: serde_json::Value,
    recovered: bool,
) -> Result<(), String> {
    const UNKNOWN: &str = "Cannot verify subscription name reservations";
    let written = target.canonicalize().map_err(|_io| UNKNOWN)?;
    let records = raw
        .get_mut("configs")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or(UNKNOWN)?;
    let before = records.len();
    let mut aliases = Vec::new();
    for key in records.keys() {
        if key == name {
            aliases.push(key.clone());
            continue;
        }
        let path = paths.profiles_dir.join(key);
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {
                if path.canonicalize().map_err(|_io| UNKNOWN)? == written {
                    aliases.push(key.clone());
                }
            }
            Ok(_) => (), // A symlink retains its own subscription.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(_) => return Err(UNKNOWN.to_owned()),
        }
    }
    for alias in aliases {
        records.remove(&alias);
    }
    if records.len() != before || recovered {
        let bytes = serde_json::to_string_pretty(&raw).map_err(|_invalid| UNKNOWN)?;
        super::secure_io::write_file_secure_atomic(
            &paths.profiles_dir.join("metadata.json"),
            &bytes,
        )?;
    }
    // A later recovery must not pair an old backup URL with this new file.
    match std::fs::remove_file(paths.profiles_dir.join("metadata.json.bak")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(UNKNOWN.to_owned()),
    }
}

fn dropped_profile_name_without_metadata(
    profiles_dir: &std::path::Path,
    name: &str,
    metadata: &super::crypto::ProfilesMetadata,
) -> String {
    use unicode_normalization::UnicodeNormalization as _;

    // Missing entries cannot be canonicalized. Conservatively reserve their
    // Unicode/case aliases, including final sigma's shared uppercase form,
    // so importing never attaches stale subscription data.
    #[allow(clippy::iter_over_hash_type)]
    let reserved: std::collections::HashSet<String> = metadata
        .configs
        .keys()
        .map(|key| key.nfc().collect::<String>().to_uppercase())
        .collect();
    let allowed =
        |candidate: &str| !reserved.contains(&candidate.nfc().collect::<String>().to_uppercase());
    if allowed(name)
        && !name.eq_ignore_ascii_case(RUN_CONFIG_FILE_NAME)
        && !profile_entry_exists(&profiles_dir.join(name))
    {
        name.to_owned()
    } else {
        next_free_profile_name_where(profiles_dir, name, allowed)
    }
}

/// The name and text a profile file dropped on the window is saved under,
/// or `None` when the file is not a config this import takes.
///
/// `.yaml`/`.yml` files and Clash configs saved as `.json` are taken; a
/// JSON config is saved as `<stem>.yaml`. A `.json` file must be a Clash
/// config (a `proxies` or `proxy-groups` list); a YAML file is read as
/// YAML, whatever its text looks like, and any mapping is taken, as before
/// this import took JSON (a profile may hold only general settings or
/// providers). The file must parse to a mapping
/// (an empty or broken file is skipped rather than saved as `null`), and it
/// is cleaned like a downloaded subscription: short-id values are quoted
/// before parsing so a hex-like id is not read as a number, and dangerous
/// keys are removed.
pub(crate) fn dropped_profile_import(file_name: &str, content: &str) -> Option<(String, String)> {
    let path = std::path::Path::new(file_name);
    let ext = dropped_profile_extension(file_name)?;
    let (name, mut value) = match ext.as_str() {
        "yaml" | "yml" => (
            file_name.to_owned(),
            serde_yaml::from_str::<serde_yaml::Value>(&quote_short_id_values(content)).ok()?,
        ),
        "json" => (
            format!("{}.yaml", path.file_stem()?.to_str()?),
            parse_json_clash_config(content)?,
        ),
        _ => return None,
    };
    if !value.is_mapping() {
        return None;
    }
    remove_dangerous_keys(&mut value, false);
    let text = serde_yaml::to_string(&value).ok()?;
    Some((name, text))
}

/// The lowercase extension of a dropped file that may be a profile
/// (`yaml`, `yml` or `json`), or `None` for any other file, which is skipped
/// without being read.
pub(crate) fn dropped_profile_extension(file_name: &str) -> Option<String> {
    let ext = std::path::Path::new(file_name)
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    matches!(ext.as_str(), "yaml" | "yml" | "json").then_some(ext)
}

/// The file name a dropped profile is saved under in `profiles_dir`:
/// `safe_name` when it is free, otherwise the next free `-{n}` variant (see
/// [`next_free_profile_name`]). A drop adds a profile: it never replaces an
/// existing one, which may be a subscription whose next update would
/// download over the dropped content, and never takes the reserved runtime
/// config name, which the profile list hides. The caller holds the
/// profile-transform lock from this call through the write, so two drops at
/// once cannot both take the same free name.
pub(crate) fn dropped_profile_file_name(profiles_dir: &std::path::Path, safe_name: &str) -> String {
    if safe_name.eq_ignore_ascii_case(RUN_CONFIG_FILE_NAME)
        || profile_entry_exists(&profiles_dir.join(safe_name))
    {
        next_free_profile_name(profiles_dir, safe_name)
    } else {
        safe_name.to_owned()
    }
}

/// File name of the generated runtime config. It lives in the core
/// directory, and the profile list hides a profile with this name, so a
/// subscription must never be saved under it.
const RUN_CONFIG_FILE_NAME: &str = "run_config.yaml";

/// Whether a subscription may not be saved as `name` in `dir` because it is
/// the runtime config's name. A new name is compared ignoring ASCII case,
/// as on a case-insensitive volume `RUN_CONFIG.yaml` is `run_config.yaml`.
/// An update keeps working for an existing profile stored under exactly
/// that other spelling (`RUN_CONFIG.YAML` on a case-sensitive volume, saved
/// before this check ignored case); `run_config.yaml` itself, or a
/// spelling the directory does not hold, stays rejected.
fn is_reserved_subscription_name(dir: &std::path::Path, name: &str, overwrite: bool) -> bool {
    if !name.eq_ignore_ascii_case(RUN_CONFIG_FILE_NAME) {
        return false;
    }
    if !overwrite || name == RUN_CONFIG_FILE_NAME {
        return true;
    }
    let stored = std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name() == std::ffi::OsStr::new(name))
    });
    !stored
}

/// Characters Windows does not allow in file names. Control characters are
/// already rejected by the sanitizer.
const WINDOWS_INVALID_FILENAME_CHARS: [char; 7] = ['<', '>', ':', '"', '|', '?', '*'];

/// Return the name a server-suggested file name would be saved under, if it
/// can be used for a new profile on every platform.
///
/// The checks run on the sanitized name, not the raw candidate, because the
/// sanitizer percent-decodes again: a deeply encoded `%3F` or `%2F` would
/// otherwise only turn into `?` or `/` after the check. The sanitized name
/// must also be stable (sanitizing it again changes nothing), so the later
/// sanitization in the download path cannot reveal anything new. It must
/// contain no character Windows rejects and must not be the reserved
/// runtime config name.
fn usable_suggested_file_name(candidate: &str) -> Option<String> {
    use zephyr_core::config::sanitizer::sanitize_config_file_name;

    let name = sanitize_config_file_name(candidate.to_owned()).ok()?;
    let stable = sanitize_config_file_name(name.clone()).is_ok_and(|again| again == name);
    (stable
        && !name.contains(WINDOWS_INVALID_FILENAME_CHARS)
        && !name.eq_ignore_ascii_case(RUN_CONFIG_FILE_NAME))
    .then_some(name)
}

/// `name` sanitized for a profile file, if sanitizing it again leaves it
/// unchanged, so the profile list and the editor, which sanitize it again,
/// find the same file.
#[must_use]
pub fn stable_profile_file_name(name: String) -> Option<String> {
    use zephyr_core::config::sanitizer::sanitize_config_file_name;

    let safe = sanitize_config_file_name(name).ok()?;
    sanitize_config_file_name(safe.clone())
        .is_ok_and(|again| again == safe)
        .then_some(safe)
}

/// Longest file name, in bytes, that common file systems accept for a
/// single path component.
const MAX_PROFILE_FILE_NAME_BYTES: usize = 255;

/// Bytes kept free for a `-{n}` suffix: the dash plus the ten digits of
/// `u32::MAX`.
const PROFILE_SUFFIX_RESERVE_BYTES: usize = 11;

/// Whether `path` names an existing directory entry. Unlike
/// [`std::path::Path::exists`], a symlink whose target is missing counts:
/// writing over its name would replace the link.
fn profile_entry_exists(path: &std::path::Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Return `{stem}-{n}{ext}` for the smallest `n` above every numeric suffix
/// already used for `clean_name` in `profiles_dir` (starting at 1), so a new
/// subscription never overwrites an existing profile with the same name.
/// If that name is still taken (a case-variant on a case-insensitive file
/// system, or the top suffix is `u32::MAX`), the next free suffix is used.
///
/// `clean_name` must be the unsuffixed base name: passing an already
/// suffixed `name-1.yaml` yields `name-1-1.yaml`. A stem too long to take a
/// suffix within the 255-byte file name limit is cut (on a character
/// boundary) to leave room for the widest suffix; the cut is the same for
/// every call, so the suffix search stays consistent.
fn next_free_profile_name(profiles_dir: &std::path::Path, clean_name: &str) -> String {
    next_free_profile_name_where(profiles_dir, clean_name, |_| true)
}

fn next_free_profile_name_where(
    profiles_dir: &std::path::Path,
    clean_name: &str,
    allowed: impl Fn(&str) -> bool,
) -> String {
    // Strip the YAML extension case-insensitively so the collision
    // suffix lands before it (`Foo.YAML` → `Foo-1.YAML`): appending
    // after it would make `Foo.YAML-1`, whose extension is not YAML
    // and which the listing, backup, and encryption batches skip.
    // The extension keeps its original case in the result.
    let lower = clean_name.to_lowercase();
    let full_stem = if lower.ends_with(".yaml") {
        &clean_name[..clean_name.len() - 5]
    } else if lower.ends_with(".yml") {
        &clean_name[..clean_name.len() - 4]
    } else {
        clean_name
    };
    let ext = &clean_name[full_stem.len()..];
    let max_stem_bytes =
        MAX_PROFILE_FILE_NAME_BYTES.saturating_sub(ext.len() + PROFILE_SUFFIX_RESERVE_BYTES);
    let mut stem_end = full_stem.len().min(max_stem_bytes);
    while !full_stem.is_char_boundary(stem_end) {
        stem_end -= 1;
    }
    let stem = full_stem.get(..stem_end).unwrap_or(full_stem);
    let prefix = format!("{stem}-");
    let mut max_suffix = 1u32;
    for entry in std::fs::read_dir(profiles_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
    {
        if let Some(n) = entry
            .file_name()
            .to_str()
            .and_then(|entry_name| entry_name.strip_prefix(prefix.as_str()))
            .and_then(|rest| rest.strip_suffix(ext))
            .and_then(|suffix| suffix.parse::<u32>().ok())
        {
            max_suffix = max_suffix.max(n.saturating_add(1));
        }
    }
    // The scan compares names byte for byte, so on a case-insensitive file
    // system `STEM-1.yaml` still occupies `stem-1.yaml`, and a suffix of
    // `u32::MAX` saturates onto an occupied name. Confirm the pick is free
    // and otherwise take the next free suffix, wrapping to the low gaps.
    let free_name = |n: u32| {
        let name = format!("{stem}-{n}{ext}");
        (allowed(&name) && !profile_entry_exists(&profiles_dir.join(&name))).then_some(name)
    };
    (max_suffix..=u32::MAX)
        .chain(1..max_suffix)
        .find_map(free_name)
        .unwrap_or_else(|| format!("{stem}-{max_suffix}{ext}"))
}

/// Choose the file name for a newly added subscription.
///
/// Candidates are tried in priority order and the first usable one wins
/// (see `usable_suggested_file_name`):
/// 1. the server's `Content-Disposition` filename, reduced to its last
///    path component (see `disposition_profile_stem`);
/// 2. the name derived from the config's rules (computed lazily, only when
///    the header gave nothing usable).
///
/// A candidate that is unusable falls through to the next instead of
/// failing the download, since both come from the server and are only
/// naming hints. `None` means the caller keeps the user-provided name.
fn pick_new_subscription_file_name(
    disposition: Option<&str>,
    rule_name: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if let Some(name) = disposition
        .and_then(disposition_profile_stem)
        .and_then(|stem| usable_suggested_file_name(&format!("{stem}.yaml")))
    {
        return Some(name);
    }

    rule_name().and_then(|name| usable_suggested_file_name(&format!("{name}.yaml")))
}

/// Move one settings map's keys from the old spelling to the new one
/// after an overwrite changed the stored spelling (see
/// [`migrate_settings_keys_after_overwrite`]); returns whether the map
/// changed. A separate function so the two maps are borrowed one at a
/// time: holding both `&mut` borrows in one array literal does not
/// compile.
fn migrate_one_settings_map_after_overwrite(
    map: &mut std::collections::HashMap<String, String>,
    profiles_dir: &std::path::Path,
    target_resolved: &std::path::Path,
    old_name: &str,
    new_name: &str,
) -> bool {
    let mut keys: Vec<String> = map
        .keys()
        .filter(|key| {
            *key != new_name
                // The canonical check below already guarantees the key
                // resolves to this same file; a lowercase comparison
                // would additionally block NFC/NFD spellings (`to_lowercase`
                // does not normalize), while a symlink alias resolving
                // here is a different config and must not move.
                && !profiles_dir
                    .join(key)
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_symlink())
                && profiles_dir.join(key).canonicalize().ok().as_deref() == Some(target_resolved)
        })
        .cloned()
        .collect();
    // Several stale spellings can hold different selections for the
    // same file; HashMap order must not decide which one survives.
    // The spelling in effect until now holds the most recent
    // selection, so it wins; the rest fall back to sorted order.
    keys.sort();
    if let Some(pos) = keys.iter().position(|key| key == old_name) {
        keys.swap(0, pos);
    }
    let mut changed = false;
    for key in keys {
        if let Some(value) = map.remove(&key) {
            // The spelling in effect until now holds the most recent
            // selection, so it wins even over a value already stored
            // under the new spelling (that one is from an earlier era,
            // when the file last had the new spelling). A stale alias
            // never overwrites a value already under the new spelling.
            if key == old_name || !map.contains_key(new_name) {
                map.insert(new_name.to_owned(), value);
            }
            changed = true;
        }
    }
    changed
}

/// Move the proxy/group selections and `last_config` from the old
/// spelling to the new one after an overwrite changed the stored
/// spelling on a case-insensitive volume (`Work.yaml` overwritten
/// as `WORK.yaml`). Only keys that resolve to this same file move:
/// on a case-sensitive volume a differently-cased key is a different
/// profile and its selection must stay (same rule as
/// [`metadata_for_config`]). A key already under the new spelling
/// wins over a stale alias, but the spelling in effect until now
/// wins over a value already under the new spelling (that value is
/// from an earlier era, when the file last had the new spelling).
/// Best-effort: a failed settings persist only warns — the download
/// itself already succeeded.
fn migrate_settings_keys_after_overwrite(
    app: &AppHandle,
    paths: &super::AppPaths,
    old_name: &str,
    new_name: &str,
) {
    let Some(target_resolved) = paths.profiles_dir.join(new_name).canonicalize().ok() else {
        return;
    };
    let state = app.state::<crate::SettingsState>();
    let mut guard = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Persist-then-publish, like `commit_settings`: mutate a clone
    // and publish it only after the write succeeds. Mutating the live
    // settings first would leave memory on the new spelling while
    // settings.json still has the old one if the write fails.
    let mut next = guard.clone();
    // `last_config` is one slot, not a map, so it gets the same rule
    // the maps below use: migrate when it names this same file, not
    // only when it spells it exactly as `old_name` — the old spelling
    // no longer exists on disk after the rename, so the canonical
    // check below cannot see it, and the exact match stays. A symlink
    // alias is a different config and must not move, and a value
    // already under the new spelling is already there.
    let mut dirty = false;
    if let Some(lc) = next.last_config.clone() {
        if lc == old_name
            || (lc != new_name
                && !paths
                    .profiles_dir
                    .join(&lc)
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_symlink())
                && paths.profiles_dir.join(&lc).canonicalize().ok().as_deref()
                    == Some(target_resolved.as_path()))
        {
            next.last_config = Some(new_name.to_owned());
            dirty = true;
        }
    }
    dirty |= migrate_one_settings_map_after_overwrite(
        &mut next.last_proxy_selection,
        &paths.profiles_dir,
        &target_resolved,
        old_name,
        new_name,
    );
    dirty |= migrate_one_settings_map_after_overwrite(
        &mut next.primary_group_preference,
        &paths.profiles_dir,
        &target_resolved,
        old_name,
        new_name,
    );
    if dirty {
        if let Err(e) = crate::persist_settings(app, &next) {
            emit_warn!(
                Subscription,
                SUB_UPDATE_FAILED,
                "Failed to persist settings after subscription spelling change: {e}"
            );
        } else {
            *guard = next;
        }
    }
    // The guard's last use is the persist above (or the map
    // migrations when nothing is dirty): drop it explicitly
    // instead of holding the settings lock to the end of scope.
    drop(guard);

    // Sync the runtime name like the rename path does: the settings
    // above moved to the new spelling, but the core still runs the
    // old one, so a non-forced start under the new spelling would
    // treat it as a different config and restart the core. Only
    // when the runtime still points at this same file — canonicalize
    // covers any older spelling it was started under. Taking
    // CoreState under the caller's metadata lock follows the
    // rename path, which does the same.
    let mihomo = app.state::<CoreState>();
    if let Ok(mut mihomo_guard) = mihomo.0.lock() {
        if mihomo_guard.last_config_path().is_some_and(|path| {
            paths.profiles_dir.join(path).canonicalize().ok().as_deref()
                == Some(target_resolved.as_path())
        }) {
            mihomo_guard.set_last_config_path(Some(new_name.to_owned()));
        }
    };
    // The trailing semicolon is load-bearing, like the rename path's:
    // without it this `if let` is the function's tail expression, the
    // lock's temporary outlives `mihomo`, and rustc rejects it (E0597).
}

fn profile_name(safe_name: &str) -> String {
    let lower = safe_name.to_lowercase();
    if lower.ends_with(".yaml") || lower.ends_with(".yml") {
        safe_name.to_owned()
    } else {
        format!("{safe_name}.yaml")
    }
}

/// Address to pin for a subscription host that opted in to local network
/// addresses and whose direct DNS answer included a private address.
/// Synthetic fake-IP answers are skipped exactly as for a user-entered private
/// name; when a public answer precedes a private answer in the same DNS reply,
/// prefer the private answer so the direct-only pin hits the intended LAN
/// endpoint rather than the public address.
fn opted_in_private_pin(
    host: &str,
    addrs: &[std::net::SocketAddr],
    fake_ip_ranges: &zephyr_core::config::FakeIpRanges,
) -> Result<std::net::SocketAddr, String> {
    addrs
        .iter()
        .find(|addr| {
            !fake_ip_ranges.contains(addr.ip())
                && zephyr_core::config::subscription::is_private_ip(addr.ip())
        })
        .or_else(|| {
            addrs
                .iter()
                .find(|addr| !fake_ip_ranges.contains(addr.ip()))
        })
        .copied()
        .ok_or_else(|| {
            format!("Private host '{host}' resolved only to synthetic fake-IP addresses")
        })
}

struct DownloadSubOptions {
    user_agent: Option<String>,
    overwrite: bool,
    new_allow_private_network: bool,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    scheduled: Option<crate::kernel::prepared::refresh::ScheduledSave>,
}

/// A single answer. All agents use the same destination checks, private
/// network consent and cumulative deadline. This never writes profile state.
#[allow(clippy::cognitive_complexity)]
async fn download_answer(
    app: &AppHandle,
    url: &str,
    user_agent: Option<&str>,
    allow_private_network: bool,
    total_deadline: std::time::Instant,
) -> Result<(Vec<u8>, String, String, Option<String>), String> {
    crate::kernel::prepared::native::startup::require_outbound(app).await?;
    let (host, port, user_entered_private) = validate_subscription_url_basic(url)?;
    // Set when the opt-in above let this host's direct DNS answer through with
    // a private address. The download then follows the same direct-only,
    // pinned path as a user-entered private name.
    let mut opted_in_private_host = false;

    let trusted_private_literal = is_literal_private_host(&host);
    let private_suffix_host = user_entered_private && !trusted_private_literal;
    let user_entered_private_literal = trusted_private_literal;
    // `user_entered_private` also covers single-label intranet names (`nas`),
    // so `private_suffix_host` is every user-entered private NAME: resolved
    // locally, fake-IPs filtered, pinned, and direct-only.
    let has_mihomo = is_core_running(app);
    // One read of the active configuration yields both the managed proxy
    // endpoint and the active fake-IP ranges (custom `dns.fake-ip-range`
    // values), bounded by the cumulative deadline so a stalled read cannot
    // consume the tiers' budget. A failed read while the core runs fails
    // closed: a custom fake-IP range could not be recognised. With no core
    // running there is no fake-IP DNS and the built-in default ranges apply.
    let source_run = app
        .state::<CoreState>()
        .0
        .lock()
        .ok()
        .and_then(|core| core.run_ref());
    let runtime_cfg = super::fetch_util::read_active_runtime_config(
        Some(app),
        tokio::time::Instant::from_std(total_deadline),
    )
    .await;
    if runtime_cfg.is_none() && is_core_running(app) {
        return Err(
            "Could not read the running core's configuration to verify the destination".to_owned(),
        );
    }
    let fake_ip_ranges = runtime_cfg
        .as_ref()
        .map(|(_, ranges)| ranges.clone())
        .unwrap_or_default();

    // Rejected before either private-host exemption below can apply.
    // `is_literal_private_host` answers true for 198.18.0.0/15 — mihomo's default
    // fake-ip-range — so a subscription URL like `http://198.18.0.5/...` was
    // treated as a user-authorised private literal: DNS pinning was skipped
    // (`resolve_pin = None`) and the host was passed as the allowed private host,
    // which also disables `SafeDnsResolver`'s synthetic and private checks. Under
    // TUN with `enhanced-mode: fake-ip` the core then carries the connection to
    // whatever unrelated domain that synthetic address happens to be mapped to.
    // `fetch_url_content` rejects the same literal for the same reason.
    if fake_ip_ranges.contains_host_literal(&host) {
        return Err(format!(
            "Invalid URL: synthetic fake-IP address '{host}' is not a routable destination"
        ));
    }
    // The endpoint is only usable for public, non-single-label destinations.
    let proxy_tier_possible = runtime_cfg
        .as_ref()
        .and_then(|(endpoint, _)| *endpoint)
        .is_some()
        && !user_entered_private;

    // Explicit private IPs, localhost, and private-suffix names (.local/.lan/.internal, etc.)
    // retain direct-only behavior without public DNS pinning; private-suffix hosts are treated
    // as user-authorized LAN destinations and pin their resolved address directly.
    // If DNS resolution fails (e.g. host is blocked by GFW / NXDOMAIN)
    // or times out (unresponsive DNS / packet drop), record the error and bypass direct connection,
    // falling through to proxy. (Note: responses resolving to private/loopback IPs skip direct
    // tier and defer to managed core DNS verification before proxy fallback; fail closed if core is stopped.)
    let mut direct_dns_error = None;
    let resolve_pin = if user_entered_private_literal {
        None
    } else {
        let remaining = total_deadline.saturating_duration_since(std::time::Instant::now());
        if remaining < Duration::from_millis(1000) {
            if private_suffix_host {
                return Err(format!(
                    "Private host '{host}' resolution skipped due to deadline exhaustion"
                ));
            }
            direct_dns_error = Some("Skipped DNS resolution due to deadline exhaustion".to_owned());
            None
        } else {
            let dns_timeout = if has_mihomo {
                Duration::from_millis(1500).min(remaining)
            } else {
                Duration::from_millis(4000).min(remaining)
            };
            match super::fetch_util::resolve_host_addrs_before_deadline(
                &host,
                port,
                tokio::time::Instant::now() + dns_timeout,
            )
            .await
            {
                Ok(addrs) => {
                    if addrs.is_empty() {
                        if private_suffix_host {
                            return Err(format!(
                                "Private or single-label host '{host}' could not be resolved to any validated IP address"
                            ));
                        }
                        direct_dns_error =
                            Some("Could not resolve any IP address for host".to_owned());
                        None
                    } else if private_suffix_host {
                        // User-entered private-suffix hostname (.local, .lan, .internal, etc.) is an authorized
                        // direct-only LAN destination. Filter out synthetic fake-IPs before pinning.
                        let valid_addr = addrs
                            .iter()
                            .find(|addr| !fake_ip_ranges.contains(addr.ip()))
                            .copied();
                        if let Some(addr) = valid_addr {
                            Some((host.clone(), addr))
                        } else {
                            return Err(format!(
                                "Private host '{host}' resolved only to synthetic fake-IP addresses"
                            ));
                        }
                    } else {
                        match zephyr_core::config::subscription::validate_public_host_addrs_with_ranges(
                            &host, &addrs, &fake_ip_ranges,
                        ) {
                            Ok((_, Some(addr), _)) => Some((host.clone(), addr)),
                            Ok((_, None, _)) => {
                                direct_dns_error =
                                    Some("Could not resolve any IP address for host".to_owned());
                                None
                            }
                            Err(
                                zephyr_core::config::subscription::PublicHostAddrError::SsrfBlocked(
                                    _,
                                ),
                            ) if allow_private_network => {
                                // The user allowed this subscription's own host to
                                // resolve to a local network address: pin it like a
                                // user-entered private name (fake-IPs skipped).
                                opted_in_private_host = true;
                                Some((
                                    host.clone(),
                                    opted_in_private_pin(&host, &addrs, &fake_ip_ranges)?,
                                ))
                            }
                            Err(
                                zephyr_core::config::subscription::PublicHostAddrError::SsrfBlocked(
                                    e,
                                ),
                            ) => {
                                if has_mihomo {
                                    let sanitized =
                                        e.strip_prefix("SSRF protection: ").unwrap_or(&e);
                                    direct_dns_error = Some(format!(
                                        "Direct DNS returned non-public address: {sanitized}"
                                    ));
                                    None
                                } else {
                                    return Err(e);
                                }
                            }
                            Err(e) => {
                                direct_dns_error = Some(e.to_string());
                                None
                            }
                        }
                    }
                }
                Err(e) => {
                    if private_suffix_host {
                        return Err(format!(
                            "Private or single-label host '{host}' could not be resolved locally: {e}"
                        ));
                    }
                    direct_dns_error = Some(e);
                    None
                }
            }
        }
    };

    // Direct-only, with this host allowed past the private-address checks: a
    // user-entered private destination, or (#284) a host whose subscription
    // opted in and whose direct DNS answer was private. Only this host is
    // exempted; redirects elsewhere keep the full checks.
    let direct_only_private = user_entered_private || opted_in_private_host;

    let get_tier_timeout = |max_total_ms: u64, max_conn_ms: u64| -> Option<(Duration, Duration)> {
        let remaining = total_deadline.saturating_duration_since(std::time::Instant::now());
        if remaining < Duration::from_millis(500) {
            return None;
        }
        let connect_timeout = Duration::from_millis(max_conn_ms).min(remaining);
        let request_timeout = Duration::from_millis(max_total_ms).min(remaining);
        Some((connect_timeout, request_timeout))
    };

    let mut last_error = String::new();
    let mut result: Option<(Vec<u8>, String, String, Option<String>)> = None;

    // Try direct connection first (if DNS resolution didn't fail)
    // 1. For direct-only private/LAN subscriptions, proxy tiers are not attempted, so allocate a full
    //    10000ms request window (4000ms connect timeout).
    // 2. For public subscriptions with Mihomo running, allocate 5500ms request (1500ms connect) so
    //    slow direct endpoints have adequate time to respond while blocked domains fast-fail on connect (1500ms)
    //    and leave ample budget (>= 6000ms) for proxy tiers.
    // 3. When no proxy tier can actually run (core stopped, or no usable managed proxy endpoint in
    //    the running configuration), the reserved proxy budget would be wasted, so allocate the full
    //    10000ms request window (4000ms connect timeout) directly.
    // Both proxy tiers (mixed port and temporary global mode) require a usable
    // managed proxy endpoint, resolved from the single active-configuration read
    // above and gated to public, non-single-label destinations.
    let managed_proxy_endpoint = runtime_cfg.as_ref().and_then(|(endpoint, _)| *endpoint);
    let (direct_req_ms, direct_conn_ms) = if direct_only_private || !proxy_tier_possible {
        (10000, 4000)
    } else {
        (5500, 1500)
    };

    let mut is_ssrf_error = false;
    let mut direct_http_final = false;
    let direct_error = if let Some(dns_err) = direct_dns_error.as_deref() {
        Some(format!("Direct DNS: {dns_err}"))
    } else if let Some((conn_to, req_to)) = get_tier_timeout(direct_req_ms, direct_conn_ms) {
        let allowed_host = direct_only_private.then_some(host.as_str());
        let total_remaining = total_deadline.saturating_duration_since(std::time::Instant::now());
        match build_http_client_with_proxy(
            user_agent,
            resolve_pin.as_ref(),
            None,
            allowed_host,
            conn_to,
            total_remaining,
            &fake_ip_ranges,
        ) {
            Ok(client) => {
                let tier1_deadline = (std::time::Instant::now() + req_to).min(total_deadline);
                // Direct-only downloads may spend the whole budget on the body. When a
                // proxy tier can still run, keep its reserve: a direct body that stalls
                // or is throttled after the headers must not starve the fallback.
                let body_deadline = if direct_only_private || !proxy_tier_possible {
                    total_deadline
                } else {
                    total_deadline
                        .checked_sub(DIRECT_BODY_PROXY_RESERVE)
                        .map_or(tier1_deadline, |d| d.max(tier1_deadline))
                };
                match do_download_stream(
                    &client,
                    url,
                    tier1_deadline,
                    body_deadline,
                    false,
                    Some(app),
                    allowed_host,
                    &fake_ip_ranges,
                )
                .await
                {
                    Ok(data) => {
                        result = Some(data);
                        None
                    }
                    Err(DownloadStreamError::Ssrf(e)) => {
                        is_ssrf_error = true;
                        Some(format!("SSRF protection: Direct download blocked: {e}"))
                    }
                    Err(DownloadStreamError::Http(status, e)) => {
                        // A deterministic 4xx is a final origin answer; retrying
                        // through the proxy would only repeat it (matches the
                        // shared fetch path). Route-dependent statuses
                        // (403/407/408/429/451) may succeed via the proxy and
                        // keep the fallback.
                        if status.is_client_error()
                            && !super::fetch_util::is_route_dependent_status(status.as_u16())
                        {
                            direct_http_final = true;
                        }
                        Some(format!("Direct: {e}"))
                    }
                    Err(e) => Some(format!("Direct: {e}")),
                }
            }
            Err(e) => Some(format!("Direct client build: {e}")),
        }
    } else {
        Some("Direct: Skipped due to deadline exhaustion".to_owned())
    };

    if result.is_none() {
        if let Some(de) = direct_error.as_deref() {
            append_error(&mut last_error, de);
        }

        // Only public subscription URLs fall back to proxy tiers.
        // User-entered private/LAN destinations, private host suffixes (.local, .internal, etc.),
        // single-label hosts, and SSRF-blocked destinations are strictly direct-only to prevent internal SSRF via proxies.
        let mut proxy_destination_unverified = false;
        if !direct_only_private && !is_ssrf_error && !direct_http_final && proxy_tier_possible {
            let deadline = tokio::time::Instant::from_std(total_deadline);
            if let Err(e) = super::fetch_util::verify_proxy_destination(
                Some(app),
                &host,
                port,
                deadline,
                &fake_ip_ranges,
            )
            .await
            {
                match e {
                    super::fetch_util::DownloadError::Ssrf(msg)
                    | super::fetch_util::DownloadError::LocalDnsSsrf(msg) => {
                        is_ssrf_error = true;
                        append_error(&mut last_error, &msg);
                    }
                    msg @ (super::fetch_util::DownloadError::Transport(_)
                    | super::fetch_util::DownloadError::HttpStatus(..)
                    | super::fetch_util::DownloadError::SizeLimit(_)
                    | super::fetch_util::DownloadError::RouteIndependent(_)) => {
                        proxy_destination_unverified = true;
                        append_error(&mut last_error, &format!("Proxy: skipped, {msg}"));
                    }
                }
            }
            // Note on proxy-tier DNS rebinding residual risk:
            // Direct connections pin the validated IP address to eliminate DNS rebinding.
            // For Tier 2 and Tier 3 proxied requests through Mihomo's mixed port, standard HTTP/SOCKS
            // proxy semantics delegate resolution to the core to preserve remote DNS routing, virtual
            // hosting, and TLS certificate validation. The pre-connection check above via Mihomo's
            // /dns/query API validates that the domain does not resolve to private/local IP addresses
            // before the request is issued. The residual risk of a fast-flux DNS rebinding race between
            // the pre-check and Mihomo's internal connection is an accepted design trade-off for proxy
            // compatibility, bounded by Mihomo's own routing rule engine and fail-closed public validation.
        }

        if !direct_only_private
            && !is_ssrf_error
            && !direct_http_final
            && !proxy_destination_unverified
            && proxy_tier_possible
        {
            // Reuse the managed endpoint resolved before the direct tier decision.
            let mihomo_proxy_url = managed_proxy_endpoint.map(super::ProxyEndpoint::proxy_url);

            // ── Tier 2: Mihomo proxy (mixed-port) ──────────────────────────────────
            if let Some(m_url) = &mihomo_proxy_url {
                let remaining_tier2 =
                    total_deadline.saturating_duration_since(std::time::Instant::now());
                // Reserve at least 3500ms for Tier 3 (private listener)
                let rem_tier2_ms = u64::try_from(remaining_tier2.as_millis()).unwrap_or(u64::MAX);
                let usable_tier2_ms = rem_tier2_ms.saturating_sub(3500);
                let mut tier2_http_error = false;
                let mut tier2_attempted = false;
                if usable_tier2_ms >= 1000 {
                    let tier2_req_ms = usable_tier2_ms.min(4500);
                    let tier2_conn_ms = (tier2_req_ms / 2).clamp(500, 1500);
                    if let Some((conn_to, req_to)) = get_tier_timeout(tier2_req_ms, tier2_conn_ms) {
                        tier2_attempted = true;
                        let total_remaining =
                            total_deadline.saturating_duration_since(std::time::Instant::now());
                        let client_proxy = build_http_client_with_proxy(
                            user_agent,
                            None,
                            Some(m_url.clone()),
                            None,
                            conn_to,
                            total_remaining,
                            &fake_ip_ranges,
                        );
                        match client_proxy {
                            Ok(client) => {
                                let tier2_deadline =
                                    (std::time::Instant::now() + req_to).min(total_deadline);
                                match do_download_stream(
                                    &client,
                                    url,
                                    tier2_deadline,
                                    tier2_deadline,
                                    true,
                                    Some(app),
                                    None,
                                    &fake_ip_ranges,
                                )
                                .await
                                {
                                    Ok(data) => {
                                        result = Some(data);
                                    }
                                    Err(DownloadStreamError::Http(status, e)) => {
                                        if status.is_client_error() {
                                            let live_mode = get_mihomo_mode(app).await;
                                            // Same route-dependent set as the direct
                                            // tier (403/407/451 as well as the
                                            // transient 408/429): another node in
                                            // global mode may get a different answer,
                                            // unless the core is already global.
                                            let is_routable =
                                                super::fetch_util::is_route_dependent_status(
                                                    status.as_u16(),
                                                ) && live_mode
                                                    .as_deref()
                                                    .map(|m| {
                                                        m.eq_ignore_ascii_case("rule")
                                                            || m.eq_ignore_ascii_case("direct")
                                                    })
                                                    .unwrap_or(false);
                                            let is_transient = matches!(status.as_u16(), 408 | 429);
                                            if !is_routable && !is_transient {
                                                tier2_http_error = true;
                                            }
                                        }
                                        append_error(&mut last_error, &format!("Proxy: {e}"));
                                    }
                                    Err(DownloadStreamError::Ssrf(e)) => {
                                        is_ssrf_error = true;
                                        append_error(
                                            &mut last_error,
                                            &format!("Proxy SSRF blocked: {e}"),
                                        );
                                    }
                                    Err(DownloadStreamError::Transport(e)) => {
                                        if is_deterministic_download_error(&e) {
                                            tier2_http_error = true;
                                        }
                                        append_error(&mut last_error, &format!("Proxy: {e}"));
                                    }
                                }
                            }
                            Err(e) => {
                                append_error(
                                    &mut last_error,
                                    &format!("Proxy: client build failed: {e}"),
                                );
                            }
                        }
                    } else {
                        append_error(&mut last_error, "Proxy: skipped due to deadline exhaustion");
                    }
                } else {
                    append_error(
                        &mut last_error,
                        "Proxy: skipped to preserve fallback deadline",
                    );
                }

                // Only the subscription request may take the private route.
                // No global mode change or persistent user selection write.
                if result.is_none() && tier2_attempted && !tier2_http_error && !is_ssrf_error {
                    match private::download(
                        app,
                        source_run,
                        url,
                        user_agent,
                        total_deadline,
                        &fake_ip_ranges,
                    )
                    .await
                    {
                        Ok(data) => {
                            result = Some(data);
                        }
                        Err(DownloadStreamError::Ssrf(err)) => {
                            is_ssrf_error = true;
                            append_error(&mut last_error, &err);
                        }
                        Err(err) => {
                            append_error(&mut last_error, &err.to_string());
                        }
                    }
                }
            }

            // Note on Ambient / System Proxy Fallback:
            // System proxy and environment proxy fallback are intentionally excluded to reduce
            // SSRF attack surface and eliminate untrusted ambient proxy hijacking.
            // The Mihomo proxy path is trusted (user-configured and managed by this application),
            // whereas system or environment proxies can be manipulated by arbitrary local software
            // or malware. Furthermore, users running this application rely on Mihomo itself rather
            // than a separate system proxy.
        }
    }

    // Three-tier download strategy:
    // Tier 1: Direct connection with DNS pinning (SSRF protection).
    // Tier 2: Mihomo mixed-port proxy connection.
    // Tier 3: authenticated private listener, pinned to a verified remote leaf.
    //
    // System proxy fallback is intentionally removed to reduce SSRF attack surface.
    // The Mihomo proxy path is trusted (user-configured), while system proxy
    // could be set by any application/malware on the system.
    result.ok_or_else(|| {
        if !last_error.is_empty() {
            last_error
        } else if let Some(de) = direct_error {
            de
        } else if is_ssrf_error {
            "Download blocked by security policy (SSRF)".to_owned()
        } else {
            "Network error occurred during download".to_owned()
        }
    })
}

/// Download a subscription, validate and normalise its content, and save it
/// as a profile. New subscriptions (`overwrite == false`) may take their
/// file name from the server (see `pick_new_subscription_file_name`) and get
/// a numeric suffix on collision; updates always write to `name`.
#[allow(clippy::cognitive_complexity)]
async fn download_sub_inner_raw(
    app: &AppHandle,
    mut url: String,
    name: String,
    options: DownloadSubOptions,
    total_deadline: std::time::Instant,
    save_admission: std::sync::Arc<SubscriptionSaveAdmission>,
) -> Result<DownloadSubResult, String> {
    let overwrite = options.overwrite;
    let new_allow_private_network = options.new_allow_private_network;
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let (scheduled, plan_options) = (
        options.scheduled,
        DownloadSubOptions {
            scheduled: None,
            ..options
        },
    );
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let plan_options = options;
    let trimmed = url.trim();
    if trimmed.len() != url.len() {
        url = trimmed.to_owned();
    }
    let safe_name = validate_subscription_name(&name).map_err(|e| e.to_string())?;
    require_persistent_machine_key()?;
    let mut clean_name = profile_name(&safe_name);
    let host = app.clone();
    let (plan, allow_private_network) =
        tokio::task::spawn_blocking(move || answers::plan(&host, &safe_name, plan_options))
            .await
            .map_err(|_error| "Cannot load subscription preferences")??;
    let answers::Subscription {
        content,
        parsed: content_is_parsed_yaml,
        info: sub_info_header,
        url: requested_url,
        filename: disp_filename,
        report: graft,
    } = answers::fetch(&plan, total_deadline, |agent, until| {
        download_answer(app, &url, agent, allow_private_network, until)
    })
    .await?;
    let paths = ensure_app_storage(app)?;

    // Only apply enhanced naming (Content-Disposition / rules) for new subscriptions.
    // When updating (overwrite == true), always use the frontend-provided name directly.
    if !overwrite {
        if let Some(name) = pick_new_subscription_file_name(disp_filename.as_deref(), || {
            if content_may_supply_rule_name(content_is_parsed_yaml, &content) {
                extract_name_from_rules(&content)
            } else {
                None
            }
        }) {
            clean_name = name;
        }
    }

    clean_name = zephyr_core::config::sanitizer::sanitize_config_file_name(clean_name)
        .map_err(|e| e.to_string())?;
    // Keep the complete file/metadata transaction and its locks on a blocking
    // worker; cancellation of the awaiting download must not split its rollback.
    let save_app = app.clone();
    tokio::task::spawn_blocking(move || {
        // A profile saved as run_config.yaml would be hidden from the profile
        // list; reject it the same way renaming a profile to it is rejected.
        if is_reserved_subscription_name(&paths.profiles_dir, &clean_name, overwrite) {
            return Err("Cannot use reserved name 'run_config'".to_owned());
        }

        // Unsuffixed name, kept so a collision found under the lock re-picks
        // `name-2.yaml` rather than suffixing an already suffixed `name-1.yaml`.
        let base_name = clean_name.clone();

        // When overwrite is true (updating an existing subscription), write directly.
        // When false (adding a new subscription), auto-append numeric suffix to avoid collisions.
        if !overwrite && profile_entry_exists(&paths.profiles_dir.join(&clean_name)) {
            clean_name = next_free_profile_name(&paths.profiles_dir, &base_name);
        }

        let mut target_path = paths.profiles_dir.join(&clean_name);
        zephyr_core::config::sanitizer::validate_path_within_dir(&target_path, &paths.profiles_dir)
            .map_err(|e| e.to_string())?;

        let final_content = content;

        // Best-effort atomic config + metadata update (compensating transactions, not ACID):
        //   Overwrite: target -> backup, temp -> target, save_metadata, cleanup backup
        //   New:      temp -> target, save_metadata, remove target on failure
        // Crash between steps may leave a hidden `.sub-<id>.bak` copy of the old config.
        //
        // The overwrite decision is made *under* the lock to prevent TOCTOU:
        // a concurrent delete/create between the pre-lock probe and the swap
        // would either abort the update or clobber a new file with no backup.

        // Use UUID suffix to avoid conflicts from concurrent updates or crash residuals
        let unique_id = uuid::Uuid::new_v4().to_string()[..8].to_owned();
        // Opaque, hidden names for the temp file and the backup: deriving them from
        // `clean_name` overflows the 255-byte file name limit for long profile names.
        let temp_path = paths.profiles_dir.join(format!(".sub-{unique_id}.tmp"));

        // Exclude activation between the scheduler's last ownership check and
        // replacement. Never wait for a lifecycle operation under a file lock.
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let _start = scheduled.as_ref().map(|_| super::CORE_START_LOCK.try_lock())
            .transpose().map_err(|_busy| "Core changed before scheduled save")?;

        // Held from reading the encryption flag all the way through the final
        // rename, not just the temp write. Releasing it at the temp write would
        // leave a window where the `patch_settings` encryption batch reads
        // `target_path`, this rename installs the new subscription content, and the
        // batch then writes its stale copy back over it — losing the download, which
        // is the exact failure this guard prevents.
        //
        // Taken before the settings lock, matching every other profile writer.
        let transform_guard = crate::lock_profile_transform();

        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let revision = <sha2::Sha256 as sha2::Digest>::digest(final_content.as_bytes()).into();
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let mut saving = match scheduled {
            Some(grant) => grant.prepare(&save_app, &paths.profiles_dir, &clean_name, revision)
                .map_err(|_stale| "Scheduled profile changed before save")?,
            None => None,
        };

        // Write new config to temp file (encrypt if setting is enabled)
        let encrypt = {
            let settings_state = save_app.state::<crate::SettingsState>();
            let settings = settings_state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            settings.encrypt_configs
        };
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if let Some(save) = &mut saving {
            let bytes = super::crypto::encode_profile(&final_content, encrypt)?;
            save.stage(&temp_path, bytes.as_bytes()).map_err(|_error| "Cannot stage scheduled profile")?;
        } else {
            write_profile_file(&temp_path, &final_content, encrypt)?;
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        write_profile_file(&temp_path, &final_content, encrypt)?;

        // File swap + metadata RMW under lock to prevent cleanup_metadata_cache
        // from removing the metadata entry while the file is temporarily absent
        // (e.g. during overwrite, the target is briefly moved to a backup).
        let metadata_result = {
            let _guard = lock_metadata();
            let prepared_metadata = (|| {
                let (raw, _) = super::crypto::read_metadata_raw(&paths)?
                    .unwrap_or_else(|| (serde_json::json!({ "configs": {} }), false));
                let metadata: super::crypto::ProfilesMetadata =
                    serde_json::from_value(raw.clone()).map_err(|error| {
                        format!("Failed to read subscription metadata: {error}")
                    })?;
                Ok::<_, String>((raw, metadata))
            })();
            let (mut raw, mut metadata) = match prepared_metadata {
                Ok(prepared) => prepared,
                Err(error) => {
                    let _ = std::fs::remove_file(&temp_path);
                    return Err(error);
                }
            };

            // Decide overwrite-vs-new *under the lock*: the pre-lock probe can
            // be invalidated by a concurrent delete or create.
            if !overwrite && profile_entry_exists(&target_path) {
                // A config with this name was created concurrently between the
                // pre-lock collision check and here (e.g. two new downloads whose
                // server suggested the same name). Pick the next free suffix now:
                // every new download makes this check under the same lock, so the
                // name chosen here cannot be taken by another download.
                clean_name = next_free_profile_name(&paths.profiles_dir, &base_name);
                target_path = paths.profiles_dir.join(&clean_name);
                if let Err(e) = zephyr_core::config::sanitizer::validate_path_within_dir(
                    &target_path,
                    &paths.profiles_dir,
                ) {
                    let _ = std::fs::remove_file(&temp_path);
                    return Err(e.to_string());
                }
            }
            // Resolve the spelling the file actually has on disk, before
            // the swap: on a case-insensitive volume the request may differ
            // in case from the stored one. The metadata lookup below
            // resolves the spelling itself (see `metadata_for_config`),
            // but the settings keys (proxy/group selections, `last_config`)
            // are keyed by name and must be moved when the swap changes
            // the spelling.
            let stored_name = if overwrite && target_path.exists() {
                super::config_manager::actual_entry_name(&paths.profiles_dir, &clean_name)
            } else {
                clean_name.clone()
            };
            let restore_path = paths.profiles_dir.join(&stored_name);
            if let Err(error) = save_admission.begin_commit(total_deadline) {
                let _ = std::fs::remove_file(&temp_path);
                return Err(error);
            }
            let exists = target_path.exists();
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if saving.is_some() && (!exists || stored_name != clean_name) {
                let _ = std::fs::remove_file(&temp_path);
                return Err("Scheduled profile changed before replacement".to_owned());
            }
            let backup_path = if exists {
                if !overwrite {
                    // Still taken after picking a free suffix: refuse to clobber it.
                    let _ = std::fs::remove_file(&temp_path);
                    return Err(format!(
                        "A config named '{clean_name}' was created concurrently; please retry"
                    ));
                }
                let bp = paths.profiles_dir.join(format!(".sub-{unique_id}.bak"));
                #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
                let backup = std::fs::rename(&target_path, &bp);
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                let backup = match saving.as_mut() {
                    Some(save) => save.backup(&paths.profiles_dir, &clean_name, &bp),
                    None => std::fs::rename(&target_path, &bp),
                };
                backup.map_err(|e| {
                    let _ = std::fs::remove_file(&temp_path);
                    format!("Failed to backup existing config (update aborted): {e}")
                })?;
                Some(bp)
            } else {
                None
            };

            // Move temp to final path (same directory — rename is always atomic, no copy fallback)
            if let Err(e) = replace_synced(&temp_path, &target_path) {
                let _ = std::fs::remove_file(&temp_path);
                if let Some(bp) = backup_path.as_ref() {
                    // Active scheduled saves copied the original; they never
                    // displaced it. Do not overwrite it on a failed move.
                    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                    if let Some(save) = &mut saving {
                        if save.unchanged(&paths.profiles_dir).is_ok() {
                            let _ = std::fs::remove_file(bp);
                        }
                        return Err(format!("Failed to apply config file: {e}"));
                    }
                    if let Err(restore_error) = replace_synced(bp, &restore_path) {
                        return Err(format!(
                            "Failed to apply config file: {e}; failed to restore the original profile: {restore_error}. Recovery backup: {}",
                            bp.display()
                        ));
                    }
                }
                return Err(format!("Failed to apply config file: {e}"));
            }

            let metadata_commit = (|| -> Result<(), String> {
                // Preserve existing auto_update_interval, per-subscription user_agent, and
                // URL only when updating an existing subscription — avoids silently
                // resetting user-configured settings if the URL changed mid-download.
                // For new subscriptions, any pre-existing entry under `clean_name` is
                // stale (e.g. an orphaned entry left by a failed delete) and must not
                // leak into the new subscription's metadata.
                //
                // The current record is looked up by the pre-swap spelling
                // first: the swap above may have changed the on-disk spelling
                // to `clean_name`, so a lookup by `clean_name` can hit a stale
                // alias left under that spelling instead of the current record
                // — and the retain below would then delete the current record.
                // The general lookup cannot tell them apart after the swap,
                // because the on-disk spelling is now the alias's. Only when no
                // entry sits under the pre-swap spelling does the general lookup
                // run: on a case-insensitive volume the entry may sit under a
                // third spelling (neither the disk spelling nor the request
                // one), and looking it up by either alone would reset the URL,
                // interval, User-Agent, and subscription info. The fallback only
                // counts when the spelling resolves to the same file, so on a
                // case-sensitive volume a differently-cased key stays a
                // different profile's.
                let preserved_key = if overwrite {
                    if metadata.configs.contains_key(&stored_name) {
                        Some(stored_name.clone())
                    } else {
                        super::crypto::metadata_key_for_config(
                            &metadata,
                            &paths.profiles_dir,
                            &clean_name,
                        )
                        .map(str::to_owned)
                    }
                } else {
                    None
                };
                let preserved = preserved_key
                    .as_ref()
                    .and_then(|key| metadata.configs.get(key));
                let preserved_raw = preserved_key
                    .as_ref()
                    .and_then(|key| raw.get("configs").and_then(|records| records.get(key)))
                    .cloned();
                let (preserved_interval, preserved_ua, preserved_url, preserved_sub_info) = preserved
                    .map(|m| {
                        (
                            m.auto_update_interval,
                            m.user_agent.clone(),
                            m.url.clone(),
                            m.sub_info.clone(),
                        )
                    })
                    .unwrap_or_default();
                // The per-subscription private-network opt-in (#284) survives
                // updates like the interval and User-Agent; a new subscription
                // keeps the choice made when it was added.
                let preserved_allow_private_network = if overwrite {
                    preserved.is_some_and(|m| m.allow_private_network)
                } else {
                    new_allow_private_network
                };
                metadata.configs.insert(
                    clean_name.clone(),
                    super::crypto::ConfigMetadata {
                        url: Some(match preserved_url
                            .filter(|value| saved_subscription_url_readable(value))
                        {
                            Some(value) => value,
                            None => super::crypto::obfuscate_string(&requested_url)?,
                        }),
                        sub_info: if sub_info_header.is_empty() {
                            preserved_sub_info
                        } else {
                            Some(super::crypto::obfuscate_string(&sub_info_header)?)
                        },
                        last_updated: Some(
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                        ),
                        auto_update_interval: preserved_interval,
                        user_agent: preserved_ua,
                        allow_private_network: preserved_allow_private_network,
                        kernel: preserved.and_then(|m| m.kernel),
                        graft,
                        fetch_as: preserved
                            .map_or_else(super::FetchAs::default, |m| m.fetch_as),
                    },
                );
                // One record per profile: drop every other spelling that names
                // this same file, not just the stored one — an alias left over
                // from an earlier spelling would otherwise stay beside the new
                // entry, and the scheduler would download the same file twice
                // (once per key, the second from its stale URL). A key only
                // counts when it resolves to the same file (canonicalize): on
                // a case-sensitive volume a differently-cased key is a
                // different profile and its metadata must stay. A key whose
                // file cannot be resolved is kept: it may belong to a deleted
                // file, and the metadata cleanup owns stale entries.
                if overwrite {
                    let target_resolved = target_path.canonicalize().ok();
                    metadata.configs.retain(|key, _| {
                        if key == &clean_name {
                            return true;
                        }
                        // A symlink names its own profile even when it points at
                        // the target: canonicalize would follow it and delete a
                        // live subscription (the scheduler groups symlinks
                        // separately for the same reason).
                        if paths
                            .profiles_dir
                            .join(key)
                            .symlink_metadata()
                            .is_ok_and(|m| m.file_type().is_symlink())
                        {
                            return true;
                        }
                        // No lowercase pre-filter here: `to_lowercase` does no
                        // Unicode normalization, so an NFC spelling and its NFD
                        // twin lowercase to different strings and the canonical
                        // comparison below would never run for them — the very
                        // keys it could match. Canonicalize every other key
                        // instead; overwrites are rare and the metadata is small.
                        match (
                            &target_resolved,
                            paths.profiles_dir.join(key).canonicalize().ok(),
                        ) {
                            (Some(target), Some(candidate)) => target != &candidate,
                            _ => true,
                        }
                    });
                }
                let content = serialize_updated_subscription_metadata(
                    &mut raw,
                    &metadata,
                    &clean_name,
                    preserved_raw,
                )?;
                #[cfg(all(test, target_os = "linux"))]
                if save_app.try_state::<FailMetadataOnce>().is_some_and(|fault| {
                    fault.0.swap(false, std::sync::atomic::Ordering::SeqCst)
                }) {
                    return Err("Injected metadata publication failure".into());
                }
                super::secure_io::write_file_secure_atomic(
                    &paths.profiles_dir.join("metadata.json"),
                    &content,
                )?;
                super::crypto::retire_metadata_backup(&paths);
                Ok(())
            })();
            match metadata_commit {
                Ok(()) => {
                    // The swap can change the stored spelling on a
                    // case-insensitive volume (`Work.yaml` overwritten as
                    // `WORK.yaml`): move the settings keys with it, so the
                    // proxy/group selections and `last_config` do not keep
                    // pointing at the old spelling. Best-effort — the
                    // download itself already succeeded.
                    if overwrite && stored_name != clean_name {
                        migrate_settings_keys_after_overwrite(
                            &save_app,
                            &paths,
                            &stored_name,
                            &clean_name,
                        );
                    }
                    Ok(())
                }
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                Err(e) if saving.as_ref().is_some_and(|save| save.can_restore(&paths.profiles_dir).is_err()) => {
                    saving = None;
                    Err(format!("Metadata save failed: {e}; profile or backup changed, rollback refused"))
                }
                Err(e) => {
                    // Keep metadata cleanup excluded while restoring the old
                    // profile or removing a newly created one.
                    Err(rollback_profile_after_metadata_failure(
                        &target_path,
                        backup_path.as_deref(),
                        &restore_path,
                        &e,
                    ))
                }
            }
        };

        // A compensated update also installed a new file identity. Rebind
        // before another download, activation or restart can observe it.
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let refresh = saving.map(|save| {
            save.finish(&save_app, &paths.profiles_dir, metadata_result.is_ok()).map(Box::new)
        }).transpose();

        // The file swap and its rollback are both complete, so nothing left in this
        // function can put stale content at `target_path` and the batch no longer
        // needs to be kept out.
        drop(transform_guard);

        // Invalidate Prism confirmation before propagating `metadata_result?`:
        // the profile swap already happened above, so even if metadata commit
        // and rollback both fail, the new bytes may remain on disk.
        crate::prism::host::clear_combined_rebuild_confirmed();

        metadata_result?;

        // Success — clean up backup
        // (backup_path is derived from unique_id, so we can reconstruct it)
        let backup_path = paths.profiles_dir.join(format!(".sub-{unique_id}.bak"));
        if backup_path.exists() {
            let _ = std::fs::remove_file(&backup_path);
        }

        Ok(DownloadSubResult {
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            refresh: refresh.map_err(|_stale| "Scheduled profile changed after save")?,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            revision,
            graft,
            message: format!("Config saved as {clean_name}"),
            name: clean_name,
        })
    })
    .await
    .map_err(|error| format!("Subscription save task failed: {error}"))?
}

fn serialize_updated_subscription_metadata(
    raw: &mut serde_json::Value,
    metadata: &super::crypto::ProfilesMetadata,
    name: &str,
    preserved: Option<serde_json::Value>,
) -> Result<String, String> {
    let records = raw
        .get_mut("configs")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or("Metadata configs must be an object")?;
    records.retain(|key, _| metadata.configs.contains_key(key));
    let updated = metadata
        .configs
        .get(name)
        .ok_or("Updated subscription metadata is missing")?;
    let replacement = serde_json::to_value(updated).map_err(|error| error.to_string())?;
    let mut record = preserved.unwrap_or_else(|| serde_json::json!({}));
    if let (Some(original), Some(fields)) = (record.as_object_mut(), replacement.as_object()) {
        original.extend(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    } else {
        record = replacement;
    }
    records.insert(name.to_owned(), record);
    serde_json::to_string_pretty(raw).map_err(|error| error.to_string())
}

fn saved_subscription_url_readable(value: &str) -> bool {
    value.starts_with("http") || super::crypto::deobfuscate_string(value).is_ok()
}

fn rollback_profile_after_metadata_failure(
    target: &std::path::Path,
    backup: Option<&std::path::Path>,
    restore_target: &std::path::Path,
    error: &str,
) -> String {
    if let Some(backup_path) = backup {
        // Replacement rename leaves the published profile intact if the
        // backup is missing or cannot be restored. APFS may keep the replaced
        // entry's spelling, so repair that only after restoring the old bytes.
        return match replace_synced(backup_path, restore_target) {
            Ok(()) => match restore_profile_filename_spelling(restore_target) {
                Ok(()) => format!("Metadata save failed (config rolled back): {error}"),
                Err(spelling) => format!(
                    "Metadata save failed: {error}; previous profile contents were restored at {}, but its original filename could not be restored: {spelling}. Metadata may refer to a different spelling.",
                    restore_target.display()
                ),
            },
            Err(restore) => format!(
                "Metadata save failed: {error}; rollback failed: {restore}; the replacement profile was not removed at {} and its metadata may still describe the previous profile. Previous-profile backup path for recovery: {}",
                target.display(),
                backup_path.display()
            ),
        };
    }
    match std::fs::remove_file(target) {
        Ok(()) => format!("Metadata save failed (config rolled back): {error}"),
        Err(remove) if remove.kind() == std::io::ErrorKind::NotFound => {
            format!("Metadata save failed (config rolled back): {error}")
        }
        Err(remove) => format!(
            "Metadata save failed: {error}; rollback failed to remove the new profile at {}: {remove}",
            target.display()
        ),
    }
}

fn restore_profile_filename_spelling(path: &std::path::Path) -> Result<(), String> {
    let directory = path.parent().ok_or("Profile has no parent directory")?;
    let desired = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .ok_or("Profile filename is not valid UTF-8")?;
    let stored = super::config_manager::actual_entry_name(directory, desired);
    if stored != desired {
        // Rename the restored entry itself. Moving a separate backup onto it
        // can preserve the destination's old spelling on case-insensitive APFS.
        std::fs::rename(directory.join(stored), path).map_err(|error| error.to_string())?;
    }
    for entry in std::fs::read_dir(directory).map_err(|error| error.to_string())? {
        let stored_entry = entry.map_err(|error| error.to_string())?;
        if stored_entry.file_name() == std::ffi::OsStr::new(desired) {
            return Ok(());
        }
    }
    Err(format!("The directory entry is not named '{desired}'"))
}

fn log_sub_update_failure(name: &str, err: &str) {
    let code = classify_sub_error(err.to_owned());
    let redacted_err = redact_url_in_string(err.to_owned());
    crate::backend_event::emit_backend_event(&crate::backend_event::BackendEvent::error(
        crate::backend_event::BackendModule::Subscription,
        code,
        format!("Failed to update '{name}': {redacted_err}"),
    ));
}

/// Tauri command wrapper: single subscription download with rate limiting.
/// If `url` is None, the URL is resolved internally from metadata.
#[tauri::command]
pub async fn download_sub(
    app: AppHandle,
    name: String,
    url: Option<String>,
    user_agent: Option<String>,
    overwrite: Option<bool>,
    allow_private_network: Option<bool>,
    rate_limiter: State<'_, crate::RateLimiter>,
) -> Result<DownloadSubResult, String> {
    crate::rate_limit!(rate_limiter, "download_sub", 5000);
    let resolved_url = match resolve_url_from_metadata(&app, &name, url) {
        Ok(u) => u,
        Err(e) => {
            log_sub_update_failure(&name, &e);
            return Err(e);
        }
    };
    let result = download_sub_inner_with_budget(
        &app,
        resolved_url,
        name.clone(),
        DownloadSubOptions {
            user_agent,
            overwrite: overwrite.unwrap_or(false),
            new_allow_private_network: allow_private_network.unwrap_or(false),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            scheduled: None,
        },
        Duration::from_millis(25000),
    )
    .await;

    if let Err(e) = &result {
        log_sub_update_failure(&name, e);
    }

    result
}

/// Batch update result for a single subscription.
#[derive(serde::Serialize)]
pub struct BatchUpdateResult {
    pub name: String,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) graft: Option<answers::Report>,
}

/// Tauri command: batch update multiple subscriptions without per-item rate limiting.
/// Per-subscription UA (stored in metadata) takes priority over the provided global `user_agent`.
#[tauri::command]
pub async fn download_sub_batch(
    app: AppHandle,
    items: Vec<BatchUpdateItem>,
    user_agent: Option<String>,
) -> Result<Vec<BatchUpdateResult>, String> {
    let mut results = Vec::with_capacity(items.len());
    for item in items {
        let name = item.name.clone();
        let resolved_url = match resolve_url_from_metadata(&app, &name, item.url) {
            Ok(u) => u,
            Err(e) => {
                log_sub_update_failure(&name, &e);
                results.push(BatchUpdateResult {
                    name,
                    success: false,
                    graft: None,
                    error: Some(redact_url_in_string(e)),
                });
                continue;
            }
        };
        let result = download_sub_inner_with_budget(
            &app,
            resolved_url,
            name.clone(),
            DownloadSubOptions {
                user_agent: user_agent.clone(),
                overwrite: true,
                new_allow_private_network: false,
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                scheduled: None,
            },
            Duration::from_millis(25000),
        )
        .await;
        match result {
            Ok(saved) => results.push(BatchUpdateResult {
                graft: saved.graft,
                name,
                success: true,
                error: None,
            }),
            Err(e) => {
                log_sub_update_failure(&name, &e);
                results.push(BatchUpdateResult {
                    name,
                    success: false,
                    graft: None,
                    error: Some(e),
                });
            }
        }
    }
    Ok(results)
}

/// Input item for batch subscription update.
#[derive(serde::Deserialize)]
pub struct BatchUpdateItem {
    /// If None, the URL is resolved internally from metadata.
    pub url: Option<String>,
    pub name: String,
}

#[tauri::command]
pub async fn fetch_text(app: AppHandle, url: String) -> Result<String, String> {
    fetch_url_content(&url, &app).await.map_err(|e| {
        let safe_url = redact_url_in_string(url.clone());
        let safe_err = redact_url_in_string(e);
        crate::emit_error!(
            Subscription,
            SUB_NETWORK_ERROR,
            "fetch_text failed for '{safe_url}': {safe_err}"
        );
        "Network error occurred during fetch".to_owned()
    })
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod restore_live;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn subscription_save_admission_cancels_before_commit_but_keeps_started_saves() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let pending = std::sync::Arc::new(super::SubscriptionSaveAdmission::default());
        let guard = super::PendingSubscriptionSave(std::sync::Arc::clone(&pending));
        drop(guard);
        assert!(pending.begin_commit(deadline).is_err());

        let committing = std::sync::Arc::new(super::SubscriptionSaveAdmission::default());
        let active_guard = super::PendingSubscriptionSave(std::sync::Arc::clone(&committing));
        committing.begin_commit(deadline).unwrap();
        assert!(!committing.cancel_pending());
        drop(active_guard);
        assert_eq!(committing.0.load(std::sync::atomic::Ordering::SeqCst), 1);

        let expired = super::SubscriptionSaveAdmission::default();
        assert_eq!(
            expired.begin_commit(std::time::Instant::now()).unwrap_err(),
            super::SUBSCRIPTION_SAVE_TIMEOUT
        );
        assert!(expired.begin_commit(deadline).is_err());
    }

    #[tokio::test]
    async fn normal_download_and_global_exclude_each_other_through_body_and_restore() {
        use super::{admit_global_download, with_normal_download, GLOBAL_FALLBACK_ACTIVE};
        use crate::core_manager::core::{
            fetch_util::{fetch_dependency, DependencyRoute},
            ProxyEndpoint,
        };
        use futures_util::FutureExt as _;
        use std::{sync::atomic::Ordering, time::Duration};
        use tokio::{
            io::{AsyncReadExt as _, AsyncWriteExt as _},
            net::TcpListener,
            time::Instant,
        };

        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(super::GLOBAL_MODE_RESTORE_FILE);
        let controller = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = controller.local_addr().unwrap().port();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = ProxyEndpoint::http(proxy.local_addr().unwrap().port());
        let timeout = Duration::from_secs(10);
        let download = || {
            with_normal_download(Some(marker.clone()), async {
                let observed = crate::config_manager::core_reported_endpoint(port, "test-token")
                    .await
                    .flatten();
                assert!(observed == Some(endpoint));
                fetch_dependency(
                    None,
                    "http://1.1.1.1/list",
                    DependencyRoute::Proxy(endpoint),
                    Instant::now() + timeout,
                    &zephyr_core::config::FakeIpRanges::default(),
                    u64::MAX,
                )
                .await
            })
        };
        async fn request(stream: &mut tokio::net::TcpStream, prefix: &[u8]) {
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                assert!(bytes.len() < 8192);
                bytes.push(stream.read_u8().await.unwrap());
            }
            assert!(bytes.starts_with(prefix));
        }

        let (sent, headers) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut api, _) = controller.accept().await.unwrap();
            request(&mut api, b"GET /configs ").await;
            let body = format!(r#"{{"port":{}}}"#, endpoint.port);
            api.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            let (mut stream, _) = proxy.accept().await.unwrap();
            request(&mut stream, b"GET http://1.1.1.1/list ").await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na")
                .await
                .unwrap();
            sent.send(()).unwrap();
            // Cancelling with an unread response can close with RST on macOS.
            match stream.read(&mut [0]).await {
                Ok(0) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("expected the cancelled connection to close, got {other:?}"),
            }
            (controller, proxy)
        });
        let first = download().shared();
        let other = first.clone();
        let pending = tokio::select! {
            ready = tokio::time::timeout(timeout, headers) => ready.unwrap().is_ok(),
            _ = first.clone() => false,
        };
        assert!(pending);
        let mut writes = 0;
        let mut switch = |guard: tokio::sync::OwnedMutexGuard<()>| {
            writes += 1;
            GLOBAL_FALLBACK_ACTIVE.store(true, Ordering::SeqCst);
            drop(guard);
        };
        if let Ok(guard) = admit_global_download(timeout).await {
            switch(guard);
        }
        drop(first);
        assert!(admit_global_download(timeout).await.is_err());
        drop(other);
        let (controller, proxy) = tokio::time::timeout(timeout, server)
            .await
            .unwrap()
            .unwrap();
        switch(admit_global_download(timeout).await.unwrap());
        assert_eq!(writes, 1);
        let active = download().await;
        GLOBAL_FALLBACK_ACTIVE.store(false, Ordering::SeqCst);
        assert!(active.is_err());
        std::fs::write(&marker, "pending").unwrap();
        assert!(download().await.is_err());
        std::fs::remove_file(&marker).unwrap();
        assert!(with_normal_download(Some(marker), async {}).await.is_ok());
        assert!(controller.accept().now_or_never().is_none());
        assert!(proxy.accept().now_or_never().is_none());
    }

    #[test]
    fn overlay_marker_check_requires_both_paths_to_be_absent() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(super::GLOBAL_MODE_RESTORE_FILE);
        let temporary = super::restore_marker_tmp_path(&marker);
        assert!(super::require_absent_restore_markers(&marker).is_ok());
        std::fs::write(&marker, "pending").unwrap();
        assert!(super::require_absent_restore_markers(&marker).is_err());
        std::fs::remove_file(&marker).unwrap();
        std::fs::write(&temporary, "pending").unwrap();
        assert!(super::require_absent_restore_markers(&marker).is_err());
        std::fs::remove_file(&temporary).unwrap();
        std::fs::write(&marker, "").unwrap();
        assert!(super::require_absent_restore_markers(&marker).is_ok());
        std::fs::write(&temporary, "pending").unwrap();
        assert!(super::require_absent_restore_markers(&marker).is_err());
        std::fs::write(&temporary, " \n").unwrap();
        assert!(super::require_absent_restore_markers(&marker).is_ok());
        #[cfg(unix)]
        {
            let invalid_parent = dir.path().join("file");
            std::fs::write(&invalid_parent, "not a directory").unwrap();
            assert!(super::require_absent_restore_markers(&invalid_parent.join("marker")).is_err());
        }
    }

    #[test]
    fn metadata_failure_reports_successful_profile_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("profile.yaml");
        let backup = dir.path().join(".sub-test.bak");
        std::fs::write(&target, "new profile").unwrap();
        std::fs::write(&backup, "previous profile").unwrap();
        let error = super::rollback_profile_after_metadata_failure(
            &target,
            Some(&backup),
            &target,
            "metadata unavailable",
        );
        assert!(error.contains("config rolled back"));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "previous profile"
        );
        assert!(!backup.exists());
    }

    #[test]
    fn metadata_failure_preserves_replacement_when_backup_restore_fails() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("profile.yaml");
        let backup = dir.path().join(".sub-missing.bak");
        std::fs::write(&target, "new profile").unwrap();
        let error = super::rollback_profile_after_metadata_failure(
            &target,
            Some(&backup),
            &target,
            "metadata unavailable",
        );
        assert!(!error.contains("config rolled back"));
        assert!(error.contains("replacement profile was not removed"));
        assert!(error.contains("metadata may still describe the previous profile"));
        assert!(error.contains(&backup.display().to_string()));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new profile");
    }

    #[test]
    fn metadata_failure_restores_original_filename_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("Work.yaml");
        let replacement = dir.path().join("WORK.yaml");
        let backup = dir.path().join(".sub-test.bak");
        std::fs::write(&original, "previous profile").unwrap();
        if !replacement.exists() {
            return; // These spellings are different profiles on this volume.
        }
        std::fs::rename(&original, &backup).unwrap();
        std::fs::write(&replacement, "new profile").unwrap();
        let error = super::rollback_profile_after_metadata_failure(
            &replacement,
            Some(&backup),
            &original,
            "metadata unavailable",
        );
        assert!(error.contains("config rolled back"));
        assert_eq!(
            std::fs::read_to_string(&original).unwrap(),
            "previous profile"
        );
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("Work.yaml")]);
    }

    #[test]
    fn metadata_failure_reports_a_new_profile_that_cannot_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("profile.yaml");
        std::fs::create_dir(&target).unwrap();
        let error = super::rollback_profile_after_metadata_failure(
            &target,
            None,
            &target,
            "metadata unavailable",
        );
        assert!(!error.contains("config rolled back"));
        assert!(error.contains("failed to remove the new profile"));
        assert!(error.contains(&target.display().to_string()));
        assert!(target.exists());
    }

    #[test]
    fn group_switch_status_maps_answers() {
        use super::{group_switch_status_outcome, GroupSwitchFailure};
        use reqwest::StatusCode;
        assert_eq!(group_switch_status_outcome(StatusCode::NO_CONTENT), Ok(()));
        assert_eq!(
            group_switch_status_outcome(StatusCode::NOT_FOUND),
            Err(GroupSwitchFailure::Missing)
        );
        assert_eq!(
            group_switch_status_outcome(StatusCode::BAD_REQUEST),
            Err(GroupSwitchFailure::Missing)
        );
        assert_eq!(
            group_switch_status_outcome(StatusCode::INTERNAL_SERVER_ERROR),
            Err(GroupSwitchFailure::NotApplied)
        );
        assert_eq!(
            group_switch_status_outcome(StatusCode::UNAUTHORIZED),
            Err(GroupSwitchFailure::NotApplied)
        );
    }

    /// The Clash subscription BPB Worker Panel serves: `JSON.stringify(config,
    /// null, 4)` of its config builder, with WebSocket VLESS and Trojan
    /// nodes, Reality chain nodes, DNS policy, rule providers and rules.
    const BPB_CLASH_JSON: &str = include_str!("testdata/bpb_normal_clash.json");

    fn yaml_names(value: &serde_yaml::Value, key: &str) -> Vec<String> {
        value
            .get(key)
            .and_then(serde_yaml::Value::as_sequence)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("name")?.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn safe_yaml_keeps_original_bytes_only_after_sanitization() {
        let source =
            "# header\r\nproxies: [ {name: a, type: http} ]  # comment\r\nrules: [ 'MATCH,a' ]";
        assert_eq!(
            super::normalize_subscription_content(source.to_owned()),
            Ok((source.to_owned(), true))
        );
        for suffix in [
            "script: {code: unsafe}",
            "external-controller-tls: unsafe",
            "proxy-providers: {p: {type: http, path: unsafe}}",
            "<<: {script: {code: unsafe}}",
        ] {
            let (clean, parsed) =
                super::normalize_subscription_content(format!("{source}\r\n{suffix}\r\n")).unwrap();
            assert!(parsed && !clean.contains("unsafe"));
        }
    }

    #[test]
    fn test_normalize_subscription_content_converts_json_config_to_yaml() {
        use super::normalize_subscription_content;

        let source: serde_json::Value = serde_json::from_str(BPB_CLASH_JSON).unwrap();
        let (saved, parsed) = normalize_subscription_content(BPB_CLASH_JSON.to_owned()).unwrap();
        assert!(parsed);
        // Saved as block YAML, not as the JSON text.
        assert!(!saved.trim_start().starts_with('{'));
        assert!(saved.contains("\nproxies:\n"));
        assert!(saved.contains("\nproxy-groups:\n"));
        assert!(saved.contains("\nrules:\n"));

        let value: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        let source_names = |key: &str| -> Vec<String> {
            source[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["name"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(yaml_names(&value, "proxies").len(), 12);
        assert_eq!(yaml_names(&value, "proxies"), source_names("proxies"));
        assert_eq!(
            yaml_names(&value, "proxy-groups"),
            source_names("proxy-groups")
        );
        assert_eq!(
            serde_yaml::to_value(&source["rules"]).unwrap(),
            value.get("rules").cloned().unwrap()
        );

        // Values keep their JSON types: a hex-like Reality short-id stays a
        // string, ports stay numbers, and an empty string stays empty.
        let chain = &value.get("proxies").unwrap().as_sequence().unwrap()[1];
        assert_eq!(
            chain
                .get("reality-opts")
                .and_then(|opts| opts.get("short-id"))
                .and_then(serde_yaml::Value::as_str),
            Some("34010e92")
        );
        assert_eq!(
            chain.get("port").and_then(serde_yaml::Value::as_u64),
            Some(443)
        );
        assert_eq!(
            chain.get("encryption").and_then(serde_yaml::Value::as_str),
            Some("")
        );
        assert_eq!(
            chain
                .get("dialer-proxy")
                .and_then(serde_yaml::Value::as_str),
            Some("💦 1. VL - Domain : 443")
        );

        // The same sanitizing as a YAML subscription: dashboard keys and
        // rule-provider paths are removed, everything else is kept.
        assert!(value.get("external-ui").is_none());
        assert!(value.get("external-ui-url").is_none());
        assert!(value.get("external-controller-cors").is_none());
        let providers = value.get("rule-providers").unwrap().as_mapping().unwrap();
        assert_eq!(providers.len(), 5);
        for provider in providers.values() {
            assert!(provider.get("path").is_none());
            assert!(provider.get("url").is_some());
        }
        assert_eq!(
            value
                .get("dns")
                .and_then(|dns| dns.get("hosts"))
                .and_then(|hosts| hosts.get("rule-set:malware"))
                .and_then(serde_yaml::Value::as_str),
            Some("rcode://refused")
        );

        // Saving the JSON gives exactly what saving the same config written
        // as YAML gives.
        let as_yaml = serde_yaml::to_string(&source).unwrap();
        assert_eq!(
            normalize_subscription_content(as_yaml).unwrap(),
            (saved.clone(), true)
        );

        // A base64-wrapped JSON config is decoded and converted the same way.
        let encoded = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(BPB_CLASH_JSON)
        };
        assert_eq!(
            normalize_subscription_content(encoded).unwrap(),
            (saved.clone(), true)
        );

        // The converted text names a new profile like any parsed config.
        assert!(super::content_may_supply_rule_name(parsed, &saved));
    }

    #[test]
    fn test_normalize_subscription_content_decoded_config_with_odd_keys() {
        use super::normalize_subscription_content;
        // Base64 content the decoder accepted is a config, also when its
        // keys are spelled so the text markers miss them.
        let groups = "\"proxy-groups\": [{name: Auto, type: select, proxies : [DIRECT]}]\nscript: {code: x}\n";
        let encoded = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(groups)
        };
        let (saved, parsed) = normalize_subscription_content(encoded).unwrap();
        assert!(parsed);
        assert!(
            saved.contains("proxy-groups:") && !saved.contains("script"),
            "{saved}"
        );
        // The same config sent as plain YAML is accepted the same way.
        assert_eq!(
            normalize_subscription_content(groups.to_owned()),
            Ok((saved, true))
        );
        let proxies = "proxies :\n  - {name: a, type: ss, reality-opts: {short-id: 34010e92}}\nscript: {code: x}\n";
        let (saved, parsed) = normalize_subscription_content(proxies.to_owned()).unwrap();
        assert!(parsed && !saved.contains("script"), "{saved}");
        assert!(saved.contains("short-id: '34010e92'"), "{saved}");
        // A mapping without those lists is still not a subscription.
        assert!(
            normalize_subscription_content("name : x\nscript: {code: x}\n".to_owned()).is_err()
        );
    }

    #[test]
    fn test_is_url_list_unicode_line_breaks() {
        // NEL, LS and PS end lines for the YAML parser, so a key after one
        // is not part of the URL before it.
        for line_break in ["\u{85}", "\u{2028}", "\u{2029}"] {
            let body = format!("http://a:1/x:{line_break}script: {{code: x}}\n");
            assert!(!super::is_url_list(&body), "{body:?}");
            let urls = format!("https://a.example.com/x{line_break}vmess://abc\n");
            assert!(super::is_url_list(&urls), "{urls:?}");
        }
    }

    #[test]
    fn test_subscription_body_rejects_json_with_invalid_utf8() {
        use super::subscription_body;
        let mut json = br#"{"proxies": [{"name": "a", "password": "p"#.to_vec();
        json.push(0xFF);
        json.extend_from_slice(br#""}]}"#);
        assert!(subscription_body(json).is_err());
        // Also when the replaced text is no longer JSON but still YAML.
        let mut json = br#"{"proxies": ["#.to_vec();
        json.push(0xFF);
        json.extend_from_slice(b"]}");
        assert!(subscription_body(json).is_err());
        // Also when the invalid byte follows a value: read as a digit it
        // would make `00`, not JSON, but left out the body is JSON.
        let mut json = br#"{"proxies": [], "mixed-port": 0"#.to_vec();
        json.push(0xFF);
        json.extend_from_slice(b"}");
        assert!(subscription_body(json).is_err());
        // And when one body has both: an invalid byte after a number and
        // one standing in for a value.
        let mut json = br#"{"proxies": [], "mixed-port": 0"#.to_vec();
        json.push(0xFF);
        json.extend_from_slice(br#", "port": "#);
        json.push(0xFF);
        json.extend_from_slice(b"}");
        assert!(subscription_body(json).is_err());
        // Or one inside a keyword, which no repair turns back into JSON.
        let mut json = br#"{"proxies": [], "ipv6": tru"#.to_vec();
        json.push(0xFF);
        json.extend_from_slice(b"}");
        assert!(subscription_body(json).is_err());
        // A YAML flow mapping with a plain key keeps the lossy conversion.
        let mut yaml = b"{proxies: [{name: a".to_vec();
        yaml.push(0xFF);
        yaml.extend_from_slice(b"}]}");
        assert_eq!(
            subscription_body(yaml).as_deref(),
            Ok("{proxies: [{name: a\u{fffd}}]}")
        );
        // Also when only a later key is unquoted.
        let mut yaml = br#"{"mixed-port": 7890, proxies: [{name: a"#.to_vec();
        yaml.push(0xFF);
        yaml.extend_from_slice(b"}]}");
        assert!(subscription_body(yaml).is_ok());
        // Or when every key is quoted but a value is plain text.
        let mut yaml = br#"{"proxies": [{"name": a, "password": abc"#.to_vec();
        yaml.push(0xFF);
        yaml.extend_from_slice(b"}]}");
        assert_eq!(
            subscription_body(yaml).as_deref(),
            Ok("{\"proxies\": [{\"name\": a, \"password\": abc\u{fffd}}]}")
        );
        // A long run of invalid bytes is classified in one pass: no deep
        // recursion, no search over every split. Before `x` it is a plain
        // YAML scalar; between `f` and `e` it can be `false`.
        let mut long_run = b"{\"proxies\": [], \"a\": ".to_vec();
        long_run.extend(std::iter::repeat_n(0xFF_u8, 1_000_000));
        long_run.extend_from_slice(b"x}");
        assert!(subscription_body(long_run).is_ok());
        let mut long_run = b"{\"proxies\": [], \"a\": f".to_vec();
        long_run.extend(std::iter::repeat_n(0xFF_u8, 1_000_000));
        long_run.extend_from_slice(b"e}");
        assert!(subscription_body(long_run).is_err());
        // An invalid byte inside or after a JSON literal, or in place of
        // a string's opening quote, still makes it JSON, rejected.
        for body in [
            &b"{\"proxies\": [], \"mode\": \xFFrule\"}"[..],
            &b"{\"proxies\": [], \"ipv6\": fa\xFFse}"[..],
            b"{\"proxies\": [], \"ipv6\": fal\xFFse}",
            b"{\"proxies\": [], \"a\": \xFFnull}",
            b"{\"proxies\": [], \"a\": tru\xFF}",
        ] {
            assert!(subscription_body(body.to_vec()).is_err(), "{body:?}");
        }
        let mut yaml = br#"{"proxies": [], "mode": rule"#.to_vec();
        yaml.push(0xFF);
        yaml.extend_from_slice(b"}");
        assert!(subscription_body(yaml).is_ok());
        // An intact number only YAML allows (`+10`, `.5`, `1.`, `01`) is
        // YAML, so the lossy conversion stays; JSON numbers stay JSON.
        for number in ["+10", ".5", "1.", "01", "1e"] {
            let mut yaml =
                format!("{{\"proxies\": [], \"interval\": {number}, \"name\": \"caf").into_bytes();
            yaml.push(0xE9);
            yaml.extend_from_slice(b"\"}");
            assert!(subscription_body(yaml).is_ok(), "{number}");
        }
        for number in ["10", "-0.5", "1e5", "0", "2E-3"] {
            let mut json =
                format!("{{\"proxies\": [], \"interval\": {number}, \"name\": \"caf").into_bytes();
            json.push(0xE9);
            json.extend_from_slice(b"\"}");
            assert!(subscription_body(json).is_err(), "{number}");
        }
        // Other content keeps the lossy conversion.
        let mut yaml = b"proxies:\n  - name: a".to_vec();
        yaml.push(0xFF);
        assert_eq!(
            subscription_body(yaml).as_deref(),
            Ok("proxies:\n  - name: a\u{fffd}")
        );
        assert_eq!(
            subscription_body(br#"{"proxies": []}"#.to_vec()).as_deref(),
            Ok(r#"{"proxies": []}"#)
        );
    }

    #[test]
    fn test_is_url_list_rejects_mapping_separator() {
        // A line with a mapping separator before its label is a mapping
        // entry, even with a path a URL parser accepts; a label may have one.
        for not_list in [
            "https://example.com/path: 1\n",
            "https://example.com/path:\n  script: evil\n",
            "https://example.com/p:\tx\n",
            // A line that is not a URL keeps the list from being kept,
            // whatever the URL line before it holds.
            "https://a.example.com/x#HK:\n  script: evil\n",
            "https://a.example.com/x#HK: 01\nexternal-controller: 0.0.0.0:9090\n",
        ] {
            assert!(!super::is_url_list(not_list), "{not_list:?}");
        }
        for list in [
            "https://a.example.com/x\nvmess://eyJhZGQiOiIxIn0=#HK-01\n",
            "https://a.example.com/x # HK: 01\nhttp://b.example.com/y\n",
            // A `: ` in the node name is part of the name.
            "https://a.example.com/x#HK: 01\nhttp://b.example.com/y\n",
            "https://a.example.com/x\nvmess://eyJhZGQiOiIxIn0=#HK: 01\n",
            "https://a.example.com/x#HK: 01\nhttps://b.example.com/y#SG: 02\n",
            // A comment after a URL with no path.
            "https://a.example.com # HK\nhttps://b.example.com/y\n",
            "https://a.example.com\t# HK\n",
        ] {
            assert!(super::is_url_list(list), "{list:?}");
        }
    }

    #[test]
    fn test_normalize_subscription_content_keeps_other_formats() {
        use super::normalize_subscription_content;

        let yaml = "proxies:\n  - name: a\n    type: vless\n    server: a.example.com\n    port: 443\n    reality-opts:\n      short-id: 34010e92\nrules:\n  - MATCH,a\n";
        let (saved, parsed) = normalize_subscription_content(yaml.to_owned()).unwrap();
        assert!(parsed);
        let value: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        assert_eq!(
            value["proxies"][0]["reality-opts"]["short-id"].as_str(),
            Some("34010e92")
        );

        let node_list = "https://a.example.com/one\nhttps://b.example.com/two\n";
        assert_eq!(
            normalize_subscription_content(node_list.to_owned()).unwrap(),
            (node_list.to_owned(), false)
        );

        // A config without `proxies:` whose first key starts with `http` is
        // not a node list: it is parsed and cleaned like any config.
        let http_port = "http-port: 7890\nscript:\n  code: evil\nproxy-providers:\n  p:\n    type: http\n    url: https://p.example.com/list\n    path: ../../outside.yaml\nrules:\n  - MATCH,DIRECT\n";
        let (saved, parsed) = normalize_subscription_content(http_port.to_owned()).unwrap();
        assert!(parsed);
        let value: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        assert!(value.get("script").is_none(), "{saved}");
        assert!(
            value
                .get("proxy-providers")
                .and_then(|providers| providers.get("p"))
                .is_some_and(|provider| provider.get("path").is_none()),
            "{saved}"
        );
        assert_eq!(
            value.get("http-port").and_then(serde_yaml::Value::as_u64),
            Some(7890)
        );
        // One that does not parse, or is not a mapping, is rejected rather
        // than saved with its dangerous keys.
        for broken in [
            "http-port: 7890\nscript:\n  code: evil\nport: [unclosed\n",
            "httpfoo\n",
        ] {
            assert!(
                normalize_subscription_content(broken.to_owned()).is_err(),
                "{broken}"
            );
        }
        // A list of URLs is still kept as downloaded, also with other
        // schemes, blank lines and comments in it.
        for urls in [
            "https://a.example.com/x#HK-01\nhttp://b.example.com/y\n",
            "https://a.example.com/x\n\n# more\n  vmess://eyJhZGQiOiIxIn0=\n",
            "https://a.example.com/x\nvless://u@h.example.com:443#HK: 01\n",
            "https://a.example.com/x#HK: 01\nhttps://b.example.com/y#SG: 02\n",
            "https://a.example.com # HK\nhttps://b.example.com/y\n",
        ] {
            assert_eq!(
                normalize_subscription_content(urls.to_owned()).unwrap(),
                (urls.to_owned(), false),
                "{urls}"
            );
        }
        // The scheme of the first URL may be in any case.
        for urls in [
            "httpS://a.example.com/x\nHTTP://b.example.com/y\n",
            "HTTPS://a.example.com/x\rvmess://eyJhZGQiOiIxIn0=\r",
        ] {
            assert_eq!(
                normalize_subscription_content(urls.to_owned()).unwrap(),
                (urls.to_owned(), false),
                "{urls}"
            );
        }
        // A line that is not a URL makes it a config again, and an `http`
        // URL with no host is not a URL.
        for not_list in ["https://a.example.com/x\nscript: 1\n", "https://\n"] {
            assert!(!super::is_url_list(not_list), "{not_list}");
        }
        // Lines split by a bare CR are lines to YAML too: the keys after it
        // are not hidden in the first URL's line.
        let lone_cr = "https://a: 1\rscript:\r  code: evil\r";
        let (saved, parsed) = normalize_subscription_content(lone_cr.to_owned()).unwrap();
        assert!(parsed);
        let value: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        assert!(value.get("script").is_none(), "{saved}");
        // A mapping whose first key is a URL is a config, not a list: its
        // dangerous keys are removed.
        let url_key = "https://x: 1\nscript:\n  code: evil\nproxy-providers: {p: {type: http, url: https://p.example.com/l, path: ../../x.yaml}}\n";
        let (saved, parsed) = normalize_subscription_content(url_key.to_owned()).unwrap();
        assert!(parsed);
        let value: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        assert!(value.get("script").is_none(), "{saved}");
        assert!(
            value
                .get("proxy-providers")
                .and_then(|providers| providers.get("p"))
                .is_some_and(|provider| provider.get("path").is_none()),
            "{saved}"
        );

        let err = normalize_subscription_content("proxies: [unclosed".to_owned()).unwrap_err();
        assert!(
            err.starts_with("Invalid YAML structure in subscription"),
            "{err}"
        );

        // No usable nodes, even when one of the strings holds a Clash marker.
        for other in [
            r#"{"outbounds":[{"type":"direct","tag":"direct"}]}"#,
            r#"{"outbounds":[{"tag":"proxies: x"}],"script":{"code":"evil"}}"#,
            "just some text",
        ] {
            let err = normalize_subscription_content(other.to_owned()).unwrap_err();
            assert!(err.contains("neither a valid Clash YAML"), "{err}");
        }
    }

    #[test]
    fn normalize_subscription_content_accepts_only_managed_native_nodes() {
        let input =
            r#"{"outbounds":[{"type":"http","server":"node.test","server_port":80,"tag":"a"}]}"#;
        let (content, parsed) = super::normalize_subscription_content(input.to_owned()).unwrap();
        assert!(parsed);
        assert!(content.contains("x-origin: sing-box"));
        assert!(content.contains("MATCH,a"));
        assert!(!content.contains("outbounds"));
        let unsafe_input = input.replace("outbounds", "inbounds");
        assert!(super::normalize_subscription_content(unsafe_input).is_err());
    }

    #[test]
    fn test_dropped_profile_import() {
        use super::dropped_profile_import;

        // A Clash config saved as JSON is taken and saved as YAML.
        let (name, text) = dropped_profile_import("BPB-normal-clash.json", BPB_CLASH_JSON).unwrap();
        assert_eq!(name, "BPB-normal-clash.yaml");
        let (converted, _) =
            super::normalize_subscription_content(BPB_CLASH_JSON.to_owned()).unwrap();
        assert_eq!(text, converted);

        // A YAML file keeps its name, and a hex-like short-id stays a string.
        let yaml = "proxies:\n  - name: a\n    type: vless\n    reality-opts:\n      short-id: 34010e92\nexternal-ui: ui\n";
        let (name, text) = dropped_profile_import("Mine.YML", yaml).unwrap();
        assert_eq!(name, "Mine.YML");
        let value: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            value["proxies"][0]["reality-opts"]["short-id"].as_str(),
            Some("34010e92")
        );
        assert!(value.get("external-ui").is_none());

        // Files that do not parse to a config are skipped, not saved as `null`.
        for (file, content) in [
            ("broken.yaml", "proxies: [unclosed"),
            ("empty.yaml", ""),
            ("list.yaml", "- a\n- b\n"),
            ("sing-box.json", r#"{"outbounds":[]}"#),
            ("notes.txt", "proxies:\n  - name: a\n"),
            ("no-extension", "proxies: []\n"),
        ] {
            assert!(dropped_profile_import(file, content).is_none(), "{file}");
        }
    }

    #[test]
    fn test_pick_new_subscription_file_name_drops_json_extension() {
        use super::pick_new_subscription_file_name;
        assert_eq!(
            pick_new_subscription_file_name(Some("BPB-normal-clash.json"), || None),
            Some("BPB-normal-clash.yaml".to_owned())
        );
        // The reserved runtime config name in any case, which a
        // case-insensitive volume treats as the same file, is not used.
        for reserved in ["RUN_CONFIG.JSON", "Run_Config.yaml", "run_config.json"] {
            assert_eq!(
                pick_new_subscription_file_name(Some(reserved), || None),
                None,
                "{reserved}"
            );
        }
    }

    #[test]
    fn test_read_dropped_profile_caps_size() {
        use super::{read_dropped_profile, MAX_RESPONSE_SIZE};
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("a.yaml");
        std::fs::write(&small, "proxies: []\n").unwrap();
        assert_eq!(
            read_dropped_profile(&small).as_deref(),
            Some("proxies: []\n")
        );
        // A file over the download cap is not read.
        let big = dir.path().join("big.yaml");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(u64::try_from(MAX_RESPONSE_SIZE).unwrap() + 1)
            .unwrap();
        assert_eq!(read_dropped_profile(&big), None);
        // Neither is a directory, a missing file, or text that is not UTF-8.
        assert_eq!(read_dropped_profile(dir.path()), None);
        assert_eq!(read_dropped_profile(&dir.path().join("missing.yaml")), None);
        let binary = dir.path().join("bin.yaml");
        std::fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(read_dropped_profile(&binary), None);
    }

    #[test]
    fn test_reserved_subscription_name_lets_stored_spelling_update() {
        use super::is_reserved_subscription_name;

        let dir = tempfile::tempdir().unwrap();
        // New subscriptions: every spelling of run_config.yaml is reserved.
        for name in ["run_config.yaml", "RUN_CONFIG.YAML", "Run_Config.yaml"] {
            assert!(
                is_reserved_subscription_name(dir.path(), name, false),
                "{name}"
            );
        }
        assert!(!is_reserved_subscription_name(
            dir.path(),
            "sub.yaml",
            false
        ));
        // An update of a profile stored under exactly another spelling goes
        // on; the runtime file itself and spellings not stored do not.
        std::fs::write(dir.path().join("RUN_CONFIG.YAML"), "proxies: []\n").unwrap();
        std::fs::write(dir.path().join("run_config.yaml"), "mode: rule\n").unwrap();
        assert!(!is_reserved_subscription_name(
            dir.path(),
            "RUN_CONFIG.YAML",
            true
        ));
        assert!(is_reserved_subscription_name(
            dir.path(),
            "run_config.yaml",
            true
        ));
        assert!(is_reserved_subscription_name(
            dir.path(),
            "Run_Config.yaml",
            true
        ));
        assert!(!is_reserved_subscription_name(dir.path(), "sub.yaml", true));
    }

    #[test]
    fn profile_kernel_drop_cannot_inherit_a_scheduled_url_after_metadata_repair() {
        use super::super::{
            crypto, subscription_scheduler::collect_due_subscription_updates, AppPaths,
        };
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            app_data_dir: dir.path().to_owned(),
            profiles_dir: dir.path().to_owned(),
            core_dir: dir.path().to_owned(),
        };
        let path = dir.path().join("metadata.json");
        let backup = dir.path().join("metadata.json.bak");
        let target = dir.path().join("b.yaml");
        std::fs::write(dir.path().join("a.yaml"), "rules: []").unwrap();
        let mut document = serde_json::json!({"future": 7, "configs": {
            "a.yaml": {"kernel": "singbox", "url": "opaque", "future": true},
            "b.yaml": {"url":"https://example.org/stale", "auto_update_interval":300},
        }});
        let import = || {
            super::save_dropped_profile_with_key_status(
                &paths,
                &target,
                "b.yaml",
                "rules: []",
                false,
                || true,
            )
        };
        let original = document.to_string();
        std::fs::write(&path, &original).unwrap();
        std::fs::write(&backup, r#"{"configs":{}}"#).unwrap();
        assert!(import().is_err());
        assert!(!target.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(backup.exists());
        document["configs"]["a.yaml"]["kernel"] =
            serde_json::json!(zephyr_kernel::KernelKind::SingBox);
        std::fs::write(&path, document.to_string()).unwrap();
        import().unwrap();
        assert!(!backup.exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "rules: []");
        document["configs"]
            .as_object_mut()
            .unwrap()
            .remove("b.yaml");
        assert_eq!(
            crypto::read_metadata_raw(&paths).unwrap().unwrap().0,
            document
        );
        crypto::cleanup_metadata_cache(&paths);
        let metadata = crypto::load_metadata_strict(&paths).unwrap();
        assert!(collect_due_subscription_updates(&metadata, dir.path(), &None, 1000).is_empty());
    }

    #[test]
    fn test_save_dropped_profile_clears_stale_metadata() {
        use super::super::crypto::{
            load_metadata, save_metadata, ConfigMetadata, ProfilesMetadata,
        };
        use super::save_dropped_profile_with_key_status;

        let dir = tempfile::tempdir().unwrap();
        let paths = super::super::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().join("core"),
            profiles_dir: dir.path().join("profiles"),
        };
        std::fs::create_dir_all(&paths.profiles_dir).unwrap();
        // The metadata still holds an entry for a name whose file is gone,
        // and one for another profile.
        let mut metadata = ProfilesMetadata::default();
        for name in ["foo.yaml", "other.yaml"] {
            // Entry ownership is independent of encrypted URL contents.
            metadata.configs.insert(
                name.to_owned(),
                ConfigMetadata {
                    last_updated: Some(1),
                    ..Default::default()
                },
            );
        }
        save_metadata(&paths, &metadata).unwrap();

        let target = paths.profiles_dir.join("foo.yaml");
        save_dropped_profile_with_key_status(
            &paths,
            &target,
            "foo.yaml",
            "proxies: []\n",
            false,
            || true,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "proxies: []\n");
        let metadata = load_metadata(&paths);
        assert!(!metadata.configs.contains_key("foo.yaml"));
        assert!(metadata.configs.contains_key("other.yaml"));
    }

    #[test]
    fn plaintext_drop_with_session_key_preserves_legacy_metadata() {
        assert_drop_with_session_key_preserves_legacy_metadata(false);
    }

    #[test]
    fn encrypted_preference_with_session_key_preserves_legacy_metadata() {
        assert_drop_with_session_key_preserves_legacy_metadata(true);
    }

    fn assert_drop_with_session_key_preserves_legacy_metadata(encrypt: bool) {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::super::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().join("core"),
            profiles_dir: dir.path().join("profiles"),
        };
        std::fs::create_dir_all(&paths.profiles_dir).unwrap();
        let metadata_path = paths.profiles_dir.join("metadata.json");
        let legacy = serde_json::json!({"configs": {
            "foo.yaml": {"url": "https://example.com/stale"},
            "other.yaml": {"url": "https://example.com/legacy-subscription"}
        }})
        .to_string();
        std::fs::write(&metadata_path, &legacy).unwrap();
        let target = paths.profiles_dir.join("foo.yaml");
        let result = super::save_dropped_profile_with_key_status(
            &paths,
            &target,
            "foo.yaml",
            "proxies: []\n",
            encrypt,
            || false,
        );
        if encrypt {
            assert!(result
                .unwrap_err()
                .contains("machine key could not be persisted"));
            assert!(!paths.profiles_dir.join("foo-1.yaml").exists());
        } else {
            result.unwrap();
            assert_eq!(
                std::fs::read_to_string(paths.profiles_dir.join("foo-1.yaml")).unwrap(),
                "proxies: []\n"
            );
        }
        assert!(!target.exists());
        assert_eq!(std::fs::read_to_string(metadata_path).unwrap(), legacy);
    }

    #[test]
    fn session_key_import_refuses_unreadable_name_reservations() {
        for malformed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let paths = super::super::AppPaths {
                app_data_dir: dir.path().to_path_buf(),
                core_dir: dir.path().join("core"),
                profiles_dir: dir.path().join("profiles"),
            };
            std::fs::create_dir_all(&paths.profiles_dir).unwrap();
            let metadata_path = paths.profiles_dir.join("metadata.json");
            if malformed {
                std::fs::write(&metadata_path, "{broken").unwrap();
            } else {
                std::fs::create_dir(&metadata_path).unwrap();
            }
            let error = super::save_dropped_profile_with_key_status(
                &paths,
                &paths.profiles_dir.join("foo.yaml"),
                "foo.yaml",
                "proxies: []\n",
                false,
                || false,
            )
            .unwrap_err();
            assert!(error.starts_with("Cannot read subscription name reservations:"));
            assert_eq!(std::fs::read_dir(&paths.profiles_dir).unwrap().count(), 1);
        }
    }

    #[test]
    fn session_key_import_reserves_names_without_decrypting_urls() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::super::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().join("core"),
            profiles_dir: dir.path().join("profiles"),
        };
        std::fs::create_dir_all(&paths.profiles_dir).unwrap();
        let metadata_path = paths.profiles_dir.join("metadata.json");
        let original = r#"{"configs":{"FOO.yaml":{"url":"enc:unavailable-key"}}}"#;
        std::fs::write(&metadata_path, original).unwrap();
        super::save_dropped_profile_with_key_status(
            &paths,
            &paths.profiles_dir.join("foo.yaml"),
            "foo.yaml",
            "proxies: []\n",
            false,
            || false,
        )
        .unwrap();
        assert!(!paths.profiles_dir.join("foo.yaml").exists());
        assert_eq!(
            std::fs::read_to_string(paths.profiles_dir.join("foo-1.yaml")).unwrap(),
            "proxies: []\n"
        );
        assert_eq!(std::fs::read_to_string(metadata_path).unwrap(), original);
    }

    #[test]
    fn subscription_commit_preserves_unrelated_raw_ciphertext_and_unknown_fields() {
        let mut raw = serde_json::json!({"future": 7, "configs": {
            "updated.yaml": {"url": "old-opaque", "future": [3, 4],
                "graft":{"verifiedVersion":false,"variants":0,"added":0,"warning":"replay"}},
            "other.yaml": {"url": "unreadable-opaque", "sub_info": "opaque-info", "future": [1, 2]}
        }});
        let original = raw.clone();
        let mut metadata: super::super::crypto::ProfilesMetadata =
            serde_json::from_value(raw.clone()).unwrap();
        let record = metadata.configs.get_mut("updated.yaml").unwrap();
        let previous = record.graft.take().unwrap();
        assert_eq!(
            serde_json::to_value(previous).unwrap(),
            original["configs"]["updated.yaml"]["graft"]
        );
        record.last_updated = Some(42);
        let saved = super::serialize_updated_subscription_metadata(
            &mut raw,
            &metadata,
            "updated.yaml",
            Some(original["configs"]["updated.yaml"].clone()),
        )
        .unwrap();
        let document: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(document["future"], original["future"]);
        assert_eq!(
            document["configs"]["other.yaml"],
            original["configs"]["other.yaml"]
        );
        assert_eq!(document["configs"]["updated.yaml"]["url"], "old-opaque");
        assert_eq!(document["configs"]["updated.yaml"]["last_updated"], 42);
        assert!(document["configs"]["updated.yaml"]["graft"].is_null());
        assert_eq!(
            document["configs"]["updated.yaml"]["future"],
            serde_json::json!([3, 4])
        );
        let renamed = metadata.configs.remove("updated.yaml").unwrap();
        metadata.configs.insert("UPDATED.yaml".to_owned(), renamed);
        let preserved = raw["configs"]["updated.yaml"].clone();
        let moved = super::serialize_updated_subscription_metadata(
            &mut raw,
            &metadata,
            "UPDATED.yaml",
            Some(preserved),
        )
        .unwrap();
        let moved_document: serde_json::Value = serde_json::from_str(&moved).unwrap();
        assert!(moved_document["configs"].get("updated.yaml").is_none());
        assert_eq!(
            moved_document["configs"]["UPDATED.yaml"]["future"],
            serde_json::json!([3, 4])
        );
    }

    #[test]
    fn subscription_commit_overwrites_a_preserved_private_network_opt_in() {
        // Turning the #284 switch off must not leave the preserved raw `true`
        // behind: the typed record is merged over the raw one.
        let mut raw = serde_json::json!({"configs": {
            "sub.yaml": {"url": "opaque", "allow_private_network": true}
        }});
        let preserved = raw["configs"]["sub.yaml"].clone();
        let mut metadata: super::super::crypto::ProfilesMetadata =
            serde_json::from_value(raw.clone()).unwrap();
        let record = metadata.configs.get_mut("sub.yaml").unwrap();
        assert!(record.allow_private_network);
        record.allow_private_network = false;
        let saved = super::serialize_updated_subscription_metadata(
            &mut raw,
            &metadata,
            "sub.yaml",
            Some(preserved),
        )
        .unwrap();
        let document: serde_json::Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            document["configs"]["sub.yaml"]["allow_private_network"],
            serde_json::json!(false)
        );
        assert_eq!(document["configs"]["sub.yaml"]["url"], "opaque");
    }

    #[test]
    fn opted_in_private_pin_skips_fake_ips_and_keeps_lan_answers() {
        let ranges = zephyr_core::config::FakeIpRanges::default();
        let lan: std::net::SocketAddr = "192.168.1.20:443".parse().unwrap();
        let loopback: std::net::SocketAddr = "127.0.0.1:443".parse().unwrap();
        let public: std::net::SocketAddr = "93.184.216.34:443".parse().unwrap();
        let fake: std::net::SocketAddr = "198.18.0.7:443".parse().unwrap();
        // The opted-in host is pinned to its real (private) answer, never to a
        // synthetic fake-IP the core may have mapped to an unrelated domain.
        assert_eq!(
            super::opted_in_private_pin("sub.example.com", &[fake, lan], &ranges).unwrap(),
            lan
        );
        assert_eq!(
            super::opted_in_private_pin("sub.example.com", &[public, lan], &ranges).unwrap(),
            lan
        );
        assert_eq!(
            super::opted_in_private_pin("sub.example.com", &[loopback, lan], &ranges).unwrap(),
            loopback
        );
        let only_fake = super::opted_in_private_pin("sub.example.com", &[fake], &ranges);
        assert!(only_fake.unwrap_err().contains("synthetic fake-IP"));
        assert!(super::opted_in_private_pin("sub.example.com", &[], &ranges).is_err());
    }

    #[test]
    fn subscription_url_repair_distinguishes_readable_values() {
        assert!(super::saved_subscription_url_readable(
            "https://example.com/sub"
        ));
        assert!(!super::saved_subscription_url_readable(
            "not-readable-ciphertext"
        ));
    }

    #[test]
    fn session_key_import_reserves_both_valid_primary_and_backup_names() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::super::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let primary = dir.path().join("metadata.json");
        let backup = dir.path().join("metadata.json.bak");
        let saved = r#"{"configs":{"foo-1.yaml":{"url":"opaque-primary"}}}"#;
        let stale = r#"[{"FOO.yaml":{"url":"opaque-backup"}}]"#;
        std::fs::write(&primary, saved).unwrap();
        std::fs::write(&backup, stale).unwrap();
        super::save_dropped_profile_with_key_status(
            &paths,
            &dir.path().join("foo.yaml"),
            "foo.yaml",
            "proxies: []\n",
            false,
            || false,
        )
        .unwrap();
        assert!(dir.path().join("foo-2.yaml").is_file());
        assert!(!dir.path().join("foo.yaml").exists());
        assert!(!dir.path().join("foo-1.yaml").exists());
        assert_eq!(std::fs::read_to_string(primary).unwrap(), saved);
        assert_eq!(std::fs::read_to_string(backup).unwrap(), stale);
    }

    #[test]
    fn session_key_import_recovers_reservations_without_rewriting_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let paths = super::super::AppPaths {
            app_data_dir: dir.path().to_path_buf(),
            core_dir: dir.path().to_path_buf(),
            profiles_dir: dir.path().to_path_buf(),
        };
        let primary = dir.path().join("metadata.json");
        let backup = dir.path().join("metadata.json.bak");
        let saved = r#"{"configs":{"foo.yaml":{"url":"unreadable-ciphertext"}}}"#;
        std::fs::write(&primary, [0xff, 0xfe]).unwrap();
        std::fs::write(&backup, saved).unwrap();
        super::save_dropped_profile_with_key_status(
            &paths,
            &dir.path().join("foo.yaml"),
            "foo.yaml",
            "proxies: []\n",
            false,
            || false,
        )
        .unwrap();
        assert!(dir.path().join("foo-1.yaml").is_file());
        assert!(!dir.path().join("foo.yaml").exists());
        assert_eq!(std::fs::read(&primary).unwrap(), [0xff, 0xfe]);
        std::fs::remove_file(&primary).unwrap();
        super::save_dropped_profile_with_key_status(
            &paths,
            &dir.path().join("foo.yaml"),
            "foo.yaml",
            "proxies: []\n",
            false,
            || false,
        )
        .unwrap();
        assert!(!primary.exists());
        assert!(!dir.path().join("foo.yaml").exists());
        assert!(dir.path().join("foo-2.yaml").is_file());
        assert_eq!(std::fs::read_to_string(backup).unwrap(), saved);
    }

    #[test]
    fn plaintext_import_name_avoids_stale_metadata_without_rewriting_it() {
        use super::super::crypto::{ConfigMetadata, ProfilesMetadata};

        let dir = tempfile::tempdir().unwrap();
        let mut metadata = ProfilesMetadata::default();
        for name in ["foo.yaml", "FOO-1.yaml", "other.yaml"] {
            metadata.configs.insert(
                name.to_owned(),
                ConfigMetadata {
                    url: Some("https://example.com/legacy-subscription".to_owned()),
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            super::dropped_profile_name_without_metadata(dir.path(), "foo.yaml", &metadata),
            "foo-2.yaml"
        );
        std::fs::write(dir.path().join("foo-2.yaml"), "existing profile").unwrap();
        let picked =
            super::dropped_profile_name_without_metadata(dir.path(), "foo.yaml", &metadata);
        assert_eq!(picked, "foo-3.yaml");
        assert_eq!(metadata.configs.len(), 3);
        assert_eq!(
            metadata.configs.get("other.yaml").unwrap().url.as_deref(),
            Some("https://example.com/legacy-subscription")
        );
        assert_eq!(
            super::dropped_profile_name_without_metadata(dir.path(), "plain.yaml", &metadata),
            "plain.yaml"
        );
        metadata
            .configs
            .insert("οσ.yaml".to_owned(), ConfigMetadata::default());
        assert_eq!(
            super::dropped_profile_name_without_metadata(dir.path(), "ος.yaml", &metadata),
            "ος-1.yaml"
        );
    }

    #[test]
    fn test_stable_profile_file_name() {
        use super::stable_profile_file_name;
        use zephyr_core::config::sanitizer::sanitize_config_file_name;
        assert_eq!(
            stable_profile_file_name("plain.yaml".to_owned()).as_deref(),
            Some("plain.yaml")
        );
        // A name that changes again when sanitized a second time is refused.
        for name in ["a%252520.yaml", "a%2520.yaml"] {
            let once = sanitize_config_file_name(name.to_owned()).unwrap();
            let twice = sanitize_config_file_name(once.clone()).unwrap();
            assert_eq!(
                stable_profile_file_name(name.to_owned()).is_some(),
                once == twice,
                "{name}: {once} / {twice}"
            );
        }
        assert!(
            stable_profile_file_name("../x.yaml".to_owned()).is_none() || {
                let n = stable_profile_file_name("../x.yaml".to_owned()).unwrap();
                !n.contains('/') && !n.contains("..")
            }
        );
    }

    #[test]
    fn test_dropped_profile_file_name() {
        use super::dropped_profile_file_name;
        let dir = tempfile::tempdir().unwrap();
        // Only YAML and JSON files are read at all.
        assert_eq!(
            super::dropped_profile_extension("a.JSON").as_deref(),
            Some("json")
        );
        assert_eq!(super::dropped_profile_extension("movie.mp4"), None);
        assert_eq!(super::dropped_profile_extension("yaml"), None);
        // A free name is kept.
        assert_eq!(
            dropped_profile_file_name(dir.path(), "foo.yaml"),
            "foo.yaml"
        );
        // A taken name (e.g. `foo.yaml` when `foo.json` is dropped) gets
        // the next free suffix instead of being overwritten.
        std::fs::write(dir.path().join("foo.yaml"), "proxies: []\n").unwrap();
        assert_eq!(
            dropped_profile_file_name(dir.path(), "foo.yaml"),
            "foo-1.yaml"
        );
        std::fs::write(dir.path().join("foo-1.yaml"), "proxies: []\n").unwrap();
        assert_eq!(
            dropped_profile_file_name(dir.path(), "foo.yaml"),
            "foo-2.yaml"
        );
        // A symlink whose target is missing still takes its name.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("gone.yaml"), dir.path().join("link.yaml"))
                .unwrap();
            assert_eq!(
                dropped_profile_file_name(dir.path(), "link.yaml"),
                "link-1.yaml"
            );
        }
        // The generated runtime config name is never used, in any case.
        for reserved in ["run_config.yaml", "RUN_CONFIG.YAML"] {
            let name = dropped_profile_file_name(dir.path(), reserved);
            assert!(!name.eq_ignore_ascii_case("run_config.yaml"), "{name}");
        }
    }

    #[test]
    fn test_pick_new_subscription_file_name_prefers_disposition() {
        use super::pick_new_subscription_file_name;
        // The rule-derived name is not computed when the header is usable.
        let rule_name_called = std::cell::Cell::new(false);
        assert_eq!(
            pick_new_subscription_file_name(Some("sample-profile.yaml"), || {
                rule_name_called.set(true);
                Some("Sample-Group".to_owned())
            }),
            Some("sample-profile.yaml".to_owned())
        );
        assert!(!rule_name_called.get());
        // A path-like header keeps only its last component instead of
        // aborting the download (regression: "Path traversal detected").
        assert_eq!(
            pick_new_subscription_file_name(
                Some("provider.example.com/test-user@example.invalid"),
                || None
            ),
            Some("test-user@example.invalid.yaml".to_owned())
        );
    }

    #[test]
    fn test_pick_new_subscription_file_name_falls_back() {
        use super::pick_new_subscription_file_name;
        // Unusable header -> rule-derived name.
        assert_eq!(
            pick_new_subscription_file_name(Some(".."), || Some("Sample-Group".to_owned())),
            Some("Sample-Group.yaml".to_owned())
        );
        // Reserved device name from the header -> rule-derived name.
        assert_eq!(
            pick_new_subscription_file_name(Some("folder/NUL.yaml"), || Some(
                "Sample-Group".to_owned()
            )),
            Some("Sample-Group.yaml".to_owned())
        );
        // Over-long header -> rule-derived name.
        let long = "x".repeat(65);
        assert_eq!(
            pick_new_subscription_file_name(Some(&long), || Some("Sample-Group".to_owned())),
            Some("Sample-Group.yaml".to_owned())
        );
        // Unusable rule name too -> keep the user-provided name (None).
        assert_eq!(
            pick_new_subscription_file_name(Some(".."), || Some("a/b".to_owned())),
            None
        );
        // Names Windows cannot create fall back instead of failing the write.
        assert_eq!(
            pick_new_subscription_file_name(Some("folder/sample?profile.yaml"), || Some(
                "Sample-Group".to_owned()
            )),
            Some("Sample-Group.yaml".to_owned())
        );
        assert_eq!(
            pick_new_subscription_file_name(Some("sample-profile.yaml"), || None),
            Some("sample-profile.yaml".to_owned())
        );
        assert_eq!(
            pick_new_subscription_file_name(None, || Some("Sample:Group".to_owned())),
            None
        );
        // The reserved runtime config name is never picked.
        assert_eq!(
            pick_new_subscription_file_name(Some("folder/run_config.yaml"), || Some(
                "Sample-Group".to_owned()
            )),
            Some("Sample-Group.yaml".to_owned())
        );
        assert_eq!(
            pick_new_subscription_file_name(None, || Some("run_config".to_owned())),
            None
        );
        assert_eq!(pick_new_subscription_file_name(None, || None), None);
    }

    #[test]
    fn test_next_free_profile_name_skips_used_suffixes() {
        use super::next_free_profile_name;
        let dir = tempfile::tempdir().unwrap();
        // Nothing with a suffix yet -> "-1".
        std::fs::write(dir.path().join("sample-profile.yaml"), "").unwrap();
        assert_eq!(
            next_free_profile_name(dir.path(), "sample-profile.yaml"),
            "sample-profile-1.yaml"
        );
        // Goes above the highest suffix in use, keeps the extension, and
        // ignores non-numeric suffixes and other extensions.
        for used in [
            "sample-profile-1.yaml",
            "sample-profile-3.yaml",
            "sample-profile-old.yaml",
            "sample-profile-9.yml",
        ] {
            std::fs::write(dir.path().join(used), "").unwrap();
        }
        assert_eq!(
            next_free_profile_name(dir.path(), "sample-profile.yaml"),
            "sample-profile-4.yaml"
        );
        assert_eq!(
            next_free_profile_name(dir.path(), "sample-profile.yml"),
            "sample-profile-10.yml"
        );
        // The chosen name is always free.
        assert!(!dir.path().join("sample-profile-4.yaml").exists());
    }

    #[test]
    fn test_next_free_profile_name_from_base_after_concurrent_pick() {
        use super::next_free_profile_name;
        let dir = tempfile::tempdir().unwrap();
        // Two downloads both picked "sample-1.yaml" before the lock; the
        // first saved it. Re-picking from the base name gives "-2", not a
        // nested "sample-1-1.yaml".
        for used in ["sample.yaml", "sample-1.yaml"] {
            std::fs::write(dir.path().join(used), "").unwrap();
        }
        assert_eq!(
            next_free_profile_name(dir.path(), "sample.yaml"),
            "sample-2.yaml"
        );
    }

    #[test]
    fn test_next_free_profile_name_fits_file_name_limit() {
        use super::next_free_profile_name;
        let dir = tempfile::tempdir().unwrap();
        // A 255-byte name (multi-byte characters included) is valid but has
        // no room for a suffix: the stem is cut on a character boundary.
        let long = format!("{}{}.yaml", "a".repeat(50), "\u{e9}".repeat(100));
        assert_eq!(long.len(), 255);
        std::fs::write(dir.path().join(&long), "").unwrap();
        let first = next_free_profile_name(dir.path(), &long);
        assert!(first.len() <= 255, "{} bytes", first.len());
        assert!(first.ends_with("-1.yaml"));
        assert!(long.starts_with(first.trim_end_matches("-1.yaml")));
        // The cut is stable, so the next pick still sees the first suffix.
        std::fs::write(dir.path().join(&first), "").unwrap();
        let second = next_free_profile_name(dir.path(), &long);
        assert!(second.ends_with("-2.yaml"));
        assert!(second.len() <= 255);
        // Short names are never cut.
        assert_eq!(
            next_free_profile_name(dir.path(), "short.yml"),
            "short-1.yml"
        );
    }

    #[test]
    fn test_next_free_profile_name_max_suffix_wraps_to_free_gap() {
        use super::next_free_profile_name;
        let dir = tempfile::tempdir().unwrap();
        // The top suffix saturates onto an occupied name; a free low
        // suffix is used instead of failing the download.
        for used in ["sample.yaml", "sample-1.yaml", "sample-4294967295.yaml"] {
            std::fs::write(dir.path().join(used), "").unwrap();
        }
        assert_eq!(
            next_free_profile_name(dir.path(), "sample.yaml"),
            "sample-2.yaml"
        );
    }

    #[test]
    fn test_next_free_profile_name_skips_case_variant() {
        use super::next_free_profile_name;
        let dir = tempfile::tempdir().unwrap();
        for used in ["sample.yaml", "SAMPLE-1.yaml"] {
            std::fs::write(dir.path().join(used), "").unwrap();
        }
        let picked = next_free_profile_name(dir.path(), "sample.yaml");
        // On a case-insensitive file system `SAMPLE-1.yaml` occupies
        // `sample-1.yaml`, so the pick moves on; either way it is free.
        let expected = if dir.path().join("sample-1.yaml").exists() {
            "sample-2.yaml"
        } else {
            "sample-1.yaml"
        };
        assert_eq!(picked, expected);
        assert!(!dir.path().join(&picked).exists());
    }

    #[test]
    fn test_pick_new_subscription_file_name_deep_encoding_falls_back() {
        use super::pick_new_subscription_file_name;
        // Wrap `s` in `layers` extra levels of percent-encoding of its `%`.
        let encode = |s: &str, layers: usize| {
            let mut out = s.to_owned();
            for _ in 0..layers {
                out = out.replace('%', "%25");
            }
            out
        };
        // `?` hidden under six layers survives the stem reduction and only
        // appears in the final sanitization: fall back instead of failing.
        let hidden_question = encode("sample%3Fprofile.yaml", 5);
        assert_eq!(
            pick_new_subscription_file_name(Some(&hidden_question), || Some(
                "Sample-Group".to_owned()
            )),
            Some("Sample-Group.yaml".to_owned())
        );
        // A separator encoded deeper than both decoders reach is never kept
        // as a literal `%2F` prefix in the saved name.
        let hidden_slash = encode("provider.example.com%2Fsample-profile.yaml", 11);
        assert_eq!(
            pick_new_subscription_file_name(Some(&hidden_slash), || Some(
                "Sample-Group".to_owned()
            )),
            Some("Sample-Group.yaml".to_owned())
        );
        // A singly encoded name is still decoded and used as is.
        assert_eq!(
            pick_new_subscription_file_name(Some("sample%20profile.yaml"), || None),
            Some("sample profile.yaml".to_owned())
        );
    }

    #[test]
    fn test_content_may_supply_rule_name() {
        use super::{content_may_supply_rule_name, extract_name_from_rules};

        // A Clash YAML config starting with `http-port:` is parsed YAML
        // with a rules sequence, so it keeps its rule-derived name.
        let http_port_yaml = "http-port: 7890\nrules:\n  - DOMAIN-SUFFIX,example.com,Airport-1\n";
        assert!(content_may_supply_rule_name(false, http_port_yaml));
        assert_eq!(
            extract_name_from_rules(http_port_yaml),
            Some("Airport-1".to_owned())
        );

        // A genuine node list fails the parse and keeps `None`.
        let node_list = "vmess://eyJhZGQiOiIxLjIuMy40In0=\nvmess://eyJhZGQiOiI1LjYuNy44In0=\n";
        assert!(!content_may_supply_rule_name(false, node_list));

        // Content from the parse-and-reserialize branch is admitted by
        // the flag alone, whatever it looks like now.
        assert!(content_may_supply_rule_name(true, node_list));
    }
    use zephyr_core::config::subscription::{
        is_private_host, is_private_ip, quote_short_id_values, validate_public_host_addrs,
        validate_subscription_name, validate_subscription_url_with_ip,
    };

    #[test]
    fn test_downloader_tier_messages_classify_by_proxy_leg() {
        use zephyr_core::event::codes::{SUB_NETWORK_ERROR, SUB_SSRF_BLOCKED};

        // The exact shape the downloader builds when direct DNS answers with a
        // non-public address and the managed proxy then fails to connect.
        let mut acc = String::new();
        super::append_error(
            &mut acc,
            "Direct DNS: Direct DNS returned non-public address: cdn.test -> 10.0.0.1",
        );
        super::append_error(&mut acc, "Proxy: tcp connect error: Connection refused");
        assert_eq!(super::classify_sub_error(acc), SUB_NETWORK_ERROR);

        // A proxy leg that never ran keeps the direct diagnosis.
        let mut acc = String::new();
        super::append_error(
            &mut acc,
            "Direct DNS: Direct DNS returned non-public address: cdn.test -> 10.0.0.1",
        );
        super::append_error(&mut acc, "Proxy: skipped due to deadline exhaustion");
        assert_eq!(super::classify_sub_error(acc), SUB_SSRF_BLOCKED);

        // Reason text that names a timeout must not override it either.
        let mut acc = String::new();
        super::append_error(
            &mut acc,
            "Direct DNS: Direct DNS returned non-public address: cdn.test -> 10.0.0.1",
        );
        super::append_error(&mut acc, "Proxy: skipped, Request deadline exceeded");
        assert_eq!(super::classify_sub_error(acc), SUB_SSRF_BLOCKED);
    }

    #[test]
    fn test_mihomo_dns_answer_requires_verified_public_ip() {
        use super::{mihomo_dns_classify_answer, DnsAnswerVerdict};

        let public_a = serde_json::json!({
            "Answer": [{"type": 1, "data": "93.184.216.34"}]
        });
        assert_eq!(
            mihomo_dns_classify_answer(&public_a, &zephyr_core::config::FakeIpRanges::default()),
            DnsAnswerVerdict::Public
        );

        let public_aaaa = serde_json::json!({
            "Answer": [{"type": 28, "data": "2606:4700:4700::1111"}]
        });
        assert_eq!(
            mihomo_dns_classify_answer(&public_aaaa, &zephyr_core::config::FakeIpRanges::default()),
            DnsAnswerVerdict::Public
        );

        for json in [
            serde_json::json!({"Answer": [{"type": 1, "data": "10.0.0.1"}]}),
            serde_json::json!({"Answer": [{"type": 1, "data": "192.168.1.1"}]}),
            serde_json::json!({"Answer": [{"type": 1, "data": "127.0.0.1"}]}),
        ] {
            assert_eq!(
                mihomo_dns_classify_answer(&json, &zephyr_core::config::FakeIpRanges::default()),
                DnsAnswerVerdict::Private
            );
        }

        for json in [
            serde_json::json!({"Answer": []}),
            serde_json::json!({"Status": 0}),
            serde_json::json!({"Answer": [{"type": 1, "data": "not-an-ip"}]}),
        ] {
            assert_eq!(
                mihomo_dns_classify_answer(&json, &zephyr_core::config::FakeIpRanges::default()),
                DnsAnswerVerdict::Empty
            );
        }

        let fake_ip = serde_json::json!({"Answer": [{"type": 1, "data": "198.18.0.1"}]});
        assert_eq!(
            mihomo_dns_classify_answer(&fake_ip, &zephyr_core::config::FakeIpRanges::default()),
            DnsAnswerVerdict::FakeIpOnly
        );
    }

    #[test]
    fn test_is_private_ip_v4() {
        assert!(is_private_ip("10.0.0.1".parse().unwrap()));
        assert!(is_private_ip("172.16.0.1".parse().unwrap()));
        assert!(is_private_ip("192.168.1.1".parse().unwrap()));
        assert!(is_private_ip("127.0.0.1".parse().unwrap()));
        assert!(is_private_ip("169.254.1.1".parse().unwrap()));
        assert!(is_private_ip("0.0.0.0".parse().unwrap()));
        // RFC 2544 benchmarking range: reserved, never globally routable. It is also
        // Mihomo's default fake-IP range, but `is_private_ip` must reject it on
        // its own so a custom `dns.fake-ip-range` cannot make it look public.
        assert!(is_private_ip("198.18.0.1".parse().unwrap()));
        assert!(is_private_ip("198.19.255.254".parse().unwrap()));
        assert!(is_private_ip("::ffff:198.18.0.1".parse().unwrap()));
        assert!(!is_private_ip("198.17.255.255".parse().unwrap()));
        assert!(!is_private_ip("198.20.0.1".parse().unwrap()));
        // Reserved space that must never be dialled as a public destination.
        // A remote subscription server can redirect to a hostname resolving
        // into these ranges, so only the resolved address is checked.
        for ip in [
            // RFC 6598 carrier-grade NAT (Tailscale, cloud metadata).
            "100.64.0.0",
            "100.100.100.200",
            "100.127.255.255",
            // IETF protocol assignments.
            "192.0.0.1",
            // Multicast.
            "224.0.0.1",
            "239.255.255.250",
            // Reserved for future use.
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(is_private_ip(ip.parse().unwrap()), "{ip} must be blocked");
        }
        // The mapped IPv6 form goes through the same helper.
        assert!(is_private_ip("::ffff:100.100.100.200".parse().unwrap()));
        // Just outside each reserved block stays usable.
        for ip in [
            "100.63.255.255",
            "100.128.0.0",
            "192.0.1.1",
            "223.255.255.255",
        ] {
            assert!(!is_private_ip(ip.parse().unwrap()), "{ip} must stay public");
        }
        assert!(zephyr_core::config::is_mihomo_fake_ip(
            "198.18.0.1".parse().unwrap()
        ));
        assert!(!is_private_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_private_ip("1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn test_is_private_ip_v6() {
        assert!(is_private_ip("::1".parse().unwrap()));
        assert!(is_private_ip("::".parse().unwrap()));
        assert!(is_private_ip("fc00::1".parse().unwrap()));
        assert!(is_private_ip("fe80::1".parse().unwrap()));
        assert!(!is_private_ip("2001:4860:4860::8888".parse().unwrap()));
        // Multicast and documentation ranges.
        assert!(is_private_ip("ff00::1".parse().unwrap()));
        assert!(is_private_ip("2001:db8::1".parse().unwrap()));
        // IPv4-embedding prefixes must not walk past the IPv4 rules. Each of
        // these is the same destination as the blocked IPv4 address beside it,
        // so a redirect to any of them reaches the same internal host.
        for ip in [
            // NAT64 well-known prefix: 64:ff9b::a9fe:a9fe == 169.254.169.254,
            // the cloud metadata address.
            "64:ff9b::a9fe:a9fe",
            // NAT64 local-use prefix (RFC 8215), same embedded address.
            "64:ff9b:1::a9fe:a9fe",
            // IPv4-compatible (deprecated) form of the same address.
            "::a9fe:a9fe",
            // A carrier-grade NAT address, which the v4 rules now block.
            "::6440:0001",
        ] {
            assert!(is_private_ip(ip.parse().unwrap()), "{ip} must be blocked");
        }
        // The mapped form of a private v4 address stays blocked.
        assert!(is_private_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_private_ip("::ffff:10.0.0.1".parse().unwrap()));
        // Embedding prefixes carrying a genuinely public address stay usable,
        // so the rule rejects the destination and not the notation.
        assert!(!is_private_ip("::ffff:8.8.8.8".parse().unwrap()));
        assert!(!is_private_ip("64:ff9b::808:808".parse().unwrap()));
    }

    #[test]
    fn test_is_private_host() {
        // Allowed local hostname patterns
        assert!(is_private_host("localhost"));
        assert!(is_private_host("my.localhost"));
        assert!(is_private_host("my.local"));
        // Private IPs
        assert!(is_private_host("127.0.0.1"));
        assert!(is_private_host("10.0.0.1"));
        assert!(is_private_host("192.168.1.1"));
        // NOT allowed: IANA reserved domains (stricter policy)
        assert!(!is_private_host("my.test"));
        assert!(!is_private_host("my.example"));
        assert!(!is_private_host("my.invalid"));
        // Public domains
        assert!(!is_private_host("example.com"));
        assert!(!is_private_host("8.8.8.8"));
    }

    #[test]
    fn test_validate_subscription_name() {
        assert!(validate_subscription_name("my-config").is_ok());
        assert!(validate_subscription_name("config.yaml").is_ok());
        assert!(validate_subscription_name("").is_err());
        assert!(validate_subscription_name("../etc/passwd").is_err());
        assert!(validate_subscription_name("foo/bar").is_err());
        assert!(validate_subscription_name("foo\\bar").is_err());
        assert!(validate_subscription_name("a\0b").is_err());
    }

    #[test]
    fn test_validate_private_ip_allowed() {
        let result = validate_subscription_url_with_ip("http://192.168.1.2/sub");
        assert!(result.is_ok());
        let (host, resolved_addr, user_entered_private) = result.unwrap();
        assert_eq!(host, "192.168.1.2");
        assert!(
            resolved_addr.is_none(),
            "private host should not return a resolved addr"
        );
        assert!(user_entered_private);
    }

    #[test]
    fn test_validate_127001_allowed() {
        let result = validate_subscription_url_with_ip("http://127.0.0.1:8080/sub");
        assert!(result.is_ok());
        let (_, resolved_addr, user_entered_private) = result.unwrap();
        assert!(resolved_addr.is_none());
        assert!(user_entered_private);
    }

    #[test]
    fn test_validate_10_x_allowed() {
        let result = validate_subscription_url_with_ip("http://10.0.0.5/sub");
        assert!(result.is_ok());
        let (_, _, user_entered_private) = result.unwrap();
        assert!(user_entered_private);
    }

    #[test]
    fn test_validate_localhost_allowed() {
        let result = validate_subscription_url_with_ip("http://localhost/sub");
        assert!(result.is_ok());
        let (_, resolved_addr, user_entered_private) = result.unwrap();
        assert!(resolved_addr.is_none());
        assert!(user_entered_private);
    }

    #[test]
    fn test_validate_public_ip_returns_pin() {
        let result = validate_subscription_url_with_ip("http://8.8.8.8/sub");
        assert!(result.is_ok());
        let (host, resolved_addr, user_entered_private) = result.unwrap();
        assert_eq!(host, "8.8.8.8");
        assert!(
            resolved_addr.is_some(),
            "public IP should return a resolved addr for pinning"
        );
        assert!(!user_entered_private);
    }

    #[test]
    fn test_validate_invalid_schemes_rejected() {
        assert!(validate_subscription_url_with_ip("ftp://192.168.1.1/sub").is_err());
        assert!(validate_subscription_url_with_ip("file:///etc/passwd").is_err());
        assert!(validate_subscription_url_with_ip("javascript:alert(1)").is_err());
    }

    #[test]
    fn test_validate_no_host_rejected() {
        assert!(validate_subscription_url_with_ip("http:///sub").is_err());
    }

    #[test]
    fn test_public_host_with_public_ip_allowed() {
        let addrs: Vec<std::net::SocketAddr> = vec!["1.2.3.4:80".parse().unwrap()];
        let result = validate_public_host_addrs("example.com", &addrs);
        assert!(result.is_ok());
        let (_, resolved_addr, user_entered_private) = result.unwrap();
        assert!(resolved_addr.is_some());
        assert!(!user_entered_private);
    }

    #[test]
    fn test_public_host_resolving_to_private_ip_rejected() {
        let addrs: Vec<std::net::SocketAddr> = vec!["192.168.1.1:80".parse().unwrap()];
        let result = validate_public_host_addrs("attacker.com", &addrs);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            zephyr_core::config::PublicHostAddrError::SsrfBlocked(_)
        ));
    }

    #[test]
    fn test_public_host_resolving_to_loopback_rejected() {
        let addrs: Vec<std::net::SocketAddr> = vec!["127.0.0.1:80".parse().unwrap()];
        let result = validate_public_host_addrs("evil.com", &addrs);
        assert!(result.is_err());
    }

    #[test]
    fn test_public_host_resolving_to_link_local_rejected() {
        let addrs: Vec<std::net::SocketAddr> = vec!["169.254.1.1:80".parse().unwrap()];
        let result = validate_public_host_addrs("evil.com", &addrs);
        assert!(result.is_err());
    }

    #[test]
    fn test_public_host_mixed_ips_rejected() {
        let addrs: Vec<std::net::SocketAddr> = vec![
            "1.2.3.4:80".parse().unwrap(),
            "192.168.1.1:80".parse().unwrap(),
        ];
        let result = validate_public_host_addrs("dual-homed.com", &addrs);
        assert!(result.is_err());
    }

    #[test]
    fn test_public_host_empty_addrs_rejected() {
        let addrs: Vec<std::net::SocketAddr> = vec![];
        let result = validate_public_host_addrs("empty.com", &addrs);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            zephyr_core::config::PublicHostAddrError::NoAddresses(_)
        ));
    }

    #[test]
    fn test_quote_short_id_values_simple() {
        let yaml = r"short-id: abc123";
        let result = quote_short_id_values(yaml);
        assert_eq!(result, r#"short-id: "abc123""#);
    }

    #[test]
    fn test_quote_short_id_values_hex_like() {
        let yaml = r"short-id: 34010e92";
        let result = quote_short_id_values(yaml);
        assert_eq!(result, r#"short-id: "34010e92""#);
    }

    #[test]
    fn test_quote_short_id_values_already_quoted() {
        let yaml = r#"short-id: "abc123""#;
        let result = quote_short_id_values(yaml);
        assert_eq!(result, r#"short-id: "abc123""#);
    }

    #[test]
    fn test_quote_short_id_values_nested() {
        let yaml = r#"
proxies:
  - name: "test"
    reality-opts:
      short-id: 34010e92
"#;
        let result = quote_short_id_values(yaml);
        assert!(result.contains(r#"short-id: "34010e92""#));
    }

    #[test]
    fn test_quote_short_id_values_multiple() {
        let yaml = r#"
proxies:
  - name: "p1"
    reality-opts:
      short-id: 03E60665
  - name: "p2"
    reality-opts:
      short-id: 34010e92
"#;
        let result = quote_short_id_values(yaml);
        assert!(result.contains(r#"short-id: "03E60665""#));
        assert!(result.contains(r#"short-id: "34010e92""#));
    }

    #[test]
    fn test_quote_short_id_values_preserves_original() {
        let yaml = r"short-id: 34010e92";
        let quoted = quote_short_id_values(yaml);
        let value: serde_yaml::Value = serde_yaml::from_str(&quoted).unwrap();
        assert_eq!(value.get("short-id").unwrap().as_str(), Some("34010e92"));
    }

    #[test]
    fn test_quote_short_id_values_roundtrip() {
        let yaml = r#"
proxies:
  - name: "test"
    reality-opts:
      short-id: 34010e92
"#;
        let quoted = quote_short_id_values(yaml);
        let value: serde_yaml::Value = serde_yaml::from_str(&quoted).unwrap();
        let serialized = serde_yaml::to_string(&value).unwrap();
        let reparsed: serde_yaml::Value = serde_yaml::from_str(&serialized).unwrap();
        let proxy = reparsed
            .get("proxies")
            .unwrap()
            .as_sequence()
            .unwrap()
            .first()
            .unwrap();
        let short_id = proxy.get("reality-opts").unwrap().get("short-id").unwrap();
        assert_eq!(short_id.as_str(), Some("34010e92"));
    }

    #[test]
    fn test_quote_short_id_values_no_false_match() {
        let yaml = r"not-short-id: 443";
        let result = quote_short_id_values(yaml);
        assert_eq!(result, r"not-short-id: 443");
    }

    #[test]
    fn test_quote_short_id_values_with_indent() {
        let yaml = "    short-id: 34010e92\n";
        let result = quote_short_id_values(yaml);
        assert!(result.contains(r#"short-id: "34010e92""#));
    }

    #[test]
    fn subscription_adoption_survives_missing_replies_and_cancellation() {
        let origin = super::RestoreOrigin {
            run: super::RunRef::new(2, 3),
            mode_generation: Some(8),
            node_generation: Some(12),
            mode_switched: true,
        };
        for (mode, node, keep_mode, keep_node) in [
            (8, 12, true, true),
            (8, 13, true, false),
            (9, 12, false, true),
            (9, 13, false, false),
        ] {
            let current = super::RestoreOrigin {
                mode_generation: Some(mode),
                node_generation: Some(node),
                ..origin
            };
            let mut restore_mode = Some("rule".to_owned());
            let mut restore_node = Some("DIRECT".to_owned());
            // No controller reply during inline or Drop cleanup. The same
            // authority must still hold at the next reconciliation.
            for attempt in 0..3 {
                let changed =
                    origin.discard_superseded(current, &mut restore_mode, &mut restore_node);
                assert_eq!(changed, attempt == 0 && !(keep_mode && keep_node));
                assert_eq!(restore_mode.is_some(), keep_mode);
                assert_eq!(restore_node.is_some(), keep_node);
            }
        }
    }

    #[test]
    fn test_marker_choice_is_stale_respects_user_choice() {
        use super::{marker_choice_is_stale, process_instance_id};

        let this_process = process_instance_id();
        let other_process = this_process.wrapping_add(1);

        // Same process: only a change made after the marker was written is a
        // user change. The counter is monotonic, so an unchanged or lower value
        // means nobody touched the selection since and the saved node must still
        // be restored — changes that preceded the fallback are already folded
        // into the recorded value.
        assert!(!marker_choice_is_stale(Some(this_process), Some(7), 7));
        assert!(marker_choice_is_stale(Some(this_process), Some(7), 8));
        // A change that preceded the fallback (counter lower than recorded) is
        // not "after the marker" and must not discard the saved selection.
        assert!(!marker_choice_is_stale(Some(this_process), Some(7), 6));

        // Previous process instance: the recorded generation is meaningless
        // (the counter resets), so a non-zero counter — proof the user picked a
        // node after the restart — must discard the saved selection. This is
        // what stops the restore from overriding a node the user re-selected.
        assert!(marker_choice_is_stale(Some(other_process), Some(7), 1));
        assert!(marker_choice_is_stale(None, Some(7), 1));
        // Nothing happened after the restart: the crashed fallback's candidate is
        // still selected and the original node must be restored.
        assert!(!marker_choice_is_stale(Some(other_process), Some(7), 0));
        assert!(!marker_choice_is_stale(None, None, 0));
    }

    #[test]
    fn retired_subscription_cannot_change_a_new_profile_or_a_newer_choice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(super::GLOBAL_MODE_RESTORE_FILE);
        let prior = r#"{"active_config":"A","orig_global_now":"DIRECT","candidate_node":"Other","node_switched":true}"#;
        let marker: super::GlobalModeRestoreMarker = serde_json::from_str(prior).unwrap();
        assert!(marker.obsolete(Some(super::RunRef::new(3, 4))));
        for newer in [
            prior.replace("\"A\"", "\"B\""),
            prior.replace("DIRECT", "Other"),
        ] {
            std::fs::write(&path, &newer).unwrap();
            assert!(!super::quarantine_selection(&path, &marker));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), newer);
        }
        std::fs::write(super::restore_marker_tmp_path(&path), prior).unwrap();
        std::fs::write(&path, prior).unwrap();
        assert!(super::quarantine_selection(&path, &marker));
        assert!(super::require_absent_restore_markers(&path).is_ok());
        let saved = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|item| std::fs::read_to_string(item.unwrap().path()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(saved, [prior, prior]);
    }

    #[test]
    fn test_global_mode_restore_marker_serde() {
        let marker = super::GlobalModeRestoreMarker {
            owner: None,
            orig_mode: Some("rule".to_owned()),
            orig_global_now: Some("Node1".to_owned()),
            candidate_node: Some("CandidateNode".to_owned()),
            active_config: Some("profile.yaml".to_owned()),
            mode_switched: true,
            node_switched: true,
            process_id: None,
            node_generation: None,
            mode_generation: None,
        };
        let serialized = serde_json::to_string(&marker).unwrap();
        let deserialized: super::GlobalModeRestoreMarker =
            serde_json::from_str(&serialized).unwrap();
        assert_eq!(marker, deserialized);
        let run = super::RunRef::new(2, 3);
        assert!(!deserialized.owns(run));
        let mut bound = deserialized;
        bound.owner = Some(run.durable().unwrap());
        let replay: super::GlobalModeRestoreMarker =
            serde_json::from_slice(&serde_json::to_vec(&bound).unwrap()).unwrap();
        assert!(replay.owns(run));
        assert!(!replay.obsolete(None));
        assert!(!replay.obsolete(Some(run)));
        assert!(replay.obsolete(Some(super::RunRef::new(2, 4))));
        assert!(marker.obsolete(None));
        assert!(!replay.owns(super::RunRef::new(3, 3)));
        assert!(!replay.owns(super::RunRef::new(2, 4)));
        assert!(!replay.owns(super::RunRef {
            session: "00000000-0000-0000-0000-000000000000",
            ..run
        }));

        let mut retired = replay;
        retired.owner.as_mut().unwrap().session = [0; 16];
        assert!(retired.obsolete(None));

        let marker_mode_only = super::GlobalModeRestoreMarker {
            owner: None,
            orig_mode: Some("rule".to_owned()),
            orig_global_now: None,
            candidate_node: None,
            active_config: None,
            mode_switched: true,
            node_switched: false,
            process_id: None,
            node_generation: None,
            mode_generation: None,
        };
        let serialized2 = serde_json::to_string(&marker_mode_only).unwrap();
        let deserialized2: super::GlobalModeRestoreMarker =
            serde_json::from_str(&serialized2).unwrap();
        assert_eq!(marker_mode_only, deserialized2);

        // Verify backward compatibility when active_config and candidate_node are missing in JSON
        let legacy_json = r#"{"orig_mode":"rule","orig_global_now":"Node1"}"#;
        let legacy_deserialized: super::GlobalModeRestoreMarker =
            serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy_deserialized.orig_mode.as_deref(), Some("rule"));
        assert_eq!(
            legacy_deserialized.orig_global_now.as_deref(),
            Some("Node1")
        );
        assert_eq!(legacy_deserialized.candidate_node, None);
        assert_eq!(legacy_deserialized.active_config, None);
        assert!(!legacy_deserialized.mode_switched);
        assert!(!legacy_deserialized.node_switched);
        // New fields must also default for markers written by older versions.
        assert_eq!(legacy_deserialized.process_id, None);
        assert_eq!(legacy_deserialized.node_generation, None);
    }

    #[test]
    fn test_global_mode_restore_marker_from_tmp_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let marker_file = temp_dir.path().join(".subscription-global-restore");
        let tmp_file = temp_dir.path().join(".subscription-global-restore.tmp");

        let marker = super::GlobalModeRestoreMarker {
            owner: None,
            orig_mode: Some("rule".to_owned()),
            orig_global_now: Some("NodeA".to_owned()),
            candidate_node: Some("CandA".to_owned()),
            active_config: Some("run_config.yaml".to_owned()),
            mode_switched: false,
            node_switched: false,
            process_id: None,
            node_generation: None,
            mode_generation: None,
        };
        std::fs::write(&tmp_file, serde_json::to_string(&marker).unwrap()).unwrap();

        // 1. When primary file doesn't exist, read_restore_marker_at falls back to tmp
        assert!(!marker_file.exists());
        assert!(tmp_file.exists());
        let recovered = super::read_restore_marker_at(&marker_file).unwrap();
        assert_eq!(recovered, marker);

        // 2. When primary file exists but is empty/whitespace, falls back to tmp
        std::fs::write(&marker_file, "  \n").unwrap();
        let recovered_from_empty = super::read_restore_marker_at(&marker_file).unwrap();
        assert_eq!(recovered_from_empty, marker);
        let _ = std::fs::remove_file(&marker_file);

        // 3. When tmp file is malformed, returns None and deletes the malformed tmp file
        std::fs::write(&tmp_file, "{not valid json").unwrap();
        assert!(super::read_restore_marker_at(&marker_file).is_none());
        assert!(!tmp_file.exists());

        // 4. When marker has no restore fields, returns None and cleans up
        let empty_marker = super::GlobalModeRestoreMarker {
            owner: None,
            orig_mode: None,
            orig_global_now: None,
            candidate_node: None,
            active_config: None,
            mode_switched: false,
            node_switched: false,
            process_id: None,
            node_generation: None,
            mode_generation: None,
        };
        std::fs::write(&marker_file, serde_json::to_string(&empty_marker).unwrap()).unwrap();
        assert!(super::read_restore_marker_at(&marker_file).is_none());
        assert!(!marker_file.exists());

        // 5. A *malformed* primary falls back to a valid tmp, exactly as a
        //    missing or empty one does. A crash partway through the write
        //    leaves this state; treating unparseable content as more
        //    authoritative than absent content discarded a marker that was
        //    still fully recoverable beside it, silently costing the user the
        //    mode and node selection the marker exists to restore.
        std::fs::write(&marker_file, "{not valid json").unwrap();
        std::fs::write(&tmp_file, serde_json::to_string(&marker).unwrap()).unwrap();
        let recovered_from_bad_primary = super::read_restore_marker_at(&marker_file).unwrap();
        assert_eq!(recovered_from_bad_primary, marker);

        // Both malformed: nothing to recover, and neither file is left behind.
        std::fs::write(&marker_file, "{not valid json").unwrap();
        std::fs::write(&tmp_file, "{also not valid json").unwrap();
        assert!(super::read_restore_marker_at(&marker_file).is_none());
        assert!(!tmp_file.exists());
    }

    #[test]
    fn test_restore_marker_tmp_path_distinct() {
        let path = std::path::Path::new("/some/dir/.subscription-global-restore");
        let tmp = super::restore_marker_tmp_path(path);
        assert_ne!(path, tmp.as_path());
        assert_eq!(
            tmp.file_name().and_then(|s| s.to_str()),
            Some(".subscription-global-restore.tmp")
        );
    }

    #[test]
    fn test_mihomo_dns_classify_answer_scenarios() {
        use super::{mihomo_dns_classify_answer, DnsAnswerVerdict};

        // 1. Private IPv4
        let json_private = serde_json::json!({
            "Answer": [{ "type": 1, "data": "192.168.1.1" }]
        });
        assert_eq!(
            mihomo_dns_classify_answer(
                &json_private,
                &zephyr_core::config::FakeIpRanges::default()
            ),
            DnsAnswerVerdict::Private
        );

        // 2. Public IPv4
        let json_public = serde_json::json!({
            "Answer": [{ "type": 1, "data": "1.1.1.1" }]
        });
        assert_eq!(
            mihomo_dns_classify_answer(&json_public, &zephyr_core::config::FakeIpRanges::default()),
            DnsAnswerVerdict::Public
        );

        // 3. Fake-IP only
        let json_fake = serde_json::json!({
            "Answer": [{ "type": 1, "data": "198.18.0.25" }]
        });
        assert_eq!(
            mihomo_dns_classify_answer(&json_fake, &zephyr_core::config::FakeIpRanges::default()),
            DnsAnswerVerdict::FakeIpOnly
        );

        // 4. Fake-IP plus real public IP -> Public (real public IP takes precedence)
        let json_mixed_public = serde_json::json!({
            "Answer": [
                { "type": 1, "data": "198.18.0.25" },
                { "type": 1, "data": "104.16.12.1" }
            ]
        });
        assert_eq!(
            mihomo_dns_classify_answer(
                &json_mixed_public,
                &zephyr_core::config::FakeIpRanges::default()
            ),
            DnsAnswerVerdict::Public
        );

        // 5. Fake-IP plus private IP -> Private (SSRF risk detected)
        let json_mixed_private = serde_json::json!({
            "Answer": [
                { "type": 1, "data": "198.18.0.25" },
                { "type": 1, "data": "127.0.0.1" }
            ]
        });
        assert_eq!(
            mihomo_dns_classify_answer(
                &json_mixed_private,
                &zephyr_core::config::FakeIpRanges::default()
            ),
            DnsAnswerVerdict::Private
        );

        // 6. Empty answers
        let json_empty = serde_json::json!({ "Answer": [] });
        assert_eq!(
            mihomo_dns_classify_answer(&json_empty, &zephyr_core::config::FakeIpRanges::default()),
            DnsAnswerVerdict::Empty
        );

        // 7. Non-address record only (CNAME)
        let json_cname = serde_json::json!({
            "Answer": [{ "type": 5, "data": "example.com" }]
        });
        assert_eq!(
            mihomo_dns_classify_answer(&json_cname, &zephyr_core::config::FakeIpRanges::default()),
            DnsAnswerVerdict::Empty
        );
    }
}
