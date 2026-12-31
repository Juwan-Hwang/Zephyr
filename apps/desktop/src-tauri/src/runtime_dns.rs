//! Apply the DNS preference as a runtime overlay without changing profile files.

use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;
use serde_yaml::Value as YamlValue;
use tauri::{Emitter as _, Manager as _};
use zephyr_core::config::sanitizer::{merged_mapping_get, remove_keys_resolved};
use zephyr_kernel::ClashRequest;

use crate::kernel::control::ClashApi;

const PROXY_SWITCH_UNCONFIRMED: &str = "Proxy switch outcome is unconfirmed";
const PROXY_SWITCH_REJECTED: &str = "Core rejected proxy switch with HTTP";
const DNS_UPDATE_RETIRED: &str = "DNS_UPDATE_RETIRED: the DNS request belonged to a retired core";

fn read_controller_json(
    response: reqwest::blocking::Response,
    description: &str,
    retry_transport: bool,
) -> Result<JsonValue, String> {
    use std::io::Read as _;
    let limit = crate::core_manager::core::MAX_RESPONSE_SIZE;
    let mut bytes = Vec::new();
    response
        .take(u64::try_from(limit + 1).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            let retry = retry_transport && retryable_controller_body_error(&error);
            let prefix = if retry { "DNS_READ_RETRY: " } else { "" };
            format!("{prefix}Failed to read {description}: {error}")
        })?;
    if bytes.len() > limit {
        return Err(format!("{description} exceeds the size limit"));
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("Invalid {description}: {error}"))
}

fn retryable_controller_body_error(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error.kind(),
        ErrorKind::TimedOut
            | ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
    ) || error
        .get_ref()
        .and_then(|source| source.downcast_ref::<reqwest::Error>())
        .is_some_and(|body_error| {
            body_error.is_timeout() || (body_error.is_body() && !body_error.is_decode())
        })
}

/// A full reload replaces selectors even when profile.store-selected is false.
/// Carry their live choices in this overlay only; never alter the saved base.
fn preserve_selector_choices(
    candidate: &mut YamlValue,
    live: &JsonValue,
) -> Result<Vec<(String, String)>, String> {
    preserve_selector_choices_inner(candidate, live, false)
}

fn live_proxy_choice<'a>(
    proxies: &'a serde_json::Map<String, JsonValue>,
    name: &str,
    allow_new_groups: bool,
) -> Result<Option<&'a str>, String> {
    let Some(proxy) = proxies.get(name) else {
        if allow_new_groups {
            return Ok(None);
        }
        return Err(format!("Live proxy group '{name}' is missing"));
    };
    let kind = proxy.get("type").and_then(JsonValue::as_str);
    if matches!(kind, Some("URLTest" | "Fallback")) {
        return Ok(proxy
            .get("fixed")
            .and_then(JsonValue::as_str)
            .filter(|selected| !selected.is_empty()));
    }
    if kind != Some("Selector") {
        return Ok(None);
    }
    proxy
        .get("now")
        .and_then(JsonValue::as_str)
        .filter(|selected| !selected.is_empty())
        .map(Some)
        .ok_or_else(|| format!("Live proxy group '{name}' has no selected node"))
}

fn preserve_selector_choices_inner(
    candidate: &mut YamlValue,
    live: &JsonValue,
    allow_new_groups: bool,
) -> Result<Vec<(String, String)>, String> {
    let proxies = live
        .get("proxies")
        .and_then(JsonValue::as_object)
        .ok_or("Core returned an invalid proxy snapshot")?;
    let map = candidate
        .as_mapping_mut()
        .ok_or("Runtime config must be a mapping")?;
    let mut selections = Vec::new();
    if let Some(original_groups) = merged_mapping_get(map, "proxy-groups", 0) {
        let mut groups = original_groups.clone();
        let entries = groups
            .as_sequence_mut()
            .ok_or("Runtime proxy groups must be a sequence")?;
        for entry in entries {
            let group = entry
                .as_mapping_mut()
                .ok_or("Runtime proxy group must be a mapping")?;
            let group_type = merged_mapping_get(group, "type", 0).and_then(YamlValue::as_str);
            if !matches!(group_type, Some("select" | "url-test" | "fallback")) {
                continue;
            }
            let name = merged_mapping_get(group, "name", 0)
                .and_then(YamlValue::as_str)
                .ok_or("Runtime proxy group has no name")?;
            if group_type != Some("select")
                && proxies
                    .get(name)
                    .and_then(|proxy| proxy.get("type"))
                    .and_then(JsonValue::as_str)
                    .is_some_and(|kind| !matches!(kind, "URLTest" | "Fallback"))
            {
                // A rebuild may change a selector into an automatic group.
                // Its old `now` is not evidence of an explicit automatic pin.
                continue;
            }
            let Some(selected) = live_proxy_choice(proxies, name, allow_new_groups)? else {
                if allow_new_groups || group_type != Some("select") {
                    continue;
                }
                return Err(format!("Live proxy group '{name}' is no longer a selector"));
            };
            selections.push((name.to_owned(), selected.to_owned()));
            if group_type != Some("select") {
                continue;
            }
            remove_keys_resolved(group, &["default-selected"]);
            group.insert(
                YamlValue::String("default-selected".to_owned()),
                YamlValue::String(selected.to_owned()),
            );
        }
        remove_keys_resolved(map, &["proxy-groups"]);
        map.insert(YamlValue::String("proxy-groups".to_owned()), groups);
    }
    // The core synthesizes GLOBAL outside proxy-groups, with no configurable
    // default-selected. Restore it after reload while still holding mode lock.
    if !selections.iter().any(|(name, _)| name == "GLOBAL") {
        if let Some(selected) = live_proxy_choice(proxies, "GLOBAL", allow_new_groups)? {
            selections.push(("GLOBAL".to_owned(), selected.to_owned()));
        }
    }
    Ok(selections)
}

type SelectorChanges<'a> = Vec<(&'a str, &'a str)>;

fn changed_selector_choices<'a>(
    selections: &'a [(String, String)],
    live: &JsonValue,
) -> Result<(SelectorChanges<'a>, bool), String> {
    changed_selector_choices_inner(selections, live, false)
}

fn changed_selector_choices_inner<'a>(
    selections: &'a [(String, String)],
    live: &JsonValue,
    allow_removed_members: bool,
) -> Result<(SelectorChanges<'a>, bool), String> {
    let proxies = live
        .get("proxies")
        .and_then(JsonValue::as_object)
        .ok_or("Core returned an invalid proxy snapshot after DNS reload")?;
    let mut changed = Vec::new();
    let mut preserved = true;
    for (group, selected) in selections {
        let Some(proxy) = proxies.get(group).filter(|entry| {
            matches!(
                entry.get("type").and_then(JsonValue::as_str),
                Some("Selector" | "URLTest" | "Fallback")
            )
        }) else {
            if allow_removed_members {
                preserved = false;
                continue;
            }
            return Err(format!(
                "Proxy group '{group}' is unavailable after DNS reload"
            ));
        };
        let members = proxy
            .get("all")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| format!("Proxy group '{group}' has no member list after reload"))?;
        if !members
            .iter()
            .any(|member| member.as_str() == Some(selected.as_str()))
        {
            preserved = false;
            continue;
        }
        let current = if proxy.get("type").and_then(JsonValue::as_str) == Some("Selector") {
            proxy
                .get("now")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| format!("Proxy group '{group}' is unavailable after DNS reload"))?
        } else {
            proxy.get("fixed").and_then(JsonValue::as_str).unwrap_or("")
        };
        if current != selected {
            changed.push((group.as_str(), selected.as_str()));
        }
    }
    Ok((changed, preserved))
}

pub(crate) fn controller_name_requires_collection(name: &str) -> bool {
    matches!(name, "." | "..") || ClashRequest::try_select(name, "").is_none()
}

fn validate_selection_group_name(group: &str) -> Result<(), String> {
    if controller_name_requires_collection(group) {
        return Err(
            "This proxy group name cannot be addressed unambiguously by the controller".to_owned(),
        );
    }
    Ok(())
}

#[cfg(test)]
fn proxy_group_url(port: u16, group: &str) -> Result<url::Url, String> {
    validate_selection_group_name(group)?;
    url::Url::parse(&ClashApi::new(port, "").url(&ClashRequest::proxy(group)))
        .map_err(|error| error.to_string())
}

fn proxy_rejection_message(status: reqwest::StatusCode, body: &[u8]) -> String {
    let data = serde_json::from_slice::<JsonValue>(body).ok();
    let text = String::from_utf8_lossy(body);
    let detail = data
        .as_ref()
        .and_then(|value| value.get("message"))
        .and_then(JsonValue::as_str)
        .unwrap_or(&text)
        .trim();
    let suffix: String = detail.chars().take(300).collect();
    if suffix.is_empty() {
        format!("{PROXY_SWITCH_REJECTED} {status}")
    } else {
        format!("{PROXY_SWITCH_REJECTED} {status}: {suffix}")
    }
}

fn restore_selector_choices(
    port: u16,
    secret: &str,
    selections: &[(String, String)],
    same_core: impl Fn() -> bool,
) -> Result<bool, String> {
    restore_selector_choices_inner(port, secret, selections, same_core, false)
}

fn restore_selector_choices_inner(
    port: u16,
    secret: &str,
    selections: &[(String, String)],
    same_core: impl Fn() -> bool,
    allow_removed_members: bool,
) -> Result<bool, String> {
    // Old cores ignore default-selected. Verify the actual selection and PUT
    // only differences. One async deadline includes the snapshot body and
    // every PUT, so a trickled response cannot renew a blocking read timeout.
    tokio::runtime::Handle::current().block_on(restore_selector_choices_within(
        port,
        secret,
        selections,
        same_core,
        allow_removed_members,
        Duration::from_secs(5),
    ))
}

async fn restore_selector_choices_within(
    port: u16,
    secret: &str,
    selections: &[(String, String)],
    same_core: impl Fn() -> bool,
    allow_removed_members: bool,
    budget: Duration,
) -> Result<bool, String> {
    let deadline = Instant::now() + budget;
    let restored = tokio::time::timeout(
        budget,
        restore_selector_choices_async(
            port,
            secret,
            selections,
            same_core,
            allow_removed_members,
            deadline,
        ),
    )
    .await
    .map_err(|_elapsed| "Proxy selection restoration timed out".to_owned())?;
    if Instant::now() >= deadline {
        return Err("Proxy selection restoration timed out".to_owned());
    }
    restored
}

async fn restore_selector_choices_async(
    port: u16,
    secret: &str,
    selections: &[(String, String)],
    same_core: impl Fn() -> bool,
    allow_removed_members: bool,
    deadline: Instant,
) -> Result<bool, String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(1))
        .build()
        .map_err(|error| error.to_string())?;
    let mut response = ClashApi::new(port, secret)
        .request(&client, &ClashRequest::proxies())
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.without_url().to_string())?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| error.without_url().to_string())?
    {
        if bytes.len() + chunk.len() > crate::core_manager::core::MAX_RESPONSE_SIZE {
            return Err("Proxy snapshot after DNS reload exceeds the size limit".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    let live = serde_json::from_slice::<JsonValue>(&bytes)
        .map_err(|error| format!("Invalid proxy snapshot after DNS reload: {error}"))?;
    if Instant::now() >= deadline {
        return Err("Proxy selection restoration timed out".to_owned());
    }
    if !same_core() {
        return Err("Core changed during selection restore".to_owned());
    }
    let mut rejected = Vec::new();
    let (changes, preserved) = if allow_removed_members {
        changed_selector_choices_inner(selections, &live, true)?
    } else {
        changed_selector_choices(selections, &live)?
    };
    for (group, selected) in changes {
        if !same_core() {
            return Err("Core changed during selection restore".to_owned());
        }
        if Instant::now() >= deadline {
            return Err("Proxy selection restoration timed out".to_owned());
        }
        if let Err(error) = validate_selection_group_name(group) {
            rejected.push(format!("{group}: {error}"));
            continue;
        }
        let result = ClashApi::new(port, secret)
            .request(&client, &ClashRequest::select(group, selected))
            .send()
            .await;
        match result {
            Ok(response) if response.status().is_success() => {}
            Ok(mut response) => {
                let status = response.status();
                let mut detail = Vec::new();
                while let Ok(Some(chunk)) = response.chunk().await {
                    let remaining = 4096 - detail.len();
                    detail.extend(chunk.iter().take(remaining).copied());
                    if detail.len() == 4096 {
                        break;
                    }
                }
                rejected.push(format!(
                    "{group}: {}",
                    proxy_rejection_message(status, &detail)
                ));
            }
            Err(error) => {
                return Err(format!(
                    "{PROXY_SWITCH_UNCONFIRMED}: {}",
                    error.without_url()
                ));
            }
        }
    }
    if rejected.is_empty() {
        Ok(preserved)
    } else {
        Err(rejected.join("; "))
    }
}

/// Captured and consumed while the caller holds mode then run-config locks.
pub(crate) struct RebuildSelections {
    port: u16,
    secret: String,
    instance: Option<Instant>,
    live: JsonValue,
    selections: Vec<(String, String)>,
}

impl RebuildSelections {
    pub(crate) fn capture(app: &tauri::AppHandle) -> Result<Option<Self>, String> {
        let state = app.state::<crate::core_manager::CoreState>();
        let (port, secret, instance) = {
            let core = crate::backend_event::lock_best_effort(&state.0);
            let Some(port) = core.last_port() else {
                return Ok(None);
            };
            (port, core.last_secret().to_owned(), core.started_at())
        };
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|error| error.to_string())?;
        let response = ClashApi::new(port, &secret)
            .request_blocking(&client, &ClashRequest::proxies())
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|error| error.without_url().to_string())?;
        let snapshot = Self {
            port,
            secret,
            instance,
            live: read_controller_json(response, "live proxy snapshot", false)?,
            selections: Vec::new(),
        };
        if !snapshot.same_core(app) {
            return Err("Core changed while capturing selections for rebuild".to_owned());
        }
        Ok(Some(snapshot))
    }

    fn same_core(&self, app: &tauri::AppHandle) -> bool {
        let state = app.state::<crate::core_manager::CoreState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        core.last_port() == Some(self.port)
            && core.last_secret() == self.secret
            && core.started_at() == self.instance
            && !crate::prism::pipeline::core_start_in_progress()
    }

    pub(crate) const fn live_proxies(&self) -> &JsonValue {
        &self.live
    }

    pub(crate) fn prepare(
        &mut self,
        app: &tauri::AppHandle,
        source: &str,
    ) -> Result<String, String> {
        if !self.same_core(app) {
            return Err("Core changed during rebuild".to_owned());
        }
        let mut candidate: YamlValue = serde_yaml::from_str(source)
            .map_err(|error| format!("Invalid rebuilt configuration: {error}"))?;
        self.selections = preserve_selector_choices_inner(&mut candidate, &self.live, true)?;
        serde_yaml::to_string(&candidate).map_err(|error| error.to_string())
    }

    pub(crate) fn restore(&self, app: &tauri::AppHandle) -> Result<(), String> {
        if !self.same_core(app) {
            return Err("Core changed before rebuilt selection restoration".to_owned());
        }
        restore_selector_choices_inner(
            self.port,
            &self.secret,
            &self.selections,
            || self.same_core(app),
            true,
        )?;
        if !self.same_core(app) {
            return Err("Core changed during rebuilt selection restoration".to_owned());
        }
        Ok(())
    }

    pub(crate) fn invalidate(&self, app: &tauri::AppHandle) {
        if self.same_core(app) {
            crate::speed_test::reconcile_unknown_listener(app, true, self.instance);
        }
        crate::speed_test::notify_reloaded(app);
    }
}

/// Keep ordinary user selections ordered with full runtime overlays. GLOBAL
/// uses its existing mode lock and user-change generation through its command.
#[tauri::command]
pub(crate) async fn switch_proxy_node(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    run: crate::kernel::commands::ExpectedRun,
    group: String,
    name: String,
    generation: u64,
) -> Result<(), String> {
    if group == "GLOBAL" {
        return Err("GLOBAL switches require the global selection command".to_owned());
    }
    if crate::speed_test::speed_test_ready_generation()? != generation {
        return Err(crate::kernel::commands::STALE_WRITE.to_owned());
    }
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    let selection = crate::kernel::supervisor::federation::Selection::prepare(
        &app, &window, &run, &group, &name,
    )
    .await?;
    crate::kernel::commands::write_bundled(
        app,
        window,
        run,
        PROXY_SWITCH_UNCONFIRMED,
        move |owner, controller| {
            use crate::kernel::control::DispatchError;
            if crate::speed_test::speed_test_ready_generation()? != generation
                || !controller.current()
            {
                return Err(crate::kernel::commands::STALE_WRITE.to_owned());
            }
            validate_selection_group_name(&group)?;
            crate::speed_test::check_user_selection(owner, &group, &name)?;
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            if let Some(guard) = &selection {
                guard.confirm(controller, &group, &name)?;
            }
            let switched = match controller
                .send(&ClashRequest::select(&group, &name), Duration::from_secs(5))
            {
                Ok((status, _)) if status.is_success() => Ok(()),
                Ok((status, _)) => Err(proxy_rejection_message(status, &[])),
                Err(DispatchError::Unsent) => Err(crate::kernel::commands::STALE_WRITE.to_owned()),
                Err(DispatchError::Unconfirmed) => Err(PROXY_SWITCH_UNCONFIRMED.to_owned()),
            };
            if switched
                .as_ref()
                .is_err_and(|error| error.starts_with(PROXY_SWITCH_UNCONFIRMED))
                && controller.current()
            {
                let state = owner.state::<crate::core_manager::CoreState>();
                crate::backend_event::lock_best_effort(&state.0).mark_runtime_reload_unconfirmed();
                crate::speed_test::speed_test_cancel(None);
                crate::speed_test::lookup_exit_ip_cancel();
                crate::speed_test::notify_reloaded(owner);
            }
            switched
        },
    )
    .await
}

#[cfg(test)]
fn dns_candidate(
    source: &str,
    live: &JsonValue,
    enabled: bool,
    dns: Option<&JsonValue>,
) -> Result<YamlValue, String> {
    dns_candidate_with_context(source, live, enabled, dns, false, None)
}

#[cfg(test)]
fn dns_candidate_with_geosite(
    source: &str,
    live: &JsonValue,
    enabled: bool,
    dns: Option<&JsonValue>,
    has_geosite: bool,
) -> Result<YamlValue, String> {
    dns_candidate_with_context(source, live, enabled, dns, has_geosite, None)
}

fn dns_candidate_with_context(
    source: &str,
    live: &JsonValue,
    enabled: bool,
    dns: Option<&JsonValue>,
    has_geosite: bool,
    live_proxies: Option<&JsonValue>,
) -> Result<YamlValue, String> {
    let mut candidate: YamlValue =
        serde_yaml::from_str(source).map_err(|error| format!("Invalid runtime config: {error}"))?;
    if !candidate.is_mapping() {
        return Err("Runtime config must be a mapping".to_owned());
    }
    if !live.is_object() {
        return Err("Core returned an invalid general config".to_owned());
    }
    let split_anti_leak = enabled
        && dns.is_some_and(|value| {
            has_non_empty_json_string_array(value, "nameserver")
                && has_non_empty_json_string_array(value, "fallback")
                && dns_json_list_eligible_for_split(&candidate, value, "fallback", live_proxies)
        });
    let all_overseas_explicitly_dialed = split_anti_leak
        && dns.is_some_and(|value| dns_json_list_all_explicitly_dialed(value, "fallback"));
    let overseas_requires_udp = split_anti_leak
        && !all_overseas_explicitly_dialed
        && dns.is_some_and(|value| dns_json_untagged_list_requires_udp(value, "fallback"));
    let match_target = (split_anti_leak && !all_overseas_explicitly_dialed)
        .then(|| effective_match_rule_target(&candidate))
        .flatten();
    let match_routes_to_proxy = match_target.as_deref().is_some_and(|target| {
        target_resolves_to_proxy(&candidate, target, live_proxies, overseas_requires_udp)
    });
    let fallback_proxy_group =
        if split_anti_leak && !match_routes_to_proxy && !all_overseas_explicitly_dialed {
            fallback_proxy_group_for_dns(&candidate, live_proxies, overseas_requires_udp)
        } else {
            None
        };
    let map = candidate
        .as_mapping_mut()
        .ok_or("Runtime config must be a mapping")?;
    // GET /configs is only the general section. Preserve its mutable fields,
    // while rules, providers, credentials and DNS come from the confirmed base.
    // Its authentication list contains usernames only, so never copy it over
    // the confirmed user:password records needed by the full-config parser.
    for name in [
        "port",
        "socks-port",
        "redir-port",
        "tproxy-port",
        "mixed-port",
        "tun",
        "tuic-server",
        "ss-config",
        "vmess-config",
        "skip-auth-prefixes",
        "lan-allowed-ips",
        "lan-disallowed-ips",
        "allow-lan",
        "bind-address",
        "mode",
        "log-level",
        "unified-delay",
        "ipv6",
        "tcp-concurrent",
        "find-process-mode",
        "interface-name",
    ] {
        if let Some(value) = live.get(name) {
            // With no active TUIC listener, /configs returns zero values that
            // must not replace configured certificates, keys and listen fields.
            if name == "tuic-server"
                && value.get("enable").and_then(JsonValue::as_bool) != Some(true)
            {
                if value.get("enable").and_then(JsonValue::as_bool) == Some(false) {
                    // PATCH /configs can explicitly disable TUIC. Preserve its
                    // known live enable value while keeping the private fields.
                    let mut tuic = merged_mapping_get(map, name, 0)
                        .and_then(YamlValue::as_mapping)
                        .cloned()
                        .unwrap_or_default();
                    remove_keys_resolved(&mut tuic, &["enable"]);
                    tuic.insert(
                        YamlValue::String("enable".to_owned()),
                        YamlValue::Bool(false),
                    );
                    remove_keys_resolved(map, &[name]);
                    map.insert(YamlValue::String(name.to_owned()), YamlValue::Mapping(tuic));
                }
                continue;
            }
            remove_keys_resolved(map, &[name]);
            map.insert(
                YamlValue::String(name.to_owned()),
                serde_yaml::to_value(value).map_err(|error| error.to_string())?,
            );
        }
    }
    if enabled {
        let requested = dns
            .filter(|value| value.is_object())
            .ok_or("DNS settings are required")?;
        let profile_dns = merged_mapping_get(map, "dns", 0)
            .and_then(YamlValue::as_mapping)
            .cloned();
        let mut overlay = serde_yaml::to_value(requested).map_err(|error| error.to_string())?;
        if let Some(overlay_map) = overlay.as_mapping_mut() {
            keep_profile_dns_routing(
                overlay_map,
                profile_dns.as_ref(),
                match_routes_to_proxy,
                fallback_proxy_group.as_deref(),
                all_overseas_explicitly_dialed,
                has_geosite,
            );
        }
        remove_keys_resolved(map, &["dns"]);
        map.insert(YamlValue::String("dns".to_owned()), overlay);
        let mut sniffer = zephyr_core::config::sanitizer::merged_mapping_get(map, "sniffer", 0)
            .and_then(YamlValue::as_mapping)
            .cloned()
            .unwrap_or_default();
        remove_keys_resolved(&mut sniffer, &["enable"]);
        sniffer.insert(
            YamlValue::String("enable".to_owned()),
            YamlValue::Bool(true),
        );
        remove_keys_resolved(map, &["sniffer"]);
        map.insert(
            YamlValue::String("sniffer".to_owned()),
            YamlValue::Mapping(sniffer),
        );
    }
    Ok(candidate)
}

/// DNS keys that route resolution rather than choose its servers.
/// In single-list mode (no overseas `fallback` servers), all of these are
/// inherited from the profile when absent in the overlay.
const PROFILE_DNS_ROUTING_KEYS: [&str; 8] = [
    "proxy-server-nameserver",
    "proxy-server-nameserver-policy",
    "nameserver-policy",
    "fallback-filter",
    "direct-nameserver",
    "direct-nameserver-follow-policy",
    "respect-rules",
    "use-hosts",
];

/// Subset of profile DNS routing keys inherited in anti-leak split mode.
/// `fallback-filter` and `respect-rules` are intentionally excluded because
/// anti-leak mode promotes the overseas `DoH` list to `nameserver` with
/// `respect-rules: true` and removes `fallback` / `fallback-filter`.
const ANTI_LEAK_INHERITED_DNS_KEYS: [&str; 5] = [
    "proxy-server-nameserver",
    "proxy-server-nameserver-policy",
    "direct-nameserver",
    "direct-nameserver-follow-policy",
    "use-hosts",
];

/// Pure suffix/wildcard policies used when `geosite.dat` is absent from the
/// core directory so mihomo never blocks reload attempting an unproxied
/// `GeoSite.dat` download.
const FALLBACK_DOMESTIC_POLICY_PATTERNS: [&str; 8] = [
    "+.cn",
    "+.xn--fiqs8s",
    "+.xn--fiqz9s",
    "*.lan",
    "*.local",
    "*.localhost",
    "*.localdomain",
    "*.arpa",
];

fn core_has_geosite(core_dir: &std::path::Path) -> bool {
    ["geosite.dat", "GeoSite.dat"].into_iter().any(|name| {
        std::fs::metadata(core_dir.join(name)).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    })
}

fn has_non_empty_json_string_array(obj: &JsonValue, key: &str) -> bool {
    obj.get(key)
        .and_then(JsonValue::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .filter_map(JsonValue::as_str)
                .any(|entry| !entry.trim().is_empty())
        })
}

fn dns_server_requires_udp(server: &str) -> bool {
    let trimmed = server.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("system")
        || starts_with_ignore_ascii_case(trimmed, "dhcp://")
        || starts_with_ignore_ascii_case(trimmed, "rcode:")
    {
        return false;
    }
    let (raw_base, fragment) = trimmed.split_once('#').unwrap_or((trimmed, ""));
    let base = raw_base.trim();
    if starts_with_ignore_ascii_case(base, "https://") {
        // DoH uses TCP unless `#h3=true` forces HTTP/3 (QUIC/UDP).
        return fragment
            .split('&')
            .map(str::trim)
            .any(|part| decode_mihomo_dns_dialer(part).eq_ignore_ascii_case("h3=true"));
    }
    if starts_with_ignore_ascii_case(base, "tls://")
        || starts_with_ignore_ascii_case(base, "tcp://")
    {
        return false;
    }
    // `udp://`, `quic://`, `h3://`, and plain IP/host:port resolvers use UDP in Mihomo.
    true
}

fn non_empty_yaml_string_list(mapping: &serde_yaml::Mapping, key: &str) -> Option<Vec<String>> {
    let items: Vec<String> = merged_mapping_get(mapping, key, 0)?
        .as_sequence()?
        .iter()
        .filter_map(YamlValue::as_str)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    (!items.is_empty()).then_some(items)
}

fn yaml_string_sequence(values: &[String]) -> YamlValue {
    YamlValue::Sequence(
        values
            .iter()
            .map(|item| YamlValue::String(item.clone()))
            .collect(),
    )
}

fn is_builtin_non_proxy_target(target: &str) -> bool {
    matches!(
        target.trim().to_ascii_uppercase().as_str(),
        "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "COMPATIBLE"
    )
}

fn effective_match_rule_target(candidate: &YamlValue) -> Option<String> {
    let rules = crate::prism::host::effective_runtime_rules(candidate).ok()?;
    for rule in rules.as_sequence()? {
        let Some(raw) = rule.as_str() else {
            continue;
        };
        let mut parts = raw.split(',');
        let kind = parts.next().map_or("", str::trim);
        if kind.eq_ignore_ascii_case("MATCH") || kind.eq_ignore_ascii_case("FINAL") {
            return parts
                .next()
                .map(str::trim)
                .filter(|target| !target.is_empty())
                .map(ToOwned::to_owned);
        }
    }
    None
}

const WEBRTC_STUN_UDP_PORTS: [u16; 2] = [3478, 19302];

fn is_safe_mihomo_dns_fragment(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !name
            .chars()
            .any(|ch| matches!(ch, '#' | '&' | '=' | '?') || ch.is_control())
}

fn is_valid_mihomo_rule_target(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !name.contains(',')
        && !name.chars().any(char::is_control)
}

fn lookup_proxy_group<'a>(candidate: &'a YamlValue, name: &str) -> Option<&'a serde_yaml::Mapping> {
    let groups = merged_mapping_get(candidate.as_mapping()?, "proxy-groups", 0)?.as_sequence()?;
    groups
        .iter()
        .filter_map(YamlValue::as_mapping)
        .find(|group| {
            merged_mapping_get(group, "name", 0).and_then(YamlValue::as_str) == Some(name)
        })
}

fn lookup_proxy_node<'a>(candidate: &'a YamlValue, name: &str) -> Option<&'a serde_yaml::Mapping> {
    let proxies = merged_mapping_get(candidate.as_mapping()?, "proxies", 0)?.as_sequence()?;
    proxies
        .iter()
        .filter_map(YamlValue::as_mapping)
        .find(|proxy| {
            merged_mapping_get(proxy, "name", 0).and_then(YamlValue::as_str) == Some(name)
        })
}

fn group_has_dynamic_proxies(group: &serde_yaml::Mapping) -> bool {
    let has_providers = merged_mapping_get(group, "use", 0)
        .and_then(YamlValue::as_sequence)
        .is_some_and(|list| !list.is_empty());
    if has_providers {
        return true;
    }
    [
        "include-all",
        "include-all-proxies",
        "include-all-providers",
    ]
    .into_iter()
    .any(|key| merged_mapping_get(group, key, 0).and_then(YamlValue::as_bool) == Some(true))
}

fn live_group_fixed<'a>(live_proxies: &'a JsonValue, name: &str) -> Option<&'a str> {
    live_proxies
        .get("proxies")?
        .get(name)?
        .get("fixed")?
        .as_str()
        .filter(|value| !value.is_empty())
}

fn live_group_now<'a>(live_proxies: &'a JsonValue, name: &str) -> Option<&'a str> {
    live_proxies
        .get("proxies")?
        .get(name)?
        .get("now")?
        .as_str()
        .filter(|value| !value.is_empty())
}

fn live_group_selection<'a>(live_proxies: &'a JsonValue, name: &str) -> Option<&'a str> {
    live_group_fixed(live_proxies, name).or_else(|| live_group_now(live_proxies, name))
}

fn proxy_node_supports_udp(proxy: &serde_yaml::Mapping) -> bool {
    let proxy_type = merged_mapping_get(proxy, "type", 0).and_then(YamlValue::as_str);
    let explicit_udp = merged_mapping_get(proxy, "udp", 0).and_then(YamlValue::as_bool);
    match proxy_type.map(str::to_ascii_lowercase).as_deref() {
        Some("http" | "ssh") => false,
        Some("ss" | "ssr" | "vmess" | "vless" | "trojan" | "socks5" | "snell") => {
            explicit_udp == Some(true)
        }
        _ => explicit_udp != Some(false),
    }
}

fn is_non_proxy_node_type(kind: &str) -> bool {
    let normalized: String = kind
        .chars()
        .filter(|ch| !matches!(ch, '-' | '_'))
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    matches!(
        normalized.as_str(),
        "direct" | "reject" | "rejectdrop" | "pass" | "compatible" | "dns"
    )
}

fn live_node_resolves_to_proxy(
    live_proxies: &JsonValue,
    target: &str,
    require_udp: bool,
) -> Option<bool> {
    let live_node = live_proxies.get("proxies")?.get(target)?;
    let kind = live_node.get("type").and_then(JsonValue::as_str);
    if kind.is_some_and(is_non_proxy_node_type) {
        return Some(false);
    }
    if require_udp {
        if live_node.get("udp").and_then(JsonValue::as_bool) == Some(false) {
            return Some(false);
        }
        if kind.is_some_and(|k| k.eq_ignore_ascii_case("http") || k.eq_ignore_ascii_case("ssh")) {
            return Some(false);
        }
    }
    Some(true)
}

fn group_accepts_member(
    group: &serde_yaml::Mapping,
    members: Option<&Vec<YamlValue>>,
    member: &str,
) -> bool {
    group_has_dynamic_proxies(group)
        || members.is_some_and(|list| list.iter().any(|item| item.as_str() == Some(member)))
}

fn group_resolves_to_proxy<'a>(
    candidate: &'a YamlValue,
    group_name: &'a str,
    group: &'a serde_yaml::Mapping,
    live_proxies: Option<&'a JsonValue>,
    require_udp: bool,
    visiting: &mut std::collections::HashSet<&'a str>,
    memo: &mut std::collections::HashMap<&'a str, bool>,
) -> bool {
    if require_udp
        && merged_mapping_get(group, "disable-udp", 0).and_then(YamlValue::as_bool) == Some(true)
    {
        return false;
    }
    let group_type = merged_mapping_get(group, "type", 0).and_then(YamlValue::as_str);
    let members = merged_mapping_get(group, "proxies", 0).and_then(YamlValue::as_sequence);
    if group_type == Some("select") {
        if let Some(now) = live_proxies
            .and_then(|live| live_group_selection(live, group_name))
            .filter(|selected| group_accepts_member(group, members, selected))
        {
            return target_resolves_to_proxy_inner(
                candidate,
                now,
                live_proxies,
                require_udp,
                visiting,
                memo,
            );
        }
        // Prefer `default-selected` (including preserved live selections written
        // during rebuild) when it is still a valid member of this group, before
        // falling back to the first listed member.
        if let Some(selected) = merged_mapping_get(group, "default-selected", 0)
            .and_then(YamlValue::as_str)
            .filter(|value| !value.is_empty() && group_accepts_member(group, members, value))
            .or_else(|| members.and_then(|list| list.iter().find_map(YamlValue::as_str)))
        {
            return target_resolves_to_proxy_inner(
                candidate,
                selected,
                live_proxies,
                require_udp,
                visiting,
                memo,
            );
        }
        return group_has_dynamic_proxies(group);
    }
    // Automatic groups (`url-test`, `fallback`, `load-balance`): an explicit
    // live `fixed` pin can be cleared by Mihomo on health-check failure, so
    // check `fixed`, `now`, AND every static failover member so failover
    // cannot silently route protected DNS or STUN traffic to DIRECT or an
    // incompatible node.
    if let Some(fixed) = live_proxies
        .and_then(|live| live_group_fixed(live, group_name))
        .filter(|selected| group_accepts_member(group, members, selected))
    {
        if !target_resolves_to_proxy_inner(
            candidate,
            fixed,
            live_proxies,
            require_udp,
            visiting,
            memo,
        ) {
            return false;
        }
    }
    if let Some(now) = live_proxies
        .and_then(|live| live_group_now(live, group_name))
        .filter(|selected| group_accepts_member(group, members, selected))
    {
        if !target_resolves_to_proxy_inner(
            candidate,
            now,
            live_proxies,
            require_udp,
            visiting,
            memo,
        ) {
            return false;
        }
    }
    let static_members: Vec<&str> = members
        .map(|list| list.iter().filter_map(YamlValue::as_str).collect())
        .unwrap_or_default();
    if !static_members.is_empty() {
        return static_members.iter().all(|member| {
            target_resolves_to_proxy_inner(
                candidate,
                member,
                live_proxies,
                require_udp,
                visiting,
                memo,
            )
        });
    }
    group_has_dynamic_proxies(group)
}

fn candidate_has_proxy_providers(candidate: &YamlValue) -> bool {
    candidate
        .as_mapping()
        .and_then(|map| merged_mapping_get(map, "proxy-providers", 0))
        .and_then(YamlValue::as_mapping)
        .is_some_and(|providers| !providers.is_empty())
}

fn global_resolves_to_proxy<'a>(
    candidate: &'a YamlValue,
    live_proxies: Option<&'a JsonValue>,
    require_udp: bool,
    visiting: &mut std::collections::HashSet<&'a str>,
    memo: &mut std::collections::HashMap<&'a str, bool>,
) -> bool {
    if let Some(group) = lookup_proxy_group(candidate, "GLOBAL") {
        return group_resolves_to_proxy(
            candidate,
            "GLOBAL",
            group,
            live_proxies,
            require_udp,
            visiting,
            memo,
        );
    }
    let has_providers = candidate_has_proxy_providers(candidate);
    live_proxies
        .and_then(|live| live_group_selection(live, "GLOBAL"))
        .filter(|selected| {
            has_providers
                || lookup_proxy_group(candidate, selected).is_some()
                || lookup_proxy_node(candidate, selected).is_some()
        })
        .is_some_and(|now| {
            target_resolves_to_proxy_inner(
                candidate,
                now,
                live_proxies,
                require_udp,
                visiting,
                memo,
            )
        })
}

fn target_resolves_to_proxy_inner<'a>(
    candidate: &'a YamlValue,
    target: &'a str,
    live_proxies: Option<&'a JsonValue>,
    require_udp: bool,
    visiting: &mut std::collections::HashSet<&'a str>,
    memo: &mut std::collections::HashMap<&'a str, bool>,
) -> bool {
    if target.eq_ignore_ascii_case("GLOBAL") {
        if let Some(&cached) = memo.get("GLOBAL") {
            return cached;
        }
        if !visiting.insert("GLOBAL") {
            return false;
        }
        let result = global_resolves_to_proxy(candidate, live_proxies, require_udp, visiting, memo);
        visiting.remove("GLOBAL");
        memo.insert("GLOBAL", result);
        return result;
    }
    if target.is_empty()
        || target == crate::speed_test::SPEED_TEST_GROUP
        || is_builtin_non_proxy_target(target)
    {
        return false;
    }
    if let Some(&cached) = memo.get(target) {
        return cached;
    }
    if !visiting.insert(target) {
        return false;
    }
    let result = if let Some(group) = lookup_proxy_group(candidate, target) {
        group_resolves_to_proxy(
            candidate,
            target,
            group,
            live_proxies,
            require_udp,
            visiting,
            memo,
        )
    } else if let Some(proxy) = lookup_proxy_node(candidate, target) {
        let proxy_type = merged_mapping_get(proxy, "type", 0).and_then(YamlValue::as_str);
        !proxy_type.is_some_and(is_non_proxy_node_type)
            && (!require_udp || proxy_node_supports_udp(proxy))
    } else {
        live_proxies
            .and_then(|live| live_node_resolves_to_proxy(live, target, require_udp))
            .unwrap_or_else(|| candidate_has_proxy_providers(candidate))
    };
    visiting.remove(target);
    memo.insert(target, result);
    result
}

fn target_resolves_to_proxy(
    candidate: &YamlValue,
    target: &str,
    live_proxies: Option<&JsonValue>,
    require_udp: bool,
) -> bool {
    let mut visiting = std::collections::HashSet::new();
    let mut memo = std::collections::HashMap::new();
    target_resolves_to_proxy_inner(
        candidate,
        target,
        live_proxies,
        require_udp,
        &mut visiting,
        &mut memo,
    )
}

fn find_proxy_group_by_types(
    candidate: &YamlValue,
    groups: &[YamlValue],
    allowed_types: &[&str],
    name_allowed: fn(&str) -> bool,
    live_proxies: Option<&JsonValue>,
    require_udp: bool,
) -> Option<String> {
    for entry in groups {
        let Some(group) = entry.as_mapping() else {
            continue;
        };
        let group_type = merged_mapping_get(group, "type", 0).and_then(YamlValue::as_str);
        if !group_type.is_some_and(|kind| allowed_types.contains(&kind)) {
            continue;
        }
        if merged_mapping_get(group, "hidden", 0).and_then(YamlValue::as_bool) == Some(true) {
            continue;
        }
        let Some(name) = merged_mapping_get(group, "name", 0).and_then(YamlValue::as_str) else {
            continue;
        };
        if name == crate::speed_test::SPEED_TEST_GROUP
            || name.eq_ignore_ascii_case("GLOBAL")
            || is_builtin_non_proxy_target(name)
            || !name_allowed(name)
        {
            continue;
        }
        if target_resolves_to_proxy(candidate, name, live_proxies, require_udp) {
            return Some(name.to_owned());
        }
    }
    None
}

fn fallback_proxy_target(
    candidate: &YamlValue,
    name_allowed: fn(&str) -> bool,
    live_proxies: Option<&JsonValue>,
    require_udp: bool,
) -> Option<String> {
    let map = candidate.as_mapping()?;
    if let Some(groups) =
        merged_mapping_get(map, "proxy-groups", 0).and_then(YamlValue::as_sequence)
    {
        if let Some(select_group) = find_proxy_group_by_types(
            candidate,
            groups,
            &["select"],
            name_allowed,
            live_proxies,
            require_udp,
        ) {
            return Some(select_group);
        }
        if let Some(auto_group) = find_proxy_group_by_types(
            candidate,
            groups,
            &["url-test", "fallback", "load-balance"],
            name_allowed,
            live_proxies,
            require_udp,
        ) {
            return Some(auto_group);
        }
    }
    let proxies = merged_mapping_get(map, "proxies", 0)?.as_sequence()?;
    for entry in proxies {
        let Some(proxy) = entry.as_mapping() else {
            continue;
        };
        let proxy_type = merged_mapping_get(proxy, "type", 0).and_then(YamlValue::as_str);
        if proxy_type.is_some_and(is_non_proxy_node_type) {
            continue;
        }
        if require_udp && !proxy_node_supports_udp(proxy) {
            continue;
        }
        let Some(name) = merged_mapping_get(proxy, "name", 0).and_then(YamlValue::as_str) else {
            continue;
        };
        if name != crate::speed_test::SPEED_TEST_GROUP
            && !name.eq_ignore_ascii_case("GLOBAL")
            && !is_builtin_non_proxy_target(name)
            && name_allowed(name)
        {
            return Some(name.to_owned());
        }
    }
    None
}

fn is_safe_mihomo_dns_dialer_name(name: &str) -> bool {
    // Mihomo reserves `#RULES` as a sentinel meaning "follow routing rules"
    // before looking up proxy/group names; never emit it as a fallback dialer.
    is_safe_mihomo_dns_fragment(name) && !name.eq_ignore_ascii_case("RULES")
}

fn fallback_proxy_group_for_dns(
    candidate: &YamlValue,
    live_proxies: Option<&JsonValue>,
    require_udp: bool,
) -> Option<String> {
    fallback_proxy_target(
        candidate,
        is_safe_mihomo_dns_dialer_name,
        live_proxies,
        require_udp,
    )
}

fn proxy_target_for_webrtc_rules(
    candidate: &YamlValue,
    live_proxies: Option<&JsonValue>,
) -> Option<String> {
    effective_match_rule_target(candidate)
        .filter(|target| {
            is_valid_mihomo_rule_target(target)
                && is_known_proxy_target(candidate, target, live_proxies)
                && target_resolves_to_proxy(candidate, target, live_proxies, true)
        })
        .or_else(|| {
            fallback_proxy_target(candidate, is_valid_mihomo_rule_target, live_proxies, true)
        })
}

fn normalize_rule_tokens(rule: &str) -> String {
    rule.chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect::<String>()
        .to_ascii_uppercase()
}

fn protected_stun_udp_port(
    candidate: &YamlValue,
    rule: &str,
    live_proxies: Option<&JsonValue>,
) -> Option<u16> {
    let normalized = normalize_rule_tokens(rule);
    for port in WEBRTC_STUN_UDP_PORTS {
        let port_prefix = format!("AND,((NETWORK,UDP),(DST-PORT,{port})),");
        let reversed_prefix = format!("AND,((DST-PORT,{port}),(NETWORK,UDP)),");
        let bare_port_prefix = format!("DST-PORT,{port},");
        let raw_target =
            if normalized.starts_with(&port_prefix) || normalized.starts_with(&reversed_prefix) {
                rule.rsplit_once("))")
                    .and_then(|(_, tail)| tail.trim_start().strip_prefix(','))
                    .and_then(|tail| tail.split(',').next())
                    .map_or("", str::trim)
            } else if normalized.starts_with(&bare_port_prefix) {
                rule.split(',').nth(2).map_or("", str::trim)
            } else {
                continue;
            };
        let target_upper = raw_target.to_ascii_uppercase();
        if target_upper.is_empty()
            || matches!(target_upper.as_str(), "DIRECT" | "PASS" | "COMPATIBLE")
        {
            return None;
        }
        if matches!(target_upper.as_str(), "REJECT" | "REJECT-DROP")
            || target_resolves_to_proxy(candidate, raw_target, live_proxies, true)
        {
            return Some(port);
        }
        return None;
    }
    None
}

fn leading_protected_stun_ports(
    candidate: &YamlValue,
    existing_rules: &[YamlValue],
    live_proxies: Option<&JsonValue>,
) -> Vec<u16> {
    let mut already_protected = Vec::new();
    for entry in existing_rules {
        let Some(port) = entry
            .as_str()
            .and_then(|rule| protected_stun_udp_port(candidate, rule, live_proxies))
        else {
            break;
        };
        already_protected.push(port);
    }
    already_protected
}

/// Returns `true` when the compiled runtime config has unshadowed protective
/// STUN UDP rules for all monitored ports at the very top of `rules`.
#[cfg(test)]
pub(crate) fn rules_protect_webrtc(candidate: &YamlValue) -> bool {
    rules_protect_webrtc_with_live(candidate, None)
}

/// Live-aware variant of [`rules_protect_webrtc`] that also inspects captured
/// controller `/proxies` selections (including automatic-group `fixed` pins).
pub(crate) fn rules_protect_webrtc_with_live(
    candidate: &YamlValue,
    live_proxies: Option<&JsonValue>,
) -> bool {
    let Ok(YamlValue::Sequence(existing_rules)) =
        crate::prism::host::effective_runtime_rules(candidate)
    else {
        return false;
    };
    let protected = leading_protected_stun_ports(candidate, &existing_rules, live_proxies);
    WEBRTC_STUN_UDP_PORTS
        .iter()
        .all(|port| protected.contains(port))
}

/// Prepend STUN UDP rules (`3478`, `19302`) routing through the profile's
/// active proxy target so rule-mode WebRTC probes do not bypass to `DIRECT`
/// via direct-routed STUN servers while keeping voice/video calls usable.
pub(crate) fn inject_webrtc_leak_protection_rules(candidate: &mut YamlValue) {
    inject_webrtc_leak_protection_rules_with_live(candidate, None);
}

/// Live-aware variant of [`inject_webrtc_leak_protection_rules`] that consults
/// captured controller `/proxies` selections when choosing an eligible UDP
/// proxy target (for example, skipping a selector currently switched to
/// `DIRECT` in favor of an eligible backup group).
pub(crate) fn inject_webrtc_leak_protection_rules_with_live(
    candidate: &mut YamlValue,
    live_proxies: Option<&JsonValue>,
) {
    let Some(target) = proxy_target_for_webrtc_rules(candidate, live_proxies) else {
        return;
    };
    let existing_rules = match crate::prism::host::effective_runtime_rules(candidate) {
        Ok(YamlValue::Sequence(rules)) if !rules.is_empty() => rules,
        _ => return,
    };
    // Only treat a port as already protected when a protective STUN rule sits
    // at the very top of `rules` before any unrelated or DIRECT rule.
    let already_protected = leading_protected_stun_ports(candidate, &existing_rules, live_proxies);
    let mut prepended = Vec::with_capacity(WEBRTC_STUN_UDP_PORTS.len());
    for port in WEBRTC_STUN_UDP_PORTS {
        if !already_protected.contains(&port) {
            prepended.push(YamlValue::String(format!(
                "AND,((NETWORK,UDP),(DST-PORT,{port})),{target}"
            )));
        }
    }
    if prepended.is_empty() {
        return;
    }
    prepended.extend(existing_rules);
    if let Some(map) = candidate.as_mapping_mut() {
        remove_keys_resolved(map, &["rules"]);
        map.insert(
            YamlValue::String("rules".to_owned()),
            YamlValue::Sequence(prepended),
        );
    }
}

fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn format_dns_base(base: &str) -> String {
    if !base.contains("://") && !base.starts_with('[') && base.matches(':').count() >= 2 {
        format!("[{base}]")
    } else {
        base.to_owned()
    }
}

fn encode_mihomo_dns_dialer(dialer: &str) -> String {
    let mut encoded = String::with_capacity(dialer.len());
    for ch in dialer.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            ' ' => encoded.push_str("%20"),
            _ => encoded.push(ch),
        }
    }
    encoded
}

fn is_non_proxyable_dns_server(server: &str) -> bool {
    let trimmed = server.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("system")
        || starts_with_ignore_ascii_case(trimmed, "dhcp://")
        || starts_with_ignore_ascii_case(trimmed, "rcode:")
}

fn is_loopback_dns_server(server: &str) -> bool {
    let trimmed = server.trim();
    let without_fragment = trimmed.split_once('#').map_or(trimmed, |(base, _)| base);
    let after_scheme = without_fragment
        .split_once("://")
        .map_or(without_fragment, |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '?'])
        .next()
        .unwrap_or("")
        .rsplit_once('@')
        .map_or_else(
            || after_scheme.split(['/', '?']).next().unwrap_or(""),
            |(_, host)| host,
        )
        .trim();
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']').map_or(authority, |(ipv6, _)| ipv6)
    } else if authority.matches(':').count() == 1 {
        authority
            .split_once(':')
            .map_or(authority, |(host_only, _)| host_only)
    } else {
        authority
    };
    host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

fn decode_mihomo_dns_dialer(raw: &str) -> String {
    let mut decoded = String::with_capacity(raw.len());
    let mut rest = raw;
    let mut pct_bytes = Vec::new();
    while !rest.is_empty() {
        let pct_start = rest;
        pct_bytes.clear();
        while let Some(hex) = rest.strip_prefix('%').and_then(|s| s.get(..2)) {
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                pct_bytes.push(byte);
                rest = rest.get(3..).unwrap_or("");
            } else {
                break;
            }
        }
        if !pct_bytes.is_empty() {
            if let Ok(text) = std::str::from_utf8(&pct_bytes) {
                decoded.push_str(text);
            } else {
                let consumed = pct_start.len() - rest.len();
                if let Some(raw_slice) = pct_start.get(..consumed) {
                    decoded.push_str(raw_slice);
                }
            }
            continue;
        }
        if let Some(ch) = rest.chars().next() {
            decoded.push(ch);
            rest = rest.get(ch.len_utf8()..).unwrap_or("");
        }
    }
    decoded
}

fn explicit_dns_dialer(server: &str) -> Option<String> {
    let (_, fragment) = server.trim().split_once('#')?;
    // Mihomo scans `#` segments left-to-right and keeps the last bare segment
    // as the effective dialer (`#Proxy&DIRECT` resolves to `DIRECT`; a trailing
    // empty segment `#Proxy&` clears the dialer back to rule routing).
    fragment
        .split('&')
        .map(str::trim)
        .rfind(|part| !part.contains('='))
        .filter(|part| !part.is_empty())
        .map(decode_mihomo_dns_dialer)
}

fn is_known_proxy_target(
    candidate: &YamlValue,
    target: &str,
    live_proxies: Option<&JsonValue>,
) -> bool {
    target.eq_ignore_ascii_case("GLOBAL")
        || lookup_proxy_group(candidate, target).is_some()
        || lookup_proxy_node(candidate, target).is_some()
        || live_proxies
            .and_then(|live| live.get("proxies"))
            .and_then(|proxies| proxies.get(target))
            .is_some()
}

fn dns_server_eligible_for_split(
    candidate: &YamlValue,
    server: &str,
    live_proxies: Option<&JsonValue>,
) -> bool {
    if is_non_proxyable_dns_server(server) || is_loopback_dns_server(server) {
        return false;
    }
    if let Some(dialer) = explicit_dns_dialer(server) {
        // Mihomo treats an unknown `#name` as a network interface (direct), so
        // only promote explicit dialers that resolve to a known eligible proxy.
        return !dialer.eq_ignore_ascii_case("RULES")
            && is_known_proxy_target(candidate, &dialer, live_proxies)
            && target_resolves_to_proxy(
                candidate,
                &dialer,
                live_proxies,
                dns_server_requires_udp(server),
            );
    }
    true
}

fn dns_json_list_eligible_for_split(
    candidate: &YamlValue,
    dns: &JsonValue,
    key: &str,
    live_proxies: Option<&JsonValue>,
) -> bool {
    dns.get(key)
        .and_then(JsonValue::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::trim)
                .filter(|server| !server.is_empty())
                .all(|server| dns_server_eligible_for_split(candidate, server, live_proxies))
        })
}

fn dns_json_list_all_explicitly_dialed(dns: &JsonValue, key: &str) -> bool {
    dns.get(key)
        .and_then(JsonValue::as_array)
        .is_some_and(|items| {
            let mut count = 0usize;
            let all_dialed = items
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::trim)
                .filter(|server| !server.is_empty())
                .all(|server| {
                    count += 1;
                    explicit_dns_dialer(server).is_some()
                });
            count > 0 && all_dialed
        })
}

fn dns_json_untagged_list_requires_udp(dns: &JsonValue, key: &str) -> bool {
    dns.get(key)
        .and_then(JsonValue::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::trim)
                .filter(|server| !server.is_empty() && explicit_dns_dialer(server).is_none())
                .any(dns_server_requires_udp)
        })
}

fn tag_dns_server_with_dialer(server: &str, dialer: &str) -> String {
    let trimmed = server.trim();
    if is_non_proxyable_dns_server(trimmed) {
        return trimmed.to_owned();
    }
    let encoded_dialer = encode_mihomo_dns_dialer(dialer);
    if let Some((base, fragment)) = trimmed.split_once('#') {
        // Preserve an active explicit Mihomo dialer/proxy; otherwise attach the
        // selected dialer alongside any `key=value` options (e.g. `h3=false`).
        if explicit_dns_dialer(trimmed).is_some() {
            return trimmed.to_owned();
        }
        let option_parts: Vec<&str> = fragment
            .split('&')
            .map(str::trim)
            .filter(|part| !part.is_empty() && part.contains('='))
            .collect();
        let formatted_base = format_dns_base(base);
        return if option_parts.is_empty() {
            format!("{formatted_base}#{encoded_dialer}")
        } else {
            format!(
                "{formatted_base}#{encoded_dialer}&{}",
                option_parts.join("&")
            )
        };
    }
    format!("{}#{encoded_dialer}", format_dns_base(trimmed))
}

fn tag_policy_value_with_dialer(value: &YamlValue, dialer: &str) -> YamlValue {
    match untagged_yaml(value) {
        YamlValue::String(server) => YamlValue::String(tag_dns_server_with_dialer(server, dialer)),
        YamlValue::Sequence(items) => YamlValue::Sequence(
            items
                .iter()
                .map(|item| {
                    untagged_yaml(item).as_str().map_or_else(
                        || item.clone(),
                        |server| YamlValue::String(tag_dns_server_with_dialer(server, dialer)),
                    )
                })
                .collect(),
        ),
        YamlValue::Null
        | YamlValue::Bool(_)
        | YamlValue::Number(_)
        | YamlValue::Mapping(_)
        | YamlValue::Tagged(_) => value.clone(),
    }
}

fn is_geosite_segment(part: &str) -> bool {
    part.split_once(':')
        .is_some_and(|(prefix, _)| prefix.trim().eq_ignore_ascii_case("geosite"))
}

fn strip_geosite_segments(raw: &str) -> Option<String> {
    let whole_key_is_geosite = is_geosite_segment(raw.trim());
    let mut kept = Vec::new();
    for part in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        if is_geosite_segment(part) {
            continue;
        }
        // Mihomo parses a key starting with `geosite:` (e.g.
        // `geosite:cn,private`) as multiple geosite categories rather than a
        // literal domain; only drop bare category tokens in that form so
        // ordinary comma lists (`+.corp.example,geosite:cn,printer`) keep
        // literal hostnames like `printer`.
        if whole_key_is_geosite && !part.contains(['.', '*', '+', ':']) {
            continue;
        }
        kept.push(part);
    }
    if kept.is_empty() {
        None
    } else {
        Some(kept.join(","))
    }
}

fn policy_contains_geosite_category(policy: &serde_yaml::Mapping, category: &str) -> bool {
    policy.keys().any(|key| {
        untagged_yaml(key).as_str().is_some_and(|raw| {
            let trimmed = raw.trim();
            if trimmed.split_once(':').is_some_and(|(prefix, rest)| {
                prefix.trim().eq_ignore_ascii_case("geosite")
                    && rest
                        .split(',')
                        .any(|item| item.trim().eq_ignore_ascii_case(category))
            }) {
                return true;
            }
            trimmed.split(',').any(|part| {
                part.split_once(':').is_some_and(|(prefix, value)| {
                    prefix.trim().eq_ignore_ascii_case("geosite")
                        && value.trim().eq_ignore_ascii_case(category)
                })
            })
        })
    })
}

fn policy_contains_exact_pattern(policy: &serde_yaml::Mapping, pattern: &str) -> bool {
    policy.keys().any(|key| {
        untagged_yaml(key).as_str().is_some_and(|raw| {
            raw.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(pattern))
        })
    })
}

fn untagged_yaml(value: &YamlValue) -> &YamlValue {
    let mut current = value;
    while let YamlValue::Tagged(tagged) = current {
        current = &tagged.value;
    }
    current
}

fn flatten_yaml_merge_keys(
    entries: &serde_yaml::Mapping,
    depth: usize,
    out: &mut serde_yaml::Mapping,
) {
    if depth >= 16 {
        return;
    }
    // YAML 1.1 merge precedence: apply `<<` targets first (in reverse sequence
    // order so earlier sequence items win), then explicit keys on top.
    for (key, merged) in entries {
        if untagged_yaml(key).as_str() != Some("<<") {
            continue;
        }
        match untagged_yaml(merged) {
            YamlValue::Mapping(source) => flatten_yaml_merge_keys(source, depth + 1, out),
            YamlValue::Sequence(sources) => {
                for source in sources.iter().rev() {
                    if let YamlValue::Mapping(map) = untagged_yaml(source) {
                        flatten_yaml_merge_keys(map, depth + 1, out);
                    }
                }
            }
            YamlValue::Null
            | YamlValue::Bool(_)
            | YamlValue::Number(_)
            | YamlValue::String(_)
            | YamlValue::Tagged(_) => {}
        }
    }
    for (key, value) in entries {
        if untagged_yaml(key).as_str() == Some("<<") {
            continue;
        }
        out.insert(key.clone(), value.clone());
    }
}

fn insert_filtered_policy_entries(
    target: &mut serde_yaml::Mapping,
    entries: &serde_yaml::Mapping,
    has_geosite: bool,
    default_dialer: Option<&str>,
) {
    let mut flattened = serde_yaml::Mapping::new();
    flatten_yaml_merge_keys(entries, 0, &mut flattened);
    for (key, value) in &flattened {
        let output_key = if !has_geosite {
            if let Some(raw) = untagged_yaml(key).as_str() {
                if raw.split(',').any(is_geosite_segment) {
                    let Some(remaining) = strip_geosite_segments(raw) else {
                        continue;
                    };
                    YamlValue::String(remaining)
                } else {
                    key.clone()
                }
            } else {
                key.clone()
            }
        } else {
            key.clone()
        };
        let next_value = default_dialer.map_or_else(
            || value.clone(),
            |dialer| tag_policy_value_with_dialer(value, dialer),
        );
        target.insert(output_key, next_value);
    }
}

fn build_anti_leak_nameserver_policy(
    domestic_servers: &[String],
    profile_policy: Option<&serde_yaml::Mapping>,
    explicit_overlay_policy: Option<&serde_yaml::Mapping>,
    has_geosite: bool,
    profile_default_dialer: Option<&str>,
) -> serde_yaml::Mapping {
    let domestic_direct: Vec<String> = domestic_servers
        .iter()
        .map(|server| tag_dns_server_with_dialer(server, "DIRECT"))
        .collect();
    let domestic_seq = yaml_string_sequence(&domestic_direct);
    let mut policy = serde_yaml::Mapping::new();
    // Place explicit profile and overlay policies ahead of generated defaults
    // so split-horizon or domain-specific overrides take precedence.
    if let Some(profile_entries) = profile_policy {
        insert_filtered_policy_entries(
            &mut policy,
            profile_entries,
            has_geosite,
            profile_default_dialer,
        );
    }
    if let Some(overlay_entries) = explicit_overlay_policy {
        insert_filtered_policy_entries(&mut policy, overlay_entries, has_geosite, None);
    }
    if has_geosite {
        if !policy_contains_geosite_category(&policy, "cn") {
            policy.insert(
                YamlValue::String("geosite:cn".to_owned()),
                domestic_seq.clone(),
            );
        }
        if !policy_contains_geosite_category(&policy, "private") {
            policy.insert(
                YamlValue::String("geosite:private".to_owned()),
                domestic_seq,
            );
        }
    } else {
        for pattern in FALLBACK_DOMESTIC_POLICY_PATTERNS {
            if !policy_contains_exact_pattern(&policy, pattern) {
                policy.insert(YamlValue::String(pattern.to_owned()), domestic_seq.clone());
            }
        }
    }
    policy
}

fn ensure_non_empty_dns_list(
    overlay: &mut serde_yaml::Mapping,
    key: &str,
    fallback_servers: &[String],
) -> bool {
    if non_empty_yaml_string_list(overlay, key).is_none() {
        remove_keys_resolved(overlay, &[key]);
        overlay.insert(
            YamlValue::String(key.to_owned()),
            yaml_string_sequence(fallback_servers),
        );
        return true;
    }
    false
}

fn inherit_dns_keys(
    overlay: &mut serde_yaml::Mapping,
    profile: Option<&serde_yaml::Mapping>,
    keys: &[&str],
) {
    let Some(profile_dns) = profile else {
        return;
    };
    for name in keys {
        if merged_mapping_get(overlay, name, 0).is_some() {
            continue;
        }
        if let Some(value) = merged_mapping_get(profile_dns, name, 0) {
            overlay.insert(YamlValue::String((*name).to_owned()), value.clone());
        }
    }
}

fn strip_geosite_from_policy_key(overlay: &mut serde_yaml::Mapping, key: &str) {
    let Some(entries) = merged_mapping_get(overlay, key, 0)
        .and_then(YamlValue::as_mapping)
        .cloned()
    else {
        return;
    };
    let mut filtered = serde_yaml::Mapping::new();
    insert_filtered_policy_entries(&mut filtered, &entries, false, None);
    remove_keys_resolved(overlay, &[key]);
    if !filtered.is_empty() {
        overlay.insert(
            YamlValue::String(key.to_owned()),
            YamlValue::Mapping(filtered),
        );
    }
}

fn apply_split_anti_leak_dns(
    overlay: &mut serde_yaml::Mapping,
    profile: Option<&serde_yaml::Mapping>,
    domestic: &[String],
    overseas: Vec<String>,
    match_routes_to_proxy: bool,
    fallback_proxy_group: Option<&str>,
    has_geosite: bool,
) {
    inherit_dns_keys(overlay, profile, &ANTI_LEAK_INHERITED_DNS_KEYS);
    if !has_geosite {
        strip_geosite_from_policy_key(overlay, "proxy-server-nameserver-policy");
    }
    ensure_non_empty_dns_list(overlay, "proxy-server-nameserver", domestic);
    let synthesized_direct = ensure_non_empty_dns_list(overlay, "direct-nameserver", domestic);
    if synthesized_direct
        && merged_mapping_get(overlay, "direct-nameserver-follow-policy", 0).is_none()
    {
        overlay.insert(
            YamlValue::String("direct-nameserver-follow-policy".to_owned()),
            YamlValue::Bool(true),
        );
    }
    remove_keys_resolved(overlay, &["respect-rules", "fallback", "fallback-filter"]);
    overlay.insert(
        YamlValue::String("respect-rules".to_owned()),
        YamlValue::Bool(true),
    );
    let remote_nameservers: Vec<String> = if match_routes_to_proxy {
        overseas
    } else if let Some(group) = fallback_proxy_group {
        overseas
            .iter()
            .map(|server| tag_dns_server_with_dialer(server, group))
            .collect()
    } else {
        overseas
    };
    remove_keys_resolved(overlay, &["nameserver"]);
    overlay.insert(
        YamlValue::String("nameserver".to_owned()),
        yaml_string_sequence(&remote_nameservers),
    );
    let profile_had_respect_rules = profile
        .and_then(|profile_dns| merged_mapping_get(profile_dns, "respect-rules", 0))
        .and_then(YamlValue::as_bool)
        == Some(true);
    let profile_policy = profile
        .and_then(|profile_dns| merged_mapping_get(profile_dns, "nameserver-policy", 0))
        .and_then(YamlValue::as_mapping);
    let explicit_overlay_policy = merged_mapping_get(overlay, "nameserver-policy", 0)
        .and_then(YamlValue::as_mapping)
        .cloned();
    let merged_policy = build_anti_leak_nameserver_policy(
        domestic,
        profile_policy,
        explicit_overlay_policy.as_ref(),
        has_geosite,
        (!profile_had_respect_rules).then_some("DIRECT"),
    );
    remove_keys_resolved(overlay, &["nameserver-policy"]);
    overlay.insert(
        YamlValue::String("nameserver-policy".to_owned()),
        YamlValue::Mapping(merged_policy),
    );
}

/// Complete the overlay's `dns` section from the profile's.
///
/// When both domestic (`nameserver`) and remote anti-leak (`fallback`) servers
/// are configured, anti-leak split routing is applied so rule mode never leaks
/// unknown or international lookups (such as `GEOIP,CN` checks) to domestic
/// resolvers and `DIRECT` rules never stall on blocked direct overseas `DoH`:
/// - `nameserver` uses the remote anti-leak servers routed via proxy
///   (`respect-rules: true`, or tagged `#<group>` on `MATCH,DIRECT` profiles).
/// - `nameserver-policy` keeps explicit profile/overlay policies first, then
///   appends domestic/private defaults (`geosite:cn` / `geosite:private` when
///   `geosite.dat` is present, or suffix patterns otherwise) tagged `#DIRECT`.
/// - `proxy-server-nameserver` and `direct-nameserver` inherit non-empty
///   profile lists or default to the domestic servers, enabling
///   `direct-nameserver-follow-policy` when `direct-nameserver` is synthesized
///   (unless explicitly set) so split-horizon `DIRECT` policies keep working.
/// - `fallback` and `fallback-filter` are removed so domestic resolvers are
///   never queried before remote resolvers.
fn keep_profile_dns_routing(
    overlay: &mut serde_yaml::Mapping,
    profile: Option<&serde_yaml::Mapping>,
    match_routes_to_proxy: bool,
    fallback_proxy_group: Option<&str>,
    all_overseas_explicitly_dialed: bool,
    has_geosite: bool,
) {
    let domestic_servers = non_empty_yaml_string_list(overlay, "nameserver");
    let overseas_servers = non_empty_yaml_string_list(overlay, "fallback");

    if let (Some(domestic), Some(overseas)) = (domestic_servers, overseas_servers) {
        let all_overseas_proxyable = overseas
            .iter()
            .all(|server| !is_non_proxyable_dns_server(server) && !is_loopback_dns_server(server));
        if all_overseas_proxyable
            && (match_routes_to_proxy
                || fallback_proxy_group.is_some()
                || all_overseas_explicitly_dialed)
        {
            apply_split_anti_leak_dns(
                overlay,
                profile,
                &domestic,
                overseas,
                match_routes_to_proxy,
                fallback_proxy_group,
                has_geosite,
            );
            return;
        }
    }

    inherit_dns_keys(overlay, profile, &PROFILE_DNS_ROUTING_KEYS);
    if let Some(servers) = non_empty_yaml_string_list(overlay, "nameserver") {
        ensure_non_empty_dns_list(overlay, "proxy-server-nameserver", &servers);
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri hands commands the handle by value.
pub fn runtime_dns_ready(app: tauri::AppHandle) -> Result<bool, String> {
    let generation = crate::speed_test::speed_test_ready_generation()?;
    let state = app.state::<crate::core_manager::CoreState>();
    let ready = {
        let core = crate::backend_event::lock_best_effort(&state.0);
        core.last_port().is_some_and(|port| port != 0) && core.confirmed_runtime_config().is_some()
    };
    if crate::speed_test::speed_test_ready_generation()? != generation {
        return Err("Core configuration changed during the DNS readiness read".to_owned());
    }
    Ok(ready)
}

fn confirmed_tunnels(source: &str) -> Result<JsonValue, String> {
    let document: YamlValue = serde_yaml::from_str(source)
        .map_err(|error| format!("Invalid confirmed runtime configuration: {error}"))?;
    let mapping = document
        .as_mapping()
        .ok_or("Confirmed runtime configuration must be a mapping")?;
    match merged_mapping_get(mapping, "tunnels", 0) {
        None => Ok(serde_json::json!([])),
        Some(tunnels) if tunnels.is_sequence() => {
            serde_json::to_value(tunnels).map_err(|error| error.to_string())
        }
        Some(_) => Err("Confirmed tunnels must be a sequence".to_owned()),
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
pub async fn read_confirmed_tunnels(app: tauri::AppHandle) -> Result<JsonValue, String> {
    tokio::task::spawn_blocking(move || read_confirmed_tunnels_inner(&app))
        .await
        .map_err(|error| format!("Tunnels read task failed: {error}"))?
}

fn read_confirmed_tunnels_inner(app: &tauri::AppHandle) -> Result<JsonValue, String> {
    let generation = crate::speed_test::speed_test_ready_generation()?;
    let state = app.state::<crate::core_manager::CoreState>();
    let core = crate::backend_event::lock_best_effort(&state.0);
    if core.last_port().is_none() || core.runtime_reload_unconfirmed() {
        return Err("Tunnels require a running core with a confirmed configuration".to_owned());
    }
    let source = core
        .confirmed_runtime_config()
        .ok_or("Tunnels require a confirmed runtime configuration")?
        .to_owned();
    let instance = core.instance_revision();
    drop(core);
    let result = confirmed_tunnels(&source)?;
    {
        let current = crate::backend_event::lock_best_effort(&state.0);
        if current.instance_revision() != instance
            || current.last_port().is_none()
            || current.runtime_reload_unconfirmed()
        {
            return Err("Core changed during the tunnels read".to_owned());
        }
    }
    if crate::speed_test::speed_test_ready_generation()? != generation {
        return Err("Core configuration changed during the tunnels read".to_owned());
    }
    Ok(result)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DnsApplied {
    Unchanged,
    Confirmed,
}

#[derive(serde::Serialize)]
#[serde(tag = "delivery", content = "message", rename_all = "camelCase")]
pub enum DnsFailure {
    Unsent(String),
    Rejected(String),
    Unknown(String),
}

// Only preparation uses implicit error conversion. All failures after the
// PUT must explicitly distinguish rejection from a possibly applied write.
impl From<String> for DnsFailure {
    fn from(message: String) -> Self {
        Self::Unsent(message)
    }
}

impl From<&str> for DnsFailure {
    fn from(message: &str) -> Self {
        Self::Unsent(message.to_owned())
    }
}

#[tauri::command]
pub async fn apply_runtime_dns(
    app: tauri::AppHandle,
    enabled: bool,
    dns: Option<JsonValue>,
    generation: Option<u64>,
) -> Result<DnsApplied, DnsFailure> {
    apply_runtime_dns_inner(app, enabled, dns, false, generation).await
}

/// A lightweight-mode reload has no page to restore the saved DNS preference.
pub(crate) async fn restore_saved_dns(app: tauri::AppHandle) -> Result<(), String> {
    let is_shutting_down = || {
        app.try_state::<crate::network_coordinator::NetworkCoordinatorHandle>()
            .is_some_and(|c| c.is_shutdown())
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if is_shutting_down() {
            return Ok(());
        }
        match restore_saved_dns_once(app.clone()).await {
            Err(error) if retryable_dns_contention(&error) && is_shutting_down() => return Ok(()),
            Err(error) if retryable_dns_contention(&error) && Instant::now() < deadline => {
                tokio::time::sleep(
                    Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now())),
                )
                .await;
                if is_shutting_down() {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(error);
                }
            }
            result => return result,
        }
    }
}

fn retryable_dns_contention(error: &str) -> bool {
    matches!(
        error,
        "Proxy mode is changing; retry the runtime update"
            | "Subscription fallback is active; retry the runtime update"
            | "Subscription mode restoration is pending; retry the runtime update"
            | "DNS update unavailable during core startup or reload"
    ) || error == crate::config_manager::RUN_CONFIG_BUSY
        || error.starts_with("DNS_READ_RETRY: ")
}

async fn restore_saved_dns_once(app: tauri::AppHandle) -> Result<(), String> {
    if app.get_webview_window("main").is_some() {
        return Ok(());
    }
    apply_runtime_dns_inner(app, true, None, true, None)
        .await
        .map(drop)
        .map_err(|error| match error {
            DnsFailure::Unsent(message)
            | DnsFailure::Rejected(message)
            | DnsFailure::Unknown(message) => message,
        })
}

// Keep these defaults identical to buildDnsRewritePayload in dns-shared.js.
fn saved_dns_payload(nameservers: Option<&[String]>, fallbacks: Option<&[String]>) -> JsonValue {
    serde_json::json!({
        "enable": true,
        "listen": "127.0.0.1:1053",
        "ipv6": false,
        "enhanced-mode": "fake-ip",
        "fake-ip-range": "198.18.0.0/16",
        "fake-ip-filter": [
            "*.lan", "*.local", "*.localhost", "*.localdomain",
            "localhost.ptlogin2.qq.com", "*.msftncsi.com", "*.srv.nintendo.net",
            "*.stun.playstation.net", "xbox.*.microsoft.com", "*.xboxlive.com",
            "*.stun.steamwire.com", "stun.*",
        ],
        "default-nameserver": ["223.5.5.5", "119.29.29.29", "1.1.1.1", "8.8.8.8"],
        "nameserver": nameservers.map_or_else(
            || serde_json::json!(["https://doh.pub/dns-query", "https://dns.alidns.com/dns-query"]),
            |values| serde_json::json!(values),
        ),
        "fallback": fallbacks.map_or_else(
            || serde_json::json!(["https://dns.cloudflare.com/dns-query", "https://dns.google/dns-query"]),
            |values| serde_json::json!(values),
        ),
    })
}

async fn apply_runtime_dns_inner(
    app: tauri::AppHandle,
    enabled: bool,
    dns: Option<JsonValue>,
    background_only: bool,
    generation: Option<u64>,
) -> Result<DnsApplied, DnsFailure> {
    let admitted_generation = generation.unwrap_or_else(crate::speed_test::speed_test_generation);
    let mode_guard = crate::core_manager::core::subscription::lock_mode_for_overlay(&app)
        .await
        .map_err(String::from)?;
    tokio::task::spawn_blocking(move || {
        // Mode lock precedes the config lock, as on combined rebuilds and
        // override removal. Keep both until live reads and reload finish.
        let _mode = mode_guard;
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(5))?;
        let is_shutting_down = || {
            app.try_state::<crate::network_coordinator::NetworkCoordinatorHandle>()
                .is_some_and(|c| c.is_shutdown())
        };
        if crate::speed_test::speed_test_generation() != admitted_generation {
            return Err(DnsFailure::Unsent(if background_only {
                "DNS_READ_RETRY: core changed before DNS admission".to_owned()
            } else {
                DNS_UPDATE_RETIRED.to_owned()
            }));
        }
        // A newly opened page owns current/unsaved choices. It performs its
        // startup restoration; a previously queued background restore yields.
        if background_only && (app.get_webview_window("main").is_some() || is_shutting_down()) {
            return Ok(DnsApplied::Unchanged);
        }
        // Read saved intent only after admission. A page may have opened,
        // saved another preference and closed while this worker waited.
        let (requested_enabled, requested_dns) = if background_only {
            let settings_state = app.state::<crate::SettingsState>();
            let settings = crate::backend_event::lock_best_effort(&settings_state.0);
            let Some(saved_enabled) = settings.dns_rewrite_enabled else {
                // A returning page may still hold the legacy local-storage
                // choice. Wait for migration instead of inventing an on value.
                return Ok(DnsApplied::Unchanged);
            };
            (
                saved_enabled,
                Some(saved_dns_payload(
                    settings.dns_nameservers.as_deref(),
                    settings.dns_fallbacks.as_deref(),
                )),
            )
        } else {
            (enabled, dns)
        };
        if crate::prism::pipeline::core_start_in_progress() {
            return Err("DNS update unavailable during core startup or reload".into());
        }
        let state = app.state::<crate::core_manager::CoreState>();
        let (port, secret, instance, source) = {
            let core = crate::backend_event::lock_best_effort(&state.0);
            let port = core.last_port().ok_or("Core is stopped")?;
            if core.runtime_reload_unconfirmed() {
                return Err(DnsFailure::Unknown(
                    "DNS update requires a confirmed core configuration; restart the core first"
                        .to_owned(),
                ));
            }
            let source = core.applied().ok_or(
                "DNS update requires a confirmed core configuration; reload or restart first",
            )?;
            // A recreated page confirms its saved-off preference through this
            // command too. A fresh confirmed core needs no disabling reload.
            if !requested_enabled && !core.dns_overlay_applied() {
                return Ok(DnsApplied::Unchanged);
            }
            if port == 0 {
                return Err("DNS update requires an enabled core controller".into());
            }
            (
                port,
                core.last_secret().to_owned(),
                core.started_at(),
                std::sync::Arc::clone(&source.text),
            )
        };
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|error| error.to_string())?;
        let diagnostics = crate::speed_test::ReloadGuard::acquire();
        let same_instance = || {
            let core = crate::backend_event::lock_best_effort(&state.0);
            core.last_port() == Some(port)
                && core.last_secret() == secret
                && core.started_at() == instance
        };
        let same_core = || same_instance() && !crate::prism::pipeline::core_start_in_progress();
        let current_error = |error: String| {
            if same_instance() {
                error
            } else {
                format!("{DNS_UPDATE_RETIRED}: {error}")
            }
        };
        let read_error = |error: reqwest::Error| {
            let retryable = error.is_connect()
                || error.is_timeout()
                || error.status().is_some_and(|status| status.is_server_error());
            let message = error.without_url().to_string();
            current_error(if background_only && retryable {
                format!("DNS_READ_RETRY: {message}")
            } else {
                message
            })
        };
        let general_response = ClashApi::new(port, &secret)
            .request_blocking(&client, &ClashRequest::get_configs())
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(read_error)?;
        let live = read_controller_json(general_response, "live general config", background_only)
            .map_err(current_error)?;
        if background_only && (app.get_webview_window("main").is_some() || is_shutting_down()) {
            return Ok(DnsApplied::Unchanged);
        }
        let proxy_response = ClashApi::new(port, &secret)
            .request_blocking(&client, &ClashRequest::proxies())
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(read_error)?;
        let proxies = read_controller_json(proxy_response, "live proxy snapshot", background_only)
            .map_err(current_error)?;
        let has_geosite = crate::core_manager::resolve_app_paths(&app)
            .ok()
            .is_some_and(|paths| core_has_geosite(&paths.core_dir));
        let mut candidate = dns_candidate_with_context(
            source.base(),
            &live,
            requested_enabled,
            requested_dns.as_ref(),
            has_geosite,
            Some(&proxies),
        )
        .map_err(current_error)?;
        let selections =
            preserve_selector_choices(&mut candidate, &proxies).map_err(current_error)?;
        #[cfg(any(windows, target_os = "macos"))]
        crate::kernel::reload::require_closed_device(&candidate).map_err(current_error)?;
        let payload = serde_yaml::to_string(&candidate)
            .map_err(|error| current_error(error.to_string()))?;
        crate::speed_test::validate_diagnostic_ports_with_held(
            &payload,
            crate::speed_test::held_port(&app),
        )
        .map_err(current_error)?;
        if !same_core() {
            return Err(current_error("Core changed during DNS update".to_owned()).into());
        }
        // DNS is an overlay. Preserve its pre-overlay base for disable/reapply;
        // a save-only disk candidate must never become this reload's source.
        let mut route = crate::speed_test::route_with_base(&candidate, None);
        route.dns.overlay = requested_enabled;
        if background_only && (app.get_webview_window("main").is_some() || is_shutting_down()) {
            return Ok(DnsApplied::Unchanged);
        }
        let (checked, report) = crate::kernel::preflight::Preflight::run(
            zephyr_kernel::ReloadSource::Inline(&payload),
            zephyr_kernel::Canonical::Parsed(&candidate),
        )
        .map_err(current_error)?;
        let revision = crate::config_manager::next_reload_revision();
        route.revision = Some(revision);
        route.report = report;
        let sent = crate::kernel::reload::ReloadExecutor::prepare(
            &app,
            &route.dns,
            port,
            &secret,
            zephyr_kernel::ReloadCause::DnsOverlay,
            &checked,
        )
        .map_err(current_error)?
        .reload_sync(&client);
        let projection = checked.into_projection();
        route.confirmed_config = Some(source.with_dns(payload, projection));
        let unknown = |message| DnsFailure::Unknown(current_error(message));
        match sent {
            Ok(reload_response) if reload_response.status().is_success() => {
                if !same_core() {
                    return Err(unknown(
                        "DNS update outcome is unconfirmed; core changed during update".to_owned(),
                    ));
                }
                let selections_preserved =
                    match restore_selector_choices(port, &secret, &selections, same_core) {
                        Ok(preserved) => preserved,
                        Err(error) => {
                            if same_core() {
                                crate::speed_test::reconcile_unknown_listener(
                                    &app,
                                    route.group_owned,
                                    instance,
                                );
                            }
                            drop(diagnostics);
                            crate::speed_test::notify_reloaded(&app);
                            return Err(unknown(format!(
                                "DNS update outcome is unconfirmed; proxy selections could not be restored: {error}"
                            )));
                        }
                    };
                if !same_core() {
                    return Err(unknown(
                        "DNS update outcome is unconfirmed; core changed during selection restore"
                            .to_owned(),
                    ));
                }
                if !crate::speed_test::confirm_listener(&app, route, port, &secret, instance) {
                    return Err(unknown(
                        "DNS update outcome is unconfirmed; runtime confirmation was not accepted"
                            .to_owned(),
                    ));
                }
                {
                    let core = crate::backend_event::lock_best_effort(&state.0);
                    let retired = core.run_ref().is_none_or(|run| run.apply != revision)
                        || core.last_port() != Some(port)
                        || core.last_secret() != secret
                        || core.started_at() != instance;
                    let starting = crate::prism::pipeline::core_start_in_progress();
                    drop(core);
                    if retired {
                        return Err(DnsFailure::Unknown(DNS_UPDATE_RETIRED.to_owned()));
                    }
                    if starting {
                        return Err(DnsFailure::Unknown(
                            "DNS update outcome is unconfirmed; core changed during confirmation"
                                .to_owned(),
                        ));
                    }
                }
                if let Some((previous_generation, generation)) = diagnostics.finish_preserving() {
                    let _ = app.emit(
                        "diagnostics-invalidated",
                        serde_json::json!({
                            "selectionsPreserved": selections_preserved,
                            "rulesChanged": false,
                            "previousGeneration": previous_generation,
                            "generation": generation,
                        }),
                    );
                } else {
                    crate::speed_test::notify_reloaded(&app);
                }
                Ok(DnsApplied::Confirmed)
            }
            Ok(reload_response) => Err(DnsFailure::Rejected(current_error(format!(
                "Core rejected DNS update with HTTP {}",
                reload_response.status()
            )))),
            Err(error) => {
                if !same_instance() {
                    return Err(DnsFailure::Unknown(DNS_UPDATE_RETIRED.to_owned()));
                }
                if crate::config_manager::reload_may_still_land(&error) {
                    if same_core() {
                        crate::speed_test::reconcile_unknown_listener(
                            &app,
                            route.group_owned,
                            instance,
                        );
                    }
                    drop(diagnostics);
                    crate::speed_test::notify_reloaded(&app);
                    return Err(unknown(
                        "DNS update outcome is unconfirmed; restart the core, then retry"
                            .to_owned(),
                    ));
                }
                Err(DnsFailure::Unsent(current_error(format!(
                    "DNS update did not reach the core: {}",
                    error.without_url()
                ))))
            }
        }
    })
    .await
    .map_err(|_join| DnsFailure::Unknown("DNS update outcome is unconfirmed after task interruption".to_owned()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_delivery_errors_distinguish_failed_preparation_rejection_and_unknown() {
        for (failure, delivery) in [
            (DnsFailure::from("fixture"), "unsent"),
            (DnsFailure::Rejected("fixture".to_owned()), "rejected"),
            (DnsFailure::Unknown("fixture".to_owned()), "unknown"),
        ] {
            assert_eq!(
                serde_json::to_value(failure).unwrap(),
                serde_json::json!({"delivery": delivery, "message": "fixture"})
            );
        }
        assert_eq!(
            serde_json::to_value(DnsApplied::Unchanged).unwrap(),
            "unchanged"
        );
        assert_eq!(
            serde_json::to_value(DnsApplied::Confirmed).unwrap(),
            "confirmed"
        );
    }

    #[test]
    fn confirmed_tunnels_default_only_when_the_field_is_absent() {
        assert_eq!(
            confirmed_tunnels("mode: rule").unwrap(),
            serde_json::json!([])
        );
        assert_eq!(
            confirmed_tunnels("tunnels: [{network: tcp, address: '127.0.0.1:80'}]").unwrap(),
            serde_json::json!([{"network": "tcp", "address": "127.0.0.1:80"}])
        );
        for source in ["tunnels: null", "tunnels: {}", "tunnels: invalid", "[]"] {
            assert!(confirmed_tunnels(source).is_err());
        }
    }

    #[tokio::test]
    async fn selector_restore_continues_after_an_unaddressable_group() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut snapshot, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _read = snapshot.read(&mut request).await.unwrap();
            let body = r#"{"proxies":{"50%20off":{"type":"Selector","now":"a","all":["a","b"]},"GLOBAL":{"type":"Selector","now":"DIRECT","all":["DIRECT","manual"]}}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            snapshot.write_all(response.as_bytes()).await.unwrap();
            drop(snapshot);
            let (mut selection, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), async {
                while !received.windows(2).any(|pair| pair == b"\r\n") {
                    let count = selection.read(&mut request).await.unwrap();
                    assert!(count > 0, "request ended before its first line");
                    received.extend_from_slice(&request[..count]);
                    assert!(received.len() <= 8192, "request line exceeds fixture limit");
                }
            })
            .await
            .unwrap();
            assert!(String::from_utf8_lossy(&received).starts_with("PUT /proxies/GLOBAL "));
            selection
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let result = restore_selector_choices_within(
            port,
            "secret",
            &[
                ("50%20off".to_owned(), "b".to_owned()),
                ("GLOBAL".to_owned(), "manual".to_owned()),
            ],
            || true,
            false,
            Duration::from_secs(2),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(result.unwrap_err().starts_with("50%20off:"));
    }

    #[tokio::test]
    async fn selection_restore_deadline_covers_the_snapshot_body() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _read = socket.read(&mut request).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
                .await
                .unwrap();
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if socket.write_all(b" ").await.is_err() {
                    break;
                }
            }
        });
        let result = restore_selector_choices_within(
            port,
            "secret",
            &[],
            || true,
            false,
            Duration::from_millis(100),
        )
        .await;
        server.abort();
        assert_eq!(result.unwrap_err(), "Proxy selection restoration timed out");
    }

    /// A synchronous core-identity check that outlasts the restore budget;
    /// `tokio::time::timeout` cannot preempt it, so the deadline recheck must.
    fn slow_same_core_check() -> bool {
        std::thread::sleep(Duration::from_millis(150));
        true
    }

    #[tokio::test]
    async fn unchanged_selection_snapshot_cannot_succeed_after_its_deadline() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _read = socket.read(&mut request).await.unwrap();
            let body = r#"{"proxies":{}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let result = restore_selector_choices_within(
            port,
            "secret",
            &[],
            slow_same_core_check,
            false,
            Duration::from_millis(100),
        )
        .await;
        server.abort();
        assert_eq!(result.unwrap_err(), "Proxy selection restoration timed out");
    }

    #[test]
    fn a_same_process_reload_does_not_clear_an_unknown_runtime() {
        let mut core = crate::core_manager::core::CoreData::new();
        let instance = Instant::now();
        core.set_started_at(Some(instance));
        core.set_speed_test_group_owned(Some(true));
        core.set_confirmed_runtime_config(Some("mode: rule\n".to_owned()));
        core.mark_runtime_reload_unconfirmed();
        core.set_speed_test_group_owned(Some(false));
        core.set_speed_test_group_owned(Some(true));
        assert_eq!(core.speed_test_group_owned(), None);
        core.set_last_port(Some(9090));
        core.set_started_at(Some(instance));
        core.set_confirmed_runtime_config(Some("mode: global\n".to_owned()));
        core.set_speed_test_listener(Some(crate::speed_test::Listener {
            port: 7891,
            auth: None,
        }));
        assert!(core.runtime_reload_unconfirmed());
        assert!(core.confirmed_runtime_config().is_none());
        assert!(core.speed_test_listener().is_none());
        core.set_started_at(Some(instance + Duration::from_secs(1)));
        core.set_speed_test_group_owned(Some(true));
        core.set_confirmed_runtime_config(Some("mode: rule\n".to_owned()));
        assert!(!core.runtime_reload_unconfirmed());
        assert_eq!(core.speed_test_group_owned(), Some(true));
        assert_eq!(core.confirmed_runtime_config(), Some("mode: rule\n"));
    }

    #[test]
    fn selector_names_needing_no_write_can_survive_a_reload() {
        let mut candidate: YamlValue = serde_yaml::from_str(
            "proxy-groups: [{name: '50%20off', type: select, proxies: [DIRECT]}]\n",
        )
        .unwrap();
        let live = serde_json::json!({"proxies": {
            "50%20off": {"type": "Selector", "now": "DIRECT", "all": ["DIRECT"]},
            "GLOBAL": {"type": "Selector", "now": "DIRECT", "all": ["DIRECT"]}
        }});
        let choices = preserve_selector_choices(&mut candidate, &live).unwrap();
        assert!(changed_selector_choices(&choices, &live)
            .unwrap()
            .0
            .is_empty());
        assert_eq!(candidate["proxy-groups"][0]["default-selected"], "DIRECT");
        assert!(proxy_group_url(9090, "50%20off").is_err());
    }

    #[test]
    fn rebuild_preserves_existing_choices_and_accepts_new_groups() {
        let mut candidate: YamlValue = serde_yaml::from_str(
            "profile: {store-selected: false}\nproxy-groups:\n\
            - {name: existing, type: select, use: [provider]}\n\
            - {name: added, type: select, proxies: [DIRECT]}\n",
        )
        .unwrap();
        let before = serde_json::json!({"proxies": {
            "existing": {"type": "Selector", "now": "remote-b"},
            "GLOBAL": {"type": "Selector", "now": "existing"}
        }});
        let selections = preserve_selector_choices_inner(&mut candidate, &before, true).unwrap();
        assert_eq!(candidate["proxy-groups"][0]["default-selected"], "remote-b");
        assert!(candidate["proxy-groups"][1]
            .get("default-selected")
            .is_none());
        let after = serde_json::json!({"proxies": {
            "existing": {"type": "Selector", "now": "remote-a", "all": ["remote-a", "remote-b"]},
            "added": {"type": "Selector", "now": "DIRECT", "all": ["DIRECT"]},
            "GLOBAL": {"type": "Selector", "now": "DIRECT", "all": ["DIRECT", "existing"]}
        }});
        assert_eq!(
            changed_selector_choices_inner(&selections, &after, true).unwrap(),
            (vec![("existing", "remote-b"), ("GLOBAL", "existing")], true)
        );
        let removed = serde_json::json!({"proxies": {
            "existing": {"type": "Selector", "now": "remote-a", "all": ["remote-a"]}
        }});
        assert!(changed_selector_choices_inner(&selections, &removed, true)
            .unwrap()
            .0
            .is_empty());
    }

    #[test]
    fn dns_overlay_resolves_node_servers_without_the_fallback_filter() {
        let source = "dns: {enable: true, nameserver: [192.0.2.1]}\nproxies: []\n";
        let dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["https://dns.google/dns-query"],
        });
        let candidate = dns_candidate(source, &serde_json::json!({}), true, Some(&dns)).unwrap();
        assert_eq!(
            candidate["dns"]["proxy-server-nameserver"],
            serde_yaml::from_str::<YamlValue>("[https://doh.pub/dns-query]").unwrap()
        );
    }

    #[test]
    fn dns_overlay_keeps_the_profile_dns_routing() {
        let source = "proxies:\n  - {name: Proxy, type: hysteria2, server: 192.0.2.10, port: 443}\ndns:\n  enable: true\n  nameserver: [192.0.2.1]\n  proxy-server-nameserver: [192.0.2.53]\n  fallback-filter: {geoip: false}\n  nameserver-policy: {'+.lan': 192.0.2.9}\nrules:\n  - MATCH,Proxy\n";
        let dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["https://dns.google/dns-query"],
        });
        let candidate =
            dns_candidate_with_geosite(source, &serde_json::json!({}), true, Some(&dns), true)
                .unwrap();
        let out = &candidate["dns"];
        assert_eq!(
            out["proxy-server-nameserver"][0].as_str(),
            Some("192.0.2.53")
        );
        assert_eq!(
            out["direct-nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
        assert_eq!(out["respect-rules"].as_bool(), Some(true));
        assert!(out.get("fallback").is_none());
        assert!(out.get("fallback-filter").is_none());
        assert_eq!(
            out["nameserver"][0].as_str(),
            Some("https://dns.google/dns-query")
        );
        assert_eq!(
            out["nameserver-policy"]["+.lan"].as_str(),
            Some("192.0.2.9#DIRECT")
        );
        assert_eq!(
            out["nameserver-policy"]["geosite:cn"][0].as_str(),
            Some("https://doh.pub/dns-query#DIRECT")
        );
        assert_eq!(
            out["nameserver-policy"]["geosite:private"][0].as_str(),
            Some("https://doh.pub/dns-query#DIRECT")
        );
    }

    #[test]
    fn dns_overlay_fixes_respect_rules_false_and_empty_direct_nameserver() {
        let source = "\
proxies:
  - {name: YKKCLOUD, type: hysteria2, server: 192.0.2.10, port: 443}
dns:
  enable: true
  respect-rules: false
  fallback: []
  fallback-filter: {geoip: true, geoip-code: CN}
  proxy-server-nameserver: [119.29.29.29, 'https://dns.alidns.com/dns-query']
  direct-nameserver: []
rules:
  - PROCESS-NAME,Spotify.exe,DIRECT
  - GEOIP,CN,DIRECT
  - MATCH,YKKCLOUD
";
        let dns = saved_dns_payload(None, None);
        let candidate =
            dns_candidate_with_geosite(source, &serde_json::json!({}), true, Some(&dns), true)
                .unwrap();
        let out = &candidate["dns"];
        assert_eq!(out["respect-rules"].as_bool(), Some(true));
        assert!(out.get("fallback").is_none());
        assert!(out.get("fallback-filter").is_none());
        assert_eq!(
            out["nameserver"],
            serde_yaml::from_str::<YamlValue>(
                "[https://dns.cloudflare.com/dns-query, https://dns.google/dns-query]"
            )
            .unwrap()
        );
        assert_eq!(
            out["proxy-server-nameserver"][0].as_str(),
            Some("119.29.29.29")
        );
        assert_eq!(
            out["direct-nameserver"],
            serde_yaml::from_str::<YamlValue>(
                "[https://doh.pub/dns-query, https://dns.alidns.com/dns-query]"
            )
            .unwrap()
        );
        assert_eq!(out["direct-nameserver-follow-policy"].as_bool(), Some(true));
        assert_eq!(
            out["nameserver-policy"]["geosite:cn"],
            serde_yaml::from_str::<YamlValue>(
                "[https://doh.pub/dns-query#DIRECT, https://dns.alidns.com/dns-query#DIRECT]"
            )
            .unwrap()
        );
    }

    #[test]
    fn dns_overlay_without_geosite_uses_suffix_policies_without_geosite_keys() {
        let source = "proxies: [{name: Proxy, type: hysteria2, server: 192.0.2.10, port: 443}]\ndns: {enable: true}\nrules: ['GEOIP,CN,DIRECT', 'MATCH,Proxy']\n";
        let dns = saved_dns_payload(None, None);
        let candidate =
            dns_candidate_with_geosite(source, &serde_json::json!({}), true, Some(&dns), false)
                .unwrap();
        let policy = candidate["dns"]["nameserver-policy"].as_mapping().unwrap();
        assert!(
            policy
                .keys()
                .all(|key| !key.as_str().unwrap_or("").starts_with("geosite:")),
            "must not emit geosite: keys when geosite.dat is absent"
        );
        assert_eq!(
            policy[YamlValue::String("+.cn".to_owned())][0].as_str(),
            Some("https://doh.pub/dns-query#DIRECT")
        );
        assert_eq!(
            policy[YamlValue::String("*.lan".to_owned())][0].as_str(),
            Some("https://doh.pub/dns-query#DIRECT")
        );
    }

    #[test]
    fn dns_overlay_match_direct_tags_remote_dns_with_primary_proxy_group() {
        let source = "\
proxy-groups:
  - {name: AdBlock, type: select, proxies: [REJECT, DIRECT]}
  - {name: ZEPHYR-SPEED-TEST, type: select, proxies: [HK-01]}
  - {name: '🚀 Proxy', type: select, proxies: [HK-01, DIRECT]}
proxies:
  - {name: HK-01, type: socks5, server: 192.0.2.10, port: 1080}
rules:
  - DOMAIN-SUFFIX,google.com,'🚀 Proxy'
  - GEOIP,CN,DIRECT
  - MATCH,DIRECT
";
        let dns = saved_dns_payload(None, None);
        let candidate =
            dns_candidate_with_geosite(source, &serde_json::json!({}), true, Some(&dns), true)
                .unwrap();
        let out = &candidate["dns"];
        assert_eq!(
            out["nameserver"][0].as_str(),
            Some("https://dns.cloudflare.com/dns-query#🚀%20Proxy")
        );
        assert_eq!(
            out["nameserver"][1].as_str(),
            Some("https://dns.google/dns-query#🚀%20Proxy")
        );
        assert_eq!(
            out["proxy-server-nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
        assert_eq!(
            out["direct-nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
    }

    #[test]
    fn dns_overlay_preserves_profile_geosite_and_non_empty_direct_nameserver() {
        let source = "\
proxies:
  - {name: Proxy, type: hysteria2, server: 192.0.2.10, port: 443}
dns:
  enable: true
  direct-nameserver: [223.6.6.6]
  nameserver-policy:
    'geosite:cn,private': [114.114.114.114]
    '+.corp.lan': 10.0.0.53
rules:
  - MATCH,Proxy
";
        let dns = saved_dns_payload(None, None);
        let candidate =
            dns_candidate_with_geosite(source, &serde_json::json!({}), true, Some(&dns), true)
                .unwrap();
        let out = &candidate["dns"];
        assert_eq!(out["direct-nameserver"][0].as_str(), Some("223.6.6.6"));
        let policy = out["nameserver-policy"].as_mapping().unwrap();
        assert!(policy
            .get(YamlValue::String("geosite:cn".to_owned()))
            .is_none());
        assert!(policy
            .get(YamlValue::String("geosite:private".to_owned()))
            .is_none());
        assert_eq!(
            policy[YamlValue::String("geosite:cn,private".to_owned())][0].as_str(),
            Some("114.114.114.114#DIRECT")
        );
        assert_eq!(
            policy[YamlValue::String("+.corp.lan".to_owned())].as_str(),
            Some("10.0.0.53#DIRECT")
        );
    }

    #[test]
    fn dns_overlay_single_list_mode_keeps_profile_fallback_filter() {
        let source = "\
dns:
  enable: true
  nameserver: [192.0.2.1]
  fallback-filter: {geoip: false}
  direct-nameserver: []
";
        let dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": [],
        });
        let candidate =
            dns_candidate_with_geosite(source, &serde_json::json!({}), true, Some(&dns), true)
                .unwrap();
        let out = &candidate["dns"];
        assert_eq!(
            out["nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
        assert_eq!(out["fallback-filter"]["geoip"].as_bool(), Some(false));
        assert_eq!(
            out["direct-nameserver"],
            serde_yaml::from_str::<YamlValue>("[]").unwrap(),
            "single-list mode must not synthesize direct-nameserver"
        );
        assert_eq!(
            out["proxy-server-nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
    }

    #[test]
    fn tag_dns_server_with_dialer_handles_uri_and_special_forms() {
        assert_eq!(
            tag_dns_server_with_dialer("https://doh.pub/dns-query", "DIRECT"),
            "https://doh.pub/dns-query#DIRECT"
        );
        assert_eq!(
            tag_dns_server_with_dialer("tls://223.5.5.5", "DIRECT"),
            "tls://223.5.5.5#DIRECT"
        );
        assert_eq!(
            tag_dns_server_with_dialer("223.5.5.5", "DIRECT"),
            "223.5.5.5#DIRECT"
        );
        assert_eq!(
            tag_dns_server_with_dialer("[2400:3200::1]", "DIRECT"),
            "[2400:3200::1]#DIRECT"
        );
        assert_eq!(
            tag_dns_server_with_dialer("2400:3200::1", "DIRECT"),
            "[2400:3200::1]#DIRECT"
        );
        assert_eq!(
            tag_dns_server_with_dialer("https://doh.pub/dns-query#Custom", "DIRECT"),
            "https://doh.pub/dns-query#Custom"
        );
        assert_eq!(
            tag_dns_server_with_dialer("https://dns.google/dns-query#h3=false", "Proxy"),
            "https://dns.google/dns-query#Proxy&h3=false"
        );
        assert_eq!(
            tag_dns_server_with_dialer(
                "https://dns.google/dns-query#disable-ipv6=true&h3=false",
                "Proxy"
            ),
            "https://dns.google/dns-query#Proxy&disable-ipv6=true&h3=false"
        );
        assert_eq!(
            tag_dns_server_with_dialer("https://dns.google/dns-query#Custom&h3=false", "Proxy"),
            "https://dns.google/dns-query#Custom&h3=false"
        );
        assert_eq!(
            tag_dns_server_with_dialer("https://dns.google/dns-query", "50% Proxy"),
            "https://dns.google/dns-query#50%25%20Proxy"
        );
        assert_eq!(
            tag_dns_server_with_dialer("https://dns.google/dns-query#h3=false", "100%20off"),
            "https://dns.google/dns-query#100%2520off&h3=false"
        );
        assert_eq!(tag_dns_server_with_dialer("system", "DIRECT"), "system");
        assert_eq!(
            tag_dns_server_with_dialer("dhcp://en0", "DIRECT"),
            "dhcp://en0"
        );
        assert_eq!(
            tag_dns_server_with_dialer("rcode:refused", "DIRECT"),
            "rcode:refused"
        );
    }

    #[test]
    fn core_has_geosite_requires_non_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!core_has_geosite(dir.path()));
        std::fs::write(dir.path().join("geosite.dat"), b"").unwrap();
        assert!(!core_has_geosite(dir.path()));
        std::fs::write(dir.path().join("geosite.dat"), b"data").unwrap();
        assert!(core_has_geosite(dir.path()));
    }

    #[test]
    fn dns_preserves_nested_and_tagged_merge_routing() {
        for source in [
            "<<: [{<<: {rules: ['MATCH,DIRECT']}}, {rules: ['MATCH,REJECT']}]\n",
            "<<: !custom {rules: ['MATCH,DIRECT']}\n",
        ] {
            let original: YamlValue = serde_yaml::from_str(source).unwrap();
            for enabled in [true, false] {
                let dns = serde_json::json!({"enable": true});
                let candidate =
                    dns_candidate(source, &serde_json::json!({}), enabled, Some(&dns)).unwrap();
                assert_eq!(candidate["<<"], original["<<"]);
                assert_eq!(
                    crate::prism::host::effective_runtime_rules(&candidate).unwrap(),
                    serde_yaml::from_str::<YamlValue>("['MATCH,DIRECT']").unwrap()
                );
                assert!(candidate.get("rules").is_none());
            }
        }
    }

    #[test]
    fn dns_preserves_live_selector_choices_on_enable_and_disable() {
        let source = "profile: {store-selected: false}\n\
            proxy-groups:\n\
            - {name: manual, type: select, proxies: [a, b], default-selected: a}\n\
            - {name: provider, type: select, use: [remote]}\n\
            - {name: automatic, type: url-test, proxies: [a, b]}\n";
        let proxies = serde_json::json!({ "proxies": {
            "manual": { "type": "Selector", "now": "b" },
            "provider": { "type": "Selector", "now": "downloaded-node" },
            "automatic": { "type": "URLTest", "now": "b" },
            "GLOBAL": { "type": "Selector", "now": "manual" },
        }});
        let dns = serde_json::json!({ "enable": true });
        for enabled in [true, false] {
            let mut candidate =
                dns_candidate(source, &serde_json::json!({}), enabled, Some(&dns)).unwrap();
            assert_eq!(
                preserve_selector_choices(&mut candidate, &proxies).unwrap(),
                vec![
                    ("manual".to_owned(), "b".to_owned()),
                    ("provider".to_owned(), "downloaded-node".to_owned()),
                    ("GLOBAL".to_owned(), "manual".to_owned()),
                ]
            );
            assert_eq!(
                candidate["profile"]["store-selected"].as_bool(),
                Some(false)
            );
            assert_eq!(
                candidate["proxy-groups"][0]["default-selected"].as_str(),
                Some("b")
            );
            assert_eq!(
                candidate["proxy-groups"][1]["default-selected"].as_str(),
                Some("downloaded-node")
            );
            assert!(candidate["proxy-groups"][2]
                .get("default-selected")
                .is_none());
        }
        let baseline: YamlValue = serde_yaml::from_str(source).unwrap();
        assert_eq!(
            baseline["proxy-groups"][0]["default-selected"].as_str(),
            Some("a")
        );
    }

    #[test]
    fn dns_restores_only_selectors_reset_by_the_core() {
        let selections = vec![
            ("manual".to_owned(), "b".to_owned()),
            ("unchanged".to_owned(), "a".to_owned()),
            ("GLOBAL".to_owned(), "manual".to_owned()),
        ];
        let old_core = serde_json::json!({ "proxies": {
            "manual": { "type": "Selector", "now": "a", "all": ["a", "b"] },
            "unchanged": { "type": "Selector", "now": "a", "all": ["a"] },
            "GLOBAL": { "type": "Selector", "now": "DIRECT", "all": ["DIRECT", "manual"] },
        }});
        assert_eq!(
            changed_selector_choices(&selections, &old_core).unwrap(),
            (vec![("manual", "b"), ("GLOBAL", "manual")], true)
        );
        let missing = serde_json::json!({ "proxies": {} });
        assert!(changed_selector_choices(&selections, &missing).is_err());
    }

    #[test]
    fn dns_preserves_explicit_automatic_pins_without_pinning_current_nodes() {
        let mut candidate: YamlValue = serde_yaml::from_str(
            "proxy-groups: [{name: fast, type: url-test}, {name: backup, type: fallback}, {name: auto, type: url-test}]",
        )
        .unwrap();
        let before = serde_json::json!({"proxies": {
            "fast": {"type": "URLTest", "now": "a", "fixed": "b"},
            "backup": {"type": "Fallback", "now": "a", "fixed": "b"},
            "auto": {"type": "URLTest", "now": "a", "fixed": ""},
            "GLOBAL": {"type": "Selector", "now": "fast"}
        }});
        let selections = preserve_selector_choices(&mut candidate, &before).unwrap();
        assert_eq!(selections.len(), 3);
        assert!(!selections.iter().any(|(name, _)| name == "auto"));
        assert!(candidate["proxy-groups"][0]
            .get("default-selected")
            .is_none());
        let after = serde_json::json!({"proxies": {
            "fast": {"type": "URLTest", "now": "b", "fixed": "", "all": ["a", "b"]},
            "backup": {"type": "Fallback", "now": "a", "fixed": "b", "all": ["a", "b"]},
            "GLOBAL": {"type": "Selector", "now": "fast", "all": ["fast"]}
        }});
        assert_eq!(
            changed_selector_choices(&selections, &after).unwrap(),
            (vec![("fast", "b")], true)
        );
    }

    #[test]
    fn dns_skips_removed_provider_members_without_claiming_preservation() {
        let selections = vec![
            ("provider".to_owned(), "removed".to_owned()),
            ("GLOBAL".to_owned(), "provider".to_owned()),
        ];
        let live = serde_json::json!({"proxies": {
            "provider": {"type": "Selector", "now": "replacement", "all": ["replacement"]},
            "GLOBAL": {"type": "Selector", "now": "DIRECT", "all": ["DIRECT", "provider"]}
        }});
        let (changes, preserved) = changed_selector_choices(&selections, &live).unwrap();
        assert_eq!(changes, vec![("GLOBAL", "provider")]);
        assert!(!preserved);
    }

    #[test]
    fn controller_body_retries_transport_failures_only() {
        for kind in [
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::UnexpectedEof,
        ] {
            assert!(retryable_controller_body_error(&std::io::Error::from(kind)));
        }
        assert!(!retryable_controller_body_error(&std::io::Error::from(
            std::io::ErrorKind::InvalidData
        )));
    }

    #[test]
    fn background_dns_retries_only_failures_before_any_write() {
        assert!(retryable_dns_contention(
            "Subscription mode restoration is pending; retry the runtime update"
        ));
        assert!(retryable_dns_contention(
            "Subscription fallback is active; retry the runtime update"
        ));
        assert!(retryable_dns_contention(
            crate::config_manager::RUN_CONFIG_BUSY
        ));
        assert!(!retryable_dns_contention(
            "DNS update outcome is unconfirmed; reload or restart the core, then retry"
        ));
        assert!(!retryable_dns_contention(
            "Core rejected DNS update with HTTP 400"
        ));
    }

    #[test]
    fn dns_selection_snapshot_requires_the_live_groups() {
        let mut candidate: YamlValue =
            serde_yaml::from_str("proxy-groups: [{name: manual, type: select, proxies: [DIRECT]}]")
                .unwrap();
        for proxies in [
            serde_json::json!({}),
            serde_json::json!({ "proxies": {} }),
            serde_json::json!({ "proxies": {
                "manual": { "type": "Selector", "now": "" },
                "GLOBAL": { "type": "Selector", "now": "DIRECT" },
            }}),
        ] {
            assert!(preserve_selector_choices(&mut candidate, &proxies).is_err());
        }
    }

    #[test]
    fn proxy_selection_url_keeps_the_group_in_one_path_segment() {
        let target = proxy_group_url(9090, "group/with ?#雪").unwrap();
        assert_eq!(
            target.as_str(),
            "http://127.0.0.1:9090/proxies/group%2Fwith%20%3F%23%E9%9B%AA"
        );
        assert!(target.query().is_none());
        assert!(target.fragment().is_none());
        for name in [".", "..", "%2E", "%2E%2E", "%41"] {
            assert!(proxy_group_url(9090, name).is_err());
        }
        assert!(proxy_group_url(9090, "50% capacity").is_ok());
    }

    #[test]
    fn proxy_rejections_retain_status_and_bounded_controller_detail() {
        let status = reqwest::StatusCode::BAD_REQUEST;
        assert_eq!(
            proxy_rejection_message(status, br#"{"message":"proxy not exist"}"#),
            "Core rejected proxy switch with HTTP 400 Bad Request: proxy not exist"
        );
        assert_eq!(
            proxy_rejection_message(status, b""),
            "Core rejected proxy switch with HTTP 400 Bad Request"
        );
        let body = "x".repeat(500);
        let error = proxy_rejection_message(status, body.as_bytes());
        assert!(error.ends_with(&"x".repeat(300)));
        assert!(!error.ends_with(&"x".repeat(301)));
    }

    #[test]
    fn saved_dns_defaults_match_the_frontend_payload_source() {
        fn quoted_list(source: &str, marker: &str) -> Vec<String> {
            source
                .split_once(marker)
                .unwrap()
                .1
                .split_once('[')
                .unwrap()
                .1
                .split_once(']')
                .unwrap()
                .0
                .lines()
                .filter_map(|line| line.trim().strip_prefix('\''))
                .map(|line| line.split_once('\'').unwrap().0.to_owned())
                .collect()
        }
        let frontend = include_str!("../../src/ui/dns-shared.js");
        let defaults = frontend
            .split_once("export const DEFAULT_DNS_CONFIG")
            .unwrap()
            .1;
        let payload = saved_dns_payload(None, None);
        for (field, source, marker) in [
            ("nameserver", defaults, "nameserver:"),
            ("fallback", defaults, "fallback:"),
            (
                "default-nameserver",
                frontend,
                "const BOOTSTRAP_DNS_SERVERS",
            ),
            ("fake-ip-filter", frontend, "'fake-ip-filter':"),
        ] {
            assert_eq!(
                payload[field],
                serde_json::json!(quoted_list(source, marker))
            );
        }
        assert!(frontend.contains("listen: '127.0.0.1:1053'"));
        assert!(frontend.contains("'enhanced-mode': 'fake-ip'"));
        assert!(frontend.contains("const FAKE_IP_RANGE = '198.18.0.0/16'"));
        assert_eq!(payload["listen"], "127.0.0.1:1053");
        assert_eq!(payload["enhanced-mode"], "fake-ip");
        assert_eq!(payload["fake-ip-range"], "198.18.0.0/16");
        let custom = vec!["https://resolver.example/dns-query".to_owned()];
        let custom_payload = saved_dns_payload(Some(&custom), Some(&[]));
        assert_eq!(custom_payload["nameserver"], serde_json::json!(custom));
        assert_eq!(custom_payload["fallback"], serde_json::json!([]));
    }

    #[test]
    fn dns_uses_confirmed_config_after_an_unapplied_disk_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run_config.yaml");
        let confirmed = "rules: ['MATCH,DIRECT']\ndns: {enable: true}\n";
        let mut core = crate::core_manager::core::CoreData::new();
        core.set_last_port(Some(9090));
        core.set_confirmed_runtime_config(Some(confirmed.to_owned()));
        std::fs::write(&path, "rules: ['MATCH,RejectedCandidate']\n").unwrap();
        let dns = serde_json::json!({ "enable": true, "nameserver": ["192.0.2.1"] });
        let candidate = dns_candidate(
            core.confirmed_runtime_config().unwrap(),
            &serde_json::json!({ "mode": "rule" }),
            true,
            Some(&dns),
        )
        .unwrap();
        assert_eq!(candidate["rules"][0].as_str(), Some("MATCH,DIRECT"));
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("RejectedCandidate"));
        core.set_last_port(None);
        assert!(core.confirmed_runtime_config().is_none());
    }

    #[test]
    fn dns_overlay_tracking_does_not_survive_a_replacement_or_unknown_base() {
        let mut core = crate::core_manager::core::CoreData::new();
        core.set_last_port(Some(9090));
        let overlay = |core: &mut crate::core_manager::core::CoreData| {
            let mut route = crate::speed_test::route_from_config("dns: {enable: true}");
            route.dns.overlay = true;
            core.record_applied(route.confirmed_config, None, route.report, route.dns);
        };
        overlay(&mut core);
        assert!(core.dns_overlay_applied());
        core.set_confirmed_runtime_config(Some("dns: {enable: false}".to_owned()));
        assert!(!core.dns_overlay_applied());
        overlay(&mut core);
        core.set_confirmed_runtime_config(None);
        assert!(!core.dns_overlay_applied());
        assert!(core.confirmed_runtime_config().is_none());
        overlay(&mut core);
        core.set_last_port(None);
        assert!(!core.dns_overlay_applied());
    }

    #[test]
    fn dns_overlay_keeps_configured_tuic_when_the_live_listener_is_absent() {
        let source = "tuic-server: {enable: true, listen: ':8443', certificate: cert.pem, private-key: key.pem}\n";
        let inactive = serde_json::json!({"tuic-server": {
            "enable": false, "listen": "", "certificate": "", "private-key": ""
        }});
        let candidate = dns_candidate(source, &inactive, false, None).unwrap();
        assert_eq!(candidate["tuic-server"]["enable"], false);
        assert_eq!(candidate["tuic-server"]["listen"], ":8443");
        assert_eq!(candidate["tuic-server"]["certificate"], "cert.pem");
        assert_eq!(candidate["tuic-server"]["private-key"], "key.pem");
        let active = serde_json::json!({"tuic-server": {"enable": true, "listen": ":9443"}});
        let updated = dns_candidate(source, &active, false, None).unwrap();
        assert_eq!(updated["tuic-server"]["listen"], ":9443");
    }

    #[test]
    fn dns_overlay_keeps_live_general_fields_and_preserves_the_source() {
        let source =
            "mode: rule\nmixed-port: 7890\nunified-delay: false\ntun: {enable: false, stack: mixed}\nsecret: private\n\
            authentication: ['user:private-password']\n\
            dns: {enable: true, nameserver: [192.0.2.1]}\n\
            sniffer: {enable: false, force-dns-mapping: true}\nrules: [MATCH,DIRECT]\n";
        let live = serde_json::json!({
            "mode": "global", "mixed-port": 7891, "unified-delay": true,
            "tun": { "enable": true, "stack": "system", "dns-hijack": ["any:53"] },
            "secret": "must-not-copy", "rules": [],
            "authentication": ["user"],
        });
        let dns = serde_json::json!({ "enable": true, "nameserver": ["198.51.100.1"] });
        let enabled = dns_candidate(source, &live, true, Some(&dns)).unwrap();
        assert_eq!(enabled["mode"].as_str(), Some("global"));
        assert_eq!(enabled["mixed-port"].as_u64(), Some(7891));
        assert_eq!(enabled["unified-delay"].as_bool(), Some(true));
        assert_eq!(enabled["tun"]["enable"].as_bool(), Some(true));
        assert_eq!(enabled["tun"]["stack"].as_str(), Some("system"));
        assert_eq!(enabled["tun"]["dns-hijack"][0].as_str(), Some("any:53"));
        assert_eq!(enabled["secret"].as_str(), Some("private"));
        assert_eq!(
            enabled["authentication"][0].as_str(),
            Some("user:private-password")
        );
        assert_eq!(
            enabled["dns"]["nameserver"][0].as_str(),
            Some("198.51.100.1")
        );
        assert_eq!(enabled["sniffer"]["enable"].as_bool(), Some(true));
        assert_eq!(
            enabled["sniffer"]["force-dns-mapping"].as_bool(),
            Some(true)
        );
        let disabled = dns_candidate(source, &live, false, None).unwrap();
        assert_eq!(disabled["unified-delay"].as_bool(), Some(true));
        let no_live_value = dns_candidate(source, &serde_json::json!({}), false, None).unwrap();
        assert_eq!(no_live_value["unified-delay"].as_bool(), Some(false));
        assert_eq!(disabled["dns"]["nameserver"][0].as_str(), Some("192.0.2.1"));
        assert_eq!(disabled["sniffer"]["enable"].as_bool(), Some(false));
        assert_eq!(disabled["authentication"], enabled["authentication"]);
        assert_eq!(disabled["rules"], enabled["rules"]);
        let unauthenticated = dns_candidate("rules: []\n", &live, false, None).unwrap();
        assert!(unauthenticated.get("authentication").is_none());
    }

    #[test]
    fn webrtc_rules_prepend_using_match_proxy_target() {
        let mut yaml: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxies:\n",
            "  - {name: JP-01, type: hysteria2, server: 192.0.2.10, port: 443}\n",
            "proxy-groups:\n",
            "  - name: YKKCLOUD\n",
            "    type: select\n",
            "    proxies: [JP-01]\n",
            "rules:\n",
            "  - DOMAIN-SUFFIX,bilibili.com,DIRECT\n",
            "  - GEOIP,CN,DIRECT\n",
            "  - MATCH,YKKCLOUD\n",
        ))
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut yaml);
        let rules: Vec<&str> = yaml["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(
            rules,
            vec![
                "AND,((NETWORK,UDP),(DST-PORT,3478)),YKKCLOUD",
                "AND,((NETWORK,UDP),(DST-PORT,19302)),YKKCLOUD",
                "DOMAIN-SUFFIX,bilibili.com,DIRECT",
                "GEOIP,CN,DIRECT",
                "MATCH,YKKCLOUD",
            ]
        );
    }

    #[test]
    fn webrtc_rules_fall_back_to_primary_proxy_group_when_match_is_direct() {
        let mut yaml: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxies:\n",
            "  - {name: JP-01, type: hysteria2, server: 192.0.2.10, port: 443}\n",
            "proxy-groups:\n",
            "  - name: AdBlock\n",
            "    type: select\n",
            "    proxies: [REJECT, DIRECT]\n",
            "  - name: '🚀 节点选择'\n",
            "    type: select\n",
            "    proxies: [JP-01, DIRECT]\n",
            "rules:\n",
            "  - DOMAIN-SUFFIX,google.com,🚀 节点选择\n",
            "  - MATCH,DIRECT\n",
        ))
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut yaml);
        let rules: Vec<&str> = yaml["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(rules[0], "AND,((NETWORK,UDP),(DST-PORT,3478)),🚀 节点选择");
        assert_eq!(rules[1], "AND,((NETWORK,UDP),(DST-PORT,19302)),🚀 节点选择");
    }

    #[test]
    fn webrtc_rules_are_idempotent_and_respect_existing_port_rules() {
        let mut yaml: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxies:\n",
            "  - {name: JP-01, type: hysteria2, server: 192.0.2.10, port: 443}\n",
            "proxy-groups:\n",
            "  - name: Proxy\n",
            "    type: select\n",
            "    proxies: [JP-01]\n",
            "rules:\n",
            "  - AND,((DST-PORT,3478),(NETWORK,UDP)),REJECT\n",
            "  - MATCH,Proxy\n",
        ))
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut yaml);
        inject_webrtc_leak_protection_rules(&mut yaml);
        let rules: Vec<&str> = yaml["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(
            rules,
            vec![
                "AND,((NETWORK,UDP),(DST-PORT,19302)),Proxy",
                "AND,((DST-PORT,3478),(NETWORK,UDP)),REJECT",
                "MATCH,Proxy",
            ]
        );
    }

    #[test]
    fn webrtc_rules_resolve_merge_keys_and_skip_when_no_proxy_target_exists() {
        let mut merged: YamlValue = serde_yaml::from_str(concat!(
            "base: &base\n",
            "  rules:\n",
            "    - DOMAIN-SUFFIX,miwifi.com,DIRECT\n",
            "    - MATCH,Proxy\n",
            "<<: *base\n",
            "proxies:\n",
            "  - {name: JP-01, type: hysteria2, server: 192.0.2.10, port: 443}\n",
            "proxy-groups:\n",
            "  - name: Proxy\n",
            "    type: select\n",
            "    proxies: [JP-01]\n",
        ))
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut merged);
        let rules: Vec<&str> = merged["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(
            rules,
            vec![
                "AND,((NETWORK,UDP),(DST-PORT,3478)),Proxy",
                "AND,((NETWORK,UDP),(DST-PORT,19302)),Proxy",
                "DOMAIN-SUFFIX,miwifi.com,DIRECT",
                "MATCH,Proxy",
            ]
        );

        let mut direct_only: YamlValue =
            serde_yaml::from_str("mode: rule\nrules:\n  - MATCH,DIRECT\n").unwrap();
        inject_webrtc_leak_protection_rules(&mut direct_only);
        assert_eq!(
            direct_only["rules"].as_sequence().unwrap().len(),
            1,
            "minimal direct-only profile must not receive broken proxy rules"
        );
    }

    #[test]
    fn webrtc_rules_skip_comma_group_names() {
        let mut yaml: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxies:\n",
            "  - {name: JP-01, type: hysteria2, server: 192.0.2.10, port: 443}\n",
            "proxy-groups:\n",
            "  - name: 'Bad,Group'\n",
            "    type: select\n",
            "    proxies: [JP-01]\n",
            "  - name: CleanProxy\n",
            "    type: select\n",
            "    proxies: [JP-01]\n",
            "rules:\n",
            "  - MATCH,DIRECT\n",
        ))
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut yaml);
        let rules: Vec<&str> = yaml["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(rules[0], "AND,((NETWORK,UDP),(DST-PORT,3478)),CleanProxy");
    }

    #[test]
    fn dns_policy_keeps_explicit_entries_first_and_strips_geosite_when_missing() {
        let source = "\
proxies:
  - {name: Proxy, type: hysteria2, server: 192.0.2.10, port: 443}
dns:
  enable: true
  direct-nameserver-follow-policy: false
  nameserver-policy:
    '+.corp.cn': 10.0.0.53
    'geosite:cn': [114.114.114.114]
rules:
  - MATCH,Proxy
";
        let dns = saved_dns_payload(None, None);
        let with_geo =
            dns_candidate_with_geosite(source, &serde_json::json!({}), true, Some(&dns), true)
                .unwrap();
        // Profile explicitly set direct-nameserver-follow-policy: false — must be respected.
        assert_eq!(
            with_geo["dns"]["direct-nameserver-follow-policy"].as_bool(),
            Some(false)
        );
        let keys_with_geo: Vec<&str> = with_geo["dns"]["nameserver-policy"]
            .as_mapping()
            .unwrap()
            .keys()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(keys_with_geo[0], "+.corp.cn");
        assert_eq!(keys_with_geo[1], "geosite:cn");
        assert_eq!(keys_with_geo[2], "geosite:private");

        let without_geo =
            dns_candidate_with_geosite(source, &serde_json::json!({}), true, Some(&dns), false)
                .unwrap();
        let keys_without_geo: Vec<&str> = without_geo["dns"]["nameserver-policy"]
            .as_mapping()
            .unwrap()
            .keys()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(keys_without_geo[0], "+.corp.cn");
        assert!(
            keys_without_geo.iter().all(|k| !k.contains("geosite:")),
            "profile geosite: entries must be filtered when geosite.dat is absent"
        );
    }

    #[test]
    fn dns_and_webrtc_skip_direct_first_utility_groups_and_live_direct_selectors() {
        let source = "\
proxy-groups:
  - {name: AdBlock, type: select, proxies: [REJECT, DIRECT, MainProxy]}
  - {name: LocalOnly, type: select, proxies: [DIRECT]}
  - {name: MainProxy, type: select, proxies: [JP-01, DIRECT]}
  - {name: AutoProxy, type: url-test, proxies: [JP-01]}
proxies:
  - {name: JP-01, type: socks5, server: 192.0.2.10, port: 1080, udp: true}
rules:
  - MATCH,LocalOnly
";
        let mut yaml: YamlValue = serde_yaml::from_str(source).unwrap();
        inject_webrtc_leak_protection_rules(&mut yaml);
        let rules: Vec<&str> = yaml["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(rules[0], "AND,((NETWORK,UDP),(DST-PORT,3478)),MainProxy");
        assert_eq!(rules[1], "AND,((NETWORK,UDP),(DST-PORT,19302)),MainProxy");

        // When live /proxies reports MainProxy currently selected to DIRECT,
        // DNS fallback must skip MainProxy and select AutoProxy instead.
        let live_proxies = serde_json::json!({
            "proxies": {
                "LocalOnly": { "now": "DIRECT" },
                "MainProxy": { "now": "DIRECT" },
                "AutoProxy": { "now": "JP-01" },
            }
        });
        let dns = saved_dns_payload(None, None);
        let candidate = dns_candidate_with_context(
            source,
            &serde_json::json!({}),
            true,
            Some(&dns),
            true,
            Some(&live_proxies),
        )
        .unwrap();
        assert_eq!(
            candidate["dns"]["nameserver"][0].as_str(),
            Some("https://dns.cloudflare.com/dns-query#AutoProxy")
        );
    }

    #[test]
    fn webrtc_rules_override_direct_and_shadowed_stun_rules() {
        let mut with_direct: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxies:\n",
            "  - {name: JP-01, type: hysteria2, server: 192.0.2.10, port: 443}\n",
            "proxy-groups:\n",
            "  - {name: Proxy, type: select, proxies: [JP-01]}\n",
            "rules:\n",
            "  - AND,((NETWORK,UDP),(DST-PORT,3478)),DIRECT\n",
            "  - GEOIP,CN,DIRECT\n",
            "  - AND,((NETWORK,UDP),(DST-PORT,19302)),Proxy\n",
            "  - MATCH,Proxy\n",
        ))
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut with_direct);
        let rules: Vec<&str> = with_direct["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(rules[0], "AND,((NETWORK,UDP),(DST-PORT,3478)),Proxy");
        assert_eq!(rules[1], "AND,((NETWORK,UDP),(DST-PORT,19302)),Proxy");
        assert_eq!(rules[2], "AND,((NETWORK,UDP),(DST-PORT,3478)),DIRECT");

        // Second call must be idempotent now that protective rules sit at the top.
        inject_webrtc_leak_protection_rules(&mut with_direct);
        assert_eq!(with_direct["rules"].as_sequence().unwrap().len(), 6);
        assert!(rules_protect_webrtc(&with_direct));
    }

    #[test]
    fn profile_nameserver_policy_preserves_direct_only_when_respect_rules_was_off() {
        let with_respect_rules = "\
proxies:
  - {name: Proxy, type: hysteria2, server: 192.0.2.10, port: 443}
dns:
  enable: true
  respect-rules: true
  nameserver-policy:
    '+.corp.lan': 10.0.0.53
    '+.proxy.example': 'https://dns.example/dns-query#CustomProxy'
rules:
  - MATCH,Proxy
";
        let dns = saved_dns_payload(None, None);
        let preserved = dns_candidate_with_geosite(
            with_respect_rules,
            &serde_json::json!({}),
            true,
            Some(&dns),
            true,
        )
        .unwrap();
        let preserved_policy = preserved["dns"]["nameserver-policy"].as_mapping().unwrap();
        assert_eq!(
            preserved_policy[YamlValue::String("+.corp.lan".to_owned())].as_str(),
            Some("10.0.0.53"),
            "profile already using respect-rules: true must keep policy servers untagged"
        );
        assert_eq!(
            preserved_policy[YamlValue::String("+.proxy.example".to_owned())].as_str(),
            Some("https://dns.example/dns-query#CustomProxy")
        );

        let without_respect_rules = "\
proxies:
  - {name: Proxy, type: hysteria2, server: 192.0.2.10, port: 443}
dns:
  enable: true
  nameserver-policy:
    '+.corp.lan': 10.0.0.53
    '+.opt.lan': 'https://corp.dns/dns-query#h3=false'
    '+.proxy.example': 'https://dns.example/dns-query#CustomProxy'
rules:
  - MATCH,Proxy
";
        let tagged = dns_candidate_with_geosite(
            without_respect_rules,
            &serde_json::json!({}),
            true,
            Some(&dns),
            true,
        )
        .unwrap();
        let tagged_policy = tagged["dns"]["nameserver-policy"].as_mapping().unwrap();
        assert_eq!(
            tagged_policy[YamlValue::String("+.corp.lan".to_owned())].as_str(),
            Some("10.0.0.53#DIRECT")
        );
        assert_eq!(
            tagged_policy[YamlValue::String("+.opt.lan".to_owned())].as_str(),
            Some("https://corp.dns/dns-query#DIRECT&h3=false")
        );
        assert_eq!(
            tagged_policy[YamlValue::String("+.proxy.example".to_owned())].as_str(),
            Some("https://dns.example/dns-query#CustomProxy")
        );
    }

    #[test]
    fn webrtc_rules_skip_udp_disabled_groups_and_nodes_and_report_active_status() {
        let mut yaml: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxy-groups:\n",
            "  - {name: NoUdpGroup, type: select, disable-udp: true, proxies: [UdpNode]}\n",
            "  - {name: TcpOnlyGroup, type: select, proxies: [TcpOnlyNode]}\n",
            "  - {name: GoodUdpGroup, type: select, proxies: [UdpNode]}\n",
            "proxies:\n",
            "  - {name: TcpOnlyNode, type: ss, server: 192.0.2.10, port: 443, udp: false}\n",
            "  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}\n",
            "rules:\n",
            "  - MATCH,NoUdpGroup\n",
        ))
        .unwrap();
        assert!(!rules_protect_webrtc(&yaml));
        inject_webrtc_leak_protection_rules(&mut yaml);
        let rules: Vec<&str> = yaml["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(rules[0], "AND,((NETWORK,UDP),(DST-PORT,3478)),GoodUdpGroup");
        assert_eq!(
            rules[1],
            "AND,((NETWORK,UDP),(DST-PORT,19302)),GoodUdpGroup"
        );
        assert!(rules_protect_webrtc(&yaml));

        let mut no_udp_anywhere: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxy-groups:\n",
            "  - {name: TcpOnlyGroup, type: select, disable-udp: true, proxies: [TcpOnlyNode]}\n",
            "  - {name: HttpGroup, type: select, proxies: [HttpNode]}\n",
            "  - {name: TrojanNoUdp, type: select, proxies: [TrojanNode]}\n",
            "proxies:\n",
            "  - {name: TcpOnlyNode, type: ss, server: 192.0.2.10, port: 443, udp: false}\n",
            "  - {name: HttpNode, type: http, server: 192.0.2.12, port: 8080}\n",
            "  - {name: TrojanNode, type: trojan, server: 192.0.2.13, port: 443}\n",
            "rules:\n",
            "  - MATCH,TcpOnlyGroup\n",
        ))
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut no_udp_anywhere);
        assert_eq!(no_udp_anywhere["rules"].as_sequence().unwrap().len(), 1);
        assert!(!rules_protect_webrtc(&no_udp_anywhere));
    }

    #[test]
    fn webrtc_rules_respect_default_selected_direct_on_selectors() {
        let mut yaml: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxy-groups:\n",
            "  - {name: Proxy, type: select, default-selected: DIRECT, proxies: [UdpNode, DIRECT]}\n",
            "proxies:\n",
            "  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}\n",
            "rules:\n",
            "  - AND,((NETWORK,UDP),(DST-PORT,3478)),Proxy\n",
            "  - AND,((NETWORK,UDP),(DST-PORT,19302)),Proxy\n",
            "  - MATCH,Proxy\n",
        ))
        .unwrap();
        // `Proxy` has `default-selected: DIRECT`, so rules targeting it must not
        // be reported as active WebRTC protection.
        assert!(!rules_protect_webrtc(&yaml));

        // Switching `default-selected` back to a UDP-capable node makes it active.
        yaml["proxy-groups"][0]["default-selected"] = YamlValue::String("UdpNode".to_owned());
        assert!(rules_protect_webrtc(&yaml));
    }

    #[test]
    fn split_dns_skips_promotion_without_proxy_and_strips_proxy_policy_geosite() {
        let reject_only = "\
dns:
  enable: true
  nameserver: [223.5.5.5]
rules:
  - MATCH,REJECT
";
        let dns = saved_dns_payload(None, None);
        let unchanged =
            dns_candidate_with_geosite(reject_only, &serde_json::json!({}), true, Some(&dns), true)
                .unwrap();
        assert_eq!(
            unchanged["dns"]["nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query"),
            "without any proxy target, domestic nameserver must remain intact"
        );
        assert!(
            unchanged["dns"].get("fallback").is_some(),
            "without any proxy target, fallback list must remain intact"
        );
        assert!(unchanged["dns"].get("respect-rules").is_none());

        let with_proxy_policy = "\
proxies:
  - {name: Proxy, type: hysteria2, server: 192.0.2.10, port: 443}
dns:
  enable: true
  proxy-server-nameserver-policy:
    'geosite:cn': [223.5.5.5]
    '+.example.org': [119.29.29.29]
rules:
  - MATCH,Proxy
";
        let stripped = dns_candidate_with_geosite(
            with_proxy_policy,
            &serde_json::json!({}),
            true,
            Some(&dns),
            false,
        )
        .unwrap();
        let proxy_policy = stripped["dns"]["proxy-server-nameserver-policy"]
            .as_mapping()
            .unwrap();
        assert!(proxy_policy
            .get(YamlValue::String("geosite:cn".to_owned()))
            .is_none());
        assert!(proxy_policy
            .get(YamlValue::String("+.example.org".to_owned()))
            .is_some());
    }

    #[test]
    fn split_dns_requires_udp_for_plain_ip_remote_and_handles_live_global_match() {
        let http_only = "\
proxy-groups:
  - {name: HttpGroup, type: select, proxies: [HttpNode]}
proxies:
  - {name: HttpNode, type: http, server: 192.0.2.20, port: 8080}
rules:
  - MATCH,DIRECT
";
        // Plain-IP remote resolver needs UDP; HTTP-only proxy cannot carry it,
        // so split promotion must stay on the compatibility path.
        let plain_ip_dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["1.1.1.1"],
        });
        let plain_out = dns_candidate_with_geosite(
            http_only,
            &serde_json::json!({}),
            true,
            Some(&plain_ip_dns),
            true,
        )
        .unwrap();
        assert_eq!(
            plain_out["dns"]["nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
        assert!(plain_out["dns"].get("fallback").is_some());

        // TCP-based DoH remote resolver works cleanly over HTTP proxies.
        let doh_dns = saved_dns_payload(None, None);
        let doh_out = dns_candidate_with_geosite(
            http_only,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            true,
        )
        .unwrap();
        assert_eq!(
            doh_out["dns"]["nameserver"][0].as_str(),
            Some("https://dns.cloudflare.com/dns-query#HttpGroup")
        );

        // `MATCH,GLOBAL` with live `GLOBAL` pointing to a proxy must be treated
        // as proxy-routed rather than tagging an unrelated fallback group.
        let global_match = "\
proxy-groups:
  - {name: FirstGroup, type: select, proxies: [UdpNode]}
  - {name: GlobalTarget, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.21, port: 443}
rules:
  - MATCH,GLOBAL
";
        let live_proxies = serde_json::json!({
            "proxies": {
                "GLOBAL": { "now": "GlobalTarget" },
                "GlobalTarget": { "now": "UdpNode" },
                "FirstGroup": { "now": "UdpNode" },
            }
        });
        let global_out = dns_candidate_with_context(
            global_match,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            true,
            Some(&live_proxies),
        )
        .unwrap();
        assert_eq!(
            global_out["dns"]["nameserver"][0].as_str(),
            Some("https://dns.cloudflare.com/dns-query"),
            "MATCH,GLOBAL routing to a live proxy must stay untagged to follow GLOBAL"
        );
    }

    #[test]
    fn webrtc_rules_reject_automatic_groups_containing_direct_member() {
        let mut yaml: YamlValue = serde_yaml::from_str(concat!(
            "mode: rule\n",
            "proxy-groups:\n",
            "  - {name: Local, type: select, proxies: [DIRECT]}\n",
            "  - {name: MixedAuto, type: fallback, proxies: [DIRECT, UdpNode]}\n",
            "  - {name: NestedAuto, type: load-balance, proxies: [Local, UdpNode]}\n",
            "  - {name: PureAuto, type: fallback, proxies: [UdpNode]}\n",
            "proxies:\n",
            "  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}\n",
            "rules:\n",
            "  - MATCH,NestedAuto\n",
        ))
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut yaml);
        let rules: Vec<&str> = yaml["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(YamlValue::as_str)
            .collect();
        assert_eq!(rules[0], "AND,((NETWORK,UDP),(DST-PORT,3478)),PureAuto");
        assert_eq!(rules[1], "AND,((NETWORK,UDP),(DST-PORT,19302)),PureAuto");
    }

    #[test]
    fn live_provider_http_node_rejected_for_udp_and_merged_policy_geosite_preserved() {
        let provider_profile = "\
proxy-groups:
  - {name: ProviderGroup, type: select, use: [sub]}
rules:
  - MATCH,ProviderGroup
";
        let live_http_provider = serde_json::json!({
            "proxies": {
                "ProviderGroup": { "now": "SubHttpNode" },
                "SubHttpNode": { "type": "Http", "udp": false },
            }
        });
        let plain_ip_dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["1.1.1.1"],
        });
        let compat = dns_candidate_with_context(
            provider_profile,
            &serde_json::json!({}),
            true,
            Some(&plain_ip_dns),
            true,
            Some(&live_http_provider),
        )
        .unwrap();
        assert_eq!(
            compat["dns"]["nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query"),
            "live provider HTTP/udp:false node must not promote plain-IP UDP DNS"
        );
        assert!(compat["dns"].get("fallback").is_some());

        let merged_policy_profile = "\
proxies:
  - {name: Proxy, type: hysteria2, server: 192.0.2.10, port: 443}
base_policy: &base_policy
  'geosite:cn': [114.114.114.114]
dns:
  enable: true
  nameserver-policy:
    <<: *base_policy
    '+.corp.lan': 10.0.0.53
rules:
  - MATCH,Proxy
";
        let doh_dns = saved_dns_payload(None, None);
        let with_geo = dns_candidate_with_geosite(
            merged_policy_profile,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            true,
        )
        .unwrap();
        let policy_map = with_geo["dns"]["nameserver-policy"].as_mapping().unwrap();
        assert_eq!(
            policy_map[YamlValue::String("geosite:cn".to_owned())][0].as_str(),
            Some("114.114.114.114#DIRECT"),
            "inherited geosite:cn via YAML merge key must not be overwritten by default"
        );

        let without_geo = dns_candidate_with_geosite(
            merged_policy_profile,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            false,
        )
        .unwrap();
        let policy_no_geo = without_geo["dns"]["nameserver-policy"]
            .as_mapping()
            .unwrap();
        assert!(policy_no_geo
            .keys()
            .all(|k| !k.as_str().unwrap_or("").contains("geosite:")));
        assert!(policy_no_geo
            .get(YamlValue::String("+.corp.lan".to_owned()))
            .is_some());
    }

    #[test]
    fn automatic_group_checks_all_members_and_live_fixed_pin_for_split_dns() {
        let source = "\
proxy-groups:
  - {name: FailoverWithDirect, type: fallback, proxies: [UdpNode, DIRECT]}
  - {name: PureFallback, type: fallback, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,DIRECT
";
        let live_now_proxy = serde_json::json!({
            "proxies": {
                "FailoverWithDirect": { "type": "Fallback", "now": "UdpNode" },
                "PureFallback": { "type": "Fallback", "now": "UdpNode" },
            }
        });
        let plain_ip_dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["1.1.1.1"],
        });
        // Even though `FailoverWithDirect.now == UdpNode`, it has a `DIRECT`
        // failover member, so split DNS must skip it and pick `PureFallback`.
        let out = dns_candidate_with_context(
            source,
            &serde_json::json!({}),
            true,
            Some(&plain_ip_dns),
            true,
            Some(&live_now_proxy),
        )
        .unwrap();
        assert_eq!(
            out["dns"]["nameserver"][0].as_str(),
            Some("1.1.1.1#PureFallback")
        );

        // When a `MATCH` automatic group is pinned via `fixed: DIRECT` (even if
        // `now` still reports a proxy), it must not be treated as proxy-routed.
        let fixed_direct_source = "\
proxy-groups:
  - {name: PinnedAuto, type: fallback, proxies: [UdpNode, DIRECT]}
  - {name: BackupProxy, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,PinnedAuto
";
        let live_fixed_direct = serde_json::json!({
            "proxies": {
                "PinnedAuto": { "type": "Fallback", "now": "UdpNode", "fixed": "DIRECT" },
                "BackupProxy": { "type": "Selector", "now": "UdpNode" },
            }
        });
        let doh_dns = saved_dns_payload(None, None);
        let pinned_out = dns_candidate_with_context(
            fixed_direct_source,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            true,
            Some(&live_fixed_direct),
        )
        .unwrap();
        assert_eq!(
            pinned_out["dns"]["nameserver"][0].as_str(),
            Some("https://dns.cloudflare.com/dns-query#BackupProxy")
        );
    }

    #[test]
    fn split_dns_edge_cases_non_proxyable_rules_sentinel_tagged_merge_and_comma_policies() {
        // 1. Non-proxyable fallback entries (`dhcp://`, `system`, `rcode:`) stay in compatibility mode.
        let source = "\
proxy-groups:
  - {name: Proxy, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,Proxy
";
        let dhcp_fallback = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["dhcp://en0"],
        });
        let compat_out = dns_candidate_with_geosite(
            source,
            &serde_json::json!({}),
            true,
            Some(&dhcp_fallback),
            true,
        )
        .unwrap();
        assert_eq!(
            compat_out["dns"]["nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
        assert_eq!(
            compat_out["dns"]["fallback"][0].as_str(),
            Some("dhcp://en0")
        );

        // 2. Group named `RULES` is excluded from DNS fallback dialers (reserved sentinel),
        //    but still eligible as a WebRTC rule target.
        let rules_named_source = "\
proxy-groups:
  - {name: RULES, type: select, proxies: [UdpNode]}
  - {name: SafeProxy, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,DIRECT
";
        let doh_dns = saved_dns_payload(None, None);
        let rules_out = dns_candidate_with_geosite(
            rules_named_source,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            true,
        )
        .unwrap();
        assert_eq!(
            rules_out["dns"]["nameserver"][0].as_str(),
            Some("https://dns.cloudflare.com/dns-query#SafeProxy")
        );

        // 3. Tagged `<<` merge source and comma-separated `nameserver-policy` key are preserved
        //    without overwriting `+.cn` when geosite is absent.
        let merged_policy_source = "\
dns:
  enable: true
  respect-rules: false
  nameserver-policy:
    <<: !custom
      '+.corp.lan': 10.0.0.53
    '+.cn,+.example.internal': 10.0.0.54
proxy-groups:
  - {name: Proxy, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,Proxy
";
        let merged_out = dns_candidate_with_geosite(
            merged_policy_source,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            false,
        )
        .unwrap();
        let policy = merged_out["dns"]["nameserver-policy"]
            .as_mapping()
            .expect("policy map");
        assert_eq!(
            policy
                .get(YamlValue::String("+.corp.lan".to_owned()))
                .and_then(YamlValue::as_str),
            Some("10.0.0.53#DIRECT")
        );
        assert!(
            !policy.contains_key(YamlValue::String("+.cn".to_owned())),
            "comma-separated '+.cn,+.example.internal' must prevent duplicate '+.cn' entry"
        );
        assert!(
            policy.contains_key(YamlValue::String("*.local".to_owned())),
            "other missing fallback patterns should still be inserted"
        );
    }

    #[test]
    fn webrtc_live_selection_fallback_and_space_in_selector_name() {
        // Live selection of `Main` is DIRECT -> WebRTC injection picks `Backup`
        // while keeping `Main` untouched, and does not override REJECT when no backup exists.
        let mut yaml: YamlValue = serde_yaml::from_str(
            "\
proxy-groups:
  - {name: Main, type: select, proxies: [UdpNode, DIRECT]}
  - {name: Backup, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,Main
",
        )
        .unwrap();
        let live_main_direct = serde_json::json!({
            "proxies": {
                "Main": { "type": "Selector", "now": "DIRECT" },
                "Backup": { "type": "Selector", "now": "UdpNode" },
            }
        });
        inject_webrtc_leak_protection_rules_with_live(&mut yaml, Some(&live_main_direct));
        let rules = yaml["rules"].as_sequence().unwrap();
        assert_eq!(
            rules[0].as_str(),
            Some("AND,((NETWORK,UDP),(DST-PORT,3478)),Backup")
        );
        assert_eq!(
            rules[1].as_str(),
            Some("AND,((NETWORK,UDP),(DST-PORT,19302)),Backup")
        );
        assert!(rules_protect_webrtc_with_live(
            &yaml,
            Some(&live_main_direct)
        ));

        // Selector named `"RE JECT"` routing to DIRECT must NOT be mistaken for built-in REJECT.
        let space_selector: YamlValue = serde_yaml::from_str(
            "\
proxy-groups:
  - {name: 'RE JECT', type: select, proxies: [DIRECT]}
rules:
  - AND,((NETWORK,UDP),(DST-PORT,3478)),RE JECT
  - AND,((NETWORK,UDP),(DST-PORT,19302)),RE JECT
  - MATCH,DIRECT
",
        )
        .unwrap();
        assert!(!rules_protect_webrtc(&space_selector));

        // MATCH,GLOBAL is eligible for WebRTC STUN when GLOBAL's live selection is a UDP proxy.
        let mut global_match: YamlValue = serde_yaml::from_str(
            "\
proxy-groups:
  - {name: Backup, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,GLOBAL
",
        )
        .unwrap();
        let live_global_udp = serde_json::json!({
            "proxies": {
                "GLOBAL": { "type": "Selector", "now": "UdpNode" },
                "UdpNode": { "type": "Hysteria2", "udp": true },
            }
        });
        inject_webrtc_leak_protection_rules_with_live(&mut global_match, Some(&live_global_udp));
        let global_rules = global_match["rules"].as_sequence().unwrap();
        assert_eq!(
            global_rules[0].as_str(),
            Some("AND,((NETWORK,UDP),(DST-PORT,3478)),GLOBAL")
        );

        // Stale captured live selection (`now: UdpNode`) must be ignored when an override
        // replaced a static selector's members with `[DIRECT]`.
        let overridden_direct: YamlValue = serde_yaml::from_str(
            "\
proxy-groups:
  - {name: Main, type: select, default-selected: UdpNode, proxies: [DIRECT]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - AND,((NETWORK,UDP),(DST-PORT,3478)),Main
  - AND,((NETWORK,UDP),(DST-PORT,19302)),Main
  - MATCH,Main
",
        )
        .unwrap();
        let stale_live = serde_json::json!({
            "proxies": {
                "Main": { "type": "Selector", "now": "UdpNode" },
                "UdpNode": { "type": "Hysteria2", "udp": true },
            }
        });
        assert!(!rules_protect_webrtc_with_live(
            &overridden_direct,
            Some(&stale_live)
        ));
    }

    #[test]
    fn split_dns_rejects_loopback_direct_dialer_pinned_direct_failover_and_preserves_mixed_geosite_and_tags(
    ) {
        // 1. Loopback fallback (`127.0.0.1:5353`) and explicit `#DIRECT` fallback
        //    stay on the compatibility path instead of being promoted.
        let source = "\
proxy-groups:
  - {name: Proxy, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,DIRECT
";
        let loopback_dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["127.0.0.1:5353"],
        });
        let loopback_out = dns_candidate_with_geosite(
            source,
            &serde_json::json!({}),
            true,
            Some(&loopback_dns),
            true,
        )
        .unwrap();
        assert_eq!(
            loopback_out["dns"]["nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
        assert_eq!(
            loopback_out["dns"]["fallback"][0].as_str(),
            Some("127.0.0.1:5353")
        );

        let direct_dialer_dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["https://dns.google/dns-query#DIRECT"],
        });
        let direct_dialer_out = dns_candidate_with_geosite(
            source,
            &serde_json::json!({}),
            true,
            Some(&direct_dialer_dns),
            true,
        )
        .unwrap();
        assert_eq!(
            direct_dialer_out["dns"]["fallback"][0].as_str(),
            Some("https://dns.google/dns-query#DIRECT")
        );

        // 2. Automatic group `[UdpNode, DIRECT]` pinned via `fixed: UdpNode`
        //    is still rejected because Mihomo clears `fixed` on health failure.
        let pinned_failover_source = "\
proxy-groups:
  - {name: FailoverWithDirect, type: fallback, proxies: [UdpNode, DIRECT]}
  - {name: PureBackup, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,DIRECT
";
        let live_pinned_proxy = serde_json::json!({
            "proxies": {
                "FailoverWithDirect": { "type": "Fallback", "now": "UdpNode", "fixed": "UdpNode" },
                "PureBackup": { "type": "Selector", "now": "UdpNode" },
            }
        });
        let doh_dns = saved_dns_payload(None, None);
        let pinned_failover_out = dns_candidate_with_context(
            pinned_failover_source,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            true,
            Some(&live_pinned_proxy),
        )
        .unwrap();
        assert_eq!(
            pinned_failover_out["dns"]["nameserver"][0].as_str(),
            Some("https://dns.cloudflare.com/dns-query#PureBackup")
        );

        // 3. Compound `geosite:cn,+.corp.example` keeps `+.corp.example` when
        //    geosite is absent, and YAML-tagged keys/values still get `#DIRECT`
        //    and geosite filtering.
        let tagged_source = "\
dns:
  enable: true
  respect-rules: false
  nameserver-policy:
    'geosite:cn,+.corp.example': 10.0.0.53
    !custom 'geosite:private': 10.0.0.54
    '+.tagged.lan': !custom '10.0.0.55'
proxy-groups:
  - {name: Proxy, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,Proxy
";
        let tagged_out = dns_candidate_with_geosite(
            tagged_source,
            &serde_json::json!({}),
            true,
            Some(&doh_dns),
            false,
        )
        .unwrap();
        let policy = tagged_out["dns"]["nameserver-policy"]
            .as_mapping()
            .expect("policy map");
        assert_eq!(
            policy
                .get(YamlValue::String("+.corp.example".to_owned()))
                .and_then(YamlValue::as_str),
            Some("10.0.0.53#DIRECT")
        );
        assert_eq!(
            policy
                .get(YamlValue::String("+.tagged.lan".to_owned()))
                .and_then(YamlValue::as_str),
            Some("10.0.0.55#DIRECT")
        );
        assert!(
            !policy
                .keys()
                .any(|k| untagged_yaml(k).as_str() == Some("geosite:private")),
            "tagged geosite key must be stripped when geosite.dat is absent"
        );

        // 4. Interface-name fragment (`#eth0`) and multi-dialer `#Proxy&DIRECT`
        //    stay on the compatibility path; grouped `geosite:cn,private` drops
        //    both categories without leaving literal `private`; automatic group
        //    divergent `now: DIRECT` with `fixed: UdpNode` is rejected; explicit
        //    `GLOBAL` whose members became `[DIRECT]` is rejected despite stale `now`.
        for bad_fallback in [
            "https://dns.google/dns-query#eth0",
            "https://dns.google/dns-query#Proxy&DIRECT",
        ] {
            let bad_dns = serde_json::json!({
                "enable": true,
                "nameserver": ["https://doh.pub/dns-query"],
                "fallback": [bad_fallback],
            });
            let bad_out = dns_candidate_with_geosite(
                source,
                &serde_json::json!({}),
                true,
                Some(&bad_dns),
                true,
            )
            .unwrap();
            assert_eq!(bad_out["dns"]["fallback"][0].as_str(), Some(bad_fallback));
        }

        assert_eq!(strip_geosite_segments("geosite:cn,private"), None);
        assert_eq!(
            strip_geosite_segments("geosite:cn,+.corp.example").as_deref(),
            Some("+.corp.example")
        );

        let divergent_auto: YamlValue = serde_yaml::from_str(
            "\
proxy-groups:
  - {name: Auto, type: fallback, include-all: true}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,Auto
",
        )
        .unwrap();
        let live_divergent = serde_json::json!({
            "proxies": {
                "Auto": { "type": "Fallback", "fixed": "UdpNode", "now": "DIRECT" },
                "UdpNode": { "type": "Hysteria2", "udp": true },
            }
        });
        assert!(!target_resolves_to_proxy(
            &divergent_auto,
            "Auto",
            Some(&live_divergent),
            true
        ));

        let explicit_global_direct: YamlValue = serde_yaml::from_str(
            "\
proxy-groups:
  - {name: GLOBAL, type: select, proxies: [DIRECT]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - AND,((NETWORK,UDP),(DST-PORT,3478)),GLOBAL
  - AND,((NETWORK,UDP),(DST-PORT,19302)),GLOBAL
  - MATCH,GLOBAL
",
        )
        .unwrap();
        let stale_global_live = serde_json::json!({
            "proxies": {
                "GLOBAL": { "type": "Selector", "now": "UdpNode" },
                "UdpNode": { "type": "Hysteria2", "udp": true },
            }
        });
        assert!(!rules_protect_webrtc_with_live(
            &explicit_global_direct,
            Some(&stale_global_live)
        ));
    }

    #[test]
    fn split_dns_promotes_all_explicitly_dialed_fallback_and_rejects_unknown_match_without_providers(
    ) {
        // All overseas resolvers carry validated explicit proxy dialers (even to a
        // hidden group) on a MATCH,DIRECT profile with no visible fallback group:
        // split anti-leak DNS should promote and preserve their explicit dialers.
        let hidden_only = "\
proxy-groups:
  - {name: HiddenProxy, type: select, hidden: true, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - MATCH,DIRECT
";
        let explicit_dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["https://dns.google/dns-query#HiddenProxy"],
        });
        let promoted = dns_candidate_with_geosite(
            hidden_only,
            &serde_json::json!({}),
            true,
            Some(&explicit_dns),
            true,
        )
        .unwrap();
        assert_eq!(promoted["dns"]["respect-rules"].as_bool(), Some(true));
        assert_eq!(
            promoted["dns"]["nameserver"][0].as_str(),
            Some("https://dns.google/dns-query#HiddenProxy")
        );
        assert!(promoted["dns"].get("fallback").is_none());

        // Unknown MATCH target without proxy-providers must not promote split DNS.
        let unknown_match = "\
dns:
  enable: true
rules:
  - MATCH,TypoGroup
";
        let default_dns = saved_dns_payload(None, None);
        let compat = dns_candidate_with_geosite(
            unknown_match,
            &serde_json::json!({}),
            true,
            Some(&default_dns),
            true,
        )
        .unwrap();
        assert_eq!(
            compat["dns"]["nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
        assert!(compat["dns"].get("fallback").is_some());

        // Static non-proxy node types (`reject-drop`, `pass`, `compatible`) must be excluded.
        let mut non_proxy_nodes: YamlValue = serde_yaml::from_str(
            "\
proxy-groups:
  - {name: Main, type: select, proxies: [DropNode]}
proxies:
  - {name: DropNode, type: reject-drop}
  - {name: PassNode, type: pass}
rules:
  - MATCH,Main
",
        )
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut non_proxy_nodes);
        assert!(!rules_protect_webrtc(&non_proxy_nodes));

        // Live-only provider node named by MATCH is accepted for WebRTC when UDP-capable.
        let mut live_only_match: YamlValue = serde_yaml::from_str(
            "\
proxy-providers:
  sub: {type: http, url: 'https://example.com/sub.yaml'}
rules:
  - MATCH,ProviderUdpNode
",
        )
        .unwrap();
        let live_provider = serde_json::json!({
            "proxies": {
                "ProviderUdpNode": { "type": "Hysteria2", "udp": true },
            }
        });
        inject_webrtc_leak_protection_rules_with_live(&mut live_only_match, Some(&live_provider));
        assert!(rules_protect_webrtc_with_live(
            &live_only_match,
            Some(&live_provider)
        ));

        // Trailing root dot on `localhost.` is loopback, and percent-encoded `h3=true` needs UDP.
        assert!(is_loopback_dns_server("https://localhost./dns-query"));
        assert!(dns_server_requires_udp(
            "https://dns.google/dns-query#%68%33=true"
        ));

        // UTF-8 percent-encoded proxy dialer (`#%E4%B8%AD` == `#中`) decodes and promotes;
        // trailing empty segment (`#中&`) clears the dialer per Mihomo semantics.
        assert_eq!(
            explicit_dns_dialer("https://dns.google/dns-query#%E4%B8%AD").as_deref(),
            Some("中")
        );
        assert_eq!(
            explicit_dns_dialer("https://dns.google/dns-query#中&"),
            None
        );

        // Ordinary comma-separated policy preserves literal hostnames after `geosite:`.
        assert_eq!(
            strip_geosite_segments("+.corp.example,geosite:cn,printer").as_deref(),
            Some("+.corp.example,printer")
        );

        // Leading standalone `DST-PORT,3478,REJECT` and spaced `AND, (...) ,Proxy` are preserved;
        // empty `rules: []` is left empty.
        let mut with_reject_and_spaced: YamlValue = serde_yaml::from_str(
            "\
proxy-groups:
  - {name: Proxy, type: select, proxies: [UdpNode]}
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules:
  - DST-PORT,3478,REJECT
  - AND, ((NETWORK,UDP),(DST-PORT,19302)) ,Proxy
  - MATCH,Proxy
",
        )
        .unwrap();
        assert!(rules_protect_webrtc(&with_reject_and_spaced));
        inject_webrtc_leak_protection_rules(&mut with_reject_and_spaced);
        assert_eq!(
            with_reject_and_spaced["rules"].as_sequence().unwrap().len(),
            3
        );

        let mut empty_rules: YamlValue = serde_yaml::from_str(
            "\
proxies:
  - {name: UdpNode, type: hysteria2, server: 192.0.2.11, port: 443}
rules: []
",
        )
        .unwrap();
        inject_webrtc_leak_protection_rules(&mut empty_rules);
        assert_eq!(empty_rules["rules"].as_sequence().unwrap().len(), 0);
    }
}
