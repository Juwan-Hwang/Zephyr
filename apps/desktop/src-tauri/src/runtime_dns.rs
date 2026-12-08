//! Apply the DNS preference as a runtime overlay without changing profile files.

use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;
use serde_yaml::Value as YamlValue;
use tauri::{Emitter as _, Manager as _};
use zephyr_core::config::sanitizer::{merged_mapping_get, remove_keys_resolved};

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

fn preserve_selector_choices_inner(
    candidate: &mut YamlValue,
    live: &JsonValue,
    allow_new_groups: bool,
) -> Result<Vec<(String, String)>, String> {
    let proxies = live
        .get("proxies")
        .and_then(JsonValue::as_object)
        .ok_or("Core returned an invalid proxy snapshot")?;
    let choice = |name: &str| -> Result<Option<&str>, String> {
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
    };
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
            let Some(selected) = choice(name)? else {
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
        if let Some(selected) = choice("GLOBAL")? {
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
    matches!(name, "." | "..")
        || name.as_bytes().windows(3).any(|part| {
            matches!(part, [b'%', first, second] if first.is_ascii_hexdigit() && second.is_ascii_hexdigit())
        })
}

fn validate_selection_group_name(group: &str) -> Result<(), String> {
    if controller_name_requires_collection(group) {
        return Err(
            "This proxy group name cannot be addressed unambiguously by the controller".to_owned(),
        );
    }
    Ok(())
}

fn proxy_group_url(port: u16, group: &str) -> Result<url::Url, String> {
    validate_selection_group_name(group)?;
    let mut target = url::Url::parse(&format!("http://127.0.0.1:{port}/proxies/"))
        .map_err(|error| error.to_string())?;
    target
        .path_segments_mut()
        .map_err(|()| "Invalid proxy controller URL".to_owned())?
        .pop_if_empty()
        .push(group);
    Ok(target)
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

fn send_proxy_selection(
    client: &reqwest::blocking::Client,
    port: u16,
    secret: &str,
    group: &str,
    name: &str,
    timeout: Duration,
) -> Result<(), String> {
    match client
        .put(proxy_group_url(port, group)?)
        .bearer_auth(secret)
        .json(&serde_json::json!({ "name": name }))
        .timeout(timeout)
        .send()
    {
        Ok(response) if response.status().is_success() => Ok(()),
        Ok(response) => {
            use std::io::Read as _;
            let status = response.status();
            let mut bytes = Vec::new();
            // A body failure cannot turn a definite HTTP rejection into an
            // uncertain write. Preserve the status and only bounded detail.
            let _ = response.take(4096).read_to_end(&mut bytes);
            Err(proxy_rejection_message(status, &bytes))
        }
        Err(error) if crate::config_manager::reload_may_still_land(&error) => Err(format!(
            "{PROXY_SWITCH_UNCONFIRMED}: {}",
            error.without_url()
        )),
        Err(error) => Err(format!(
            "Proxy switch did not reach the core: {}",
            error.without_url()
        )),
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
    let mut response = client
        .get(format!("http://127.0.0.1:{port}/proxies"))
        .bearer_auth(secret)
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
        let target = match proxy_group_url(port, group) {
            Ok(target) => target,
            Err(error) => {
                rejected.push(format!("{group}: {error}"));
                continue;
            }
        };
        let result = client
            .put(target)
            .bearer_auth(secret)
            .json(&serde_json::json!({ "name": selected }))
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
        let state = app.state::<crate::core_manager::MihomoState>();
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
        let response = client
            .get(format!("http://127.0.0.1:{port}/proxies"))
            .bearer_auth(&secret)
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
        let state = app.state::<crate::core_manager::MihomoState>();
        let core = crate::backend_event::lock_best_effort(&state.0);
        core.last_port() == Some(self.port)
            && core.last_secret() == self.secret
            && core.started_at() == self.instance
            && !crate::prism::pipeline::core_start_in_progress()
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
pub async fn switch_proxy_node(
    app: tauri::AppHandle,
    group: String,
    name: String,
    generation: u64,
) -> Result<(), String> {
    if group == "GLOBAL" {
        return Err("GLOBAL switches require the global selection command".to_owned());
    }
    if crate::speed_test::speed_test_ready_generation()? != generation {
        return Err("Core configuration changed before the proxy switch".to_owned());
    }
    tokio::task::spawn_blocking(move || {
        let _config = crate::config_manager::lock_run_config_within(Duration::from_secs(5))?;
        if crate::speed_test::speed_test_ready_generation()? != generation {
            return Err("Core configuration changed before the proxy switch".to_owned());
        }
        let state = app.state::<crate::core_manager::MihomoState>();
        let (port, secret, instance) = {
            let core = crate::backend_event::lock_best_effort(&state.0);
            if core.runtime_reload_unconfirmed() {
                return Err(format!(
                    "{PROXY_SWITCH_UNCONFIRMED}: restart the core before another switch"
                ));
            }
            (
                core.last_port().ok_or("Core is stopped")?,
                core.last_secret().to_owned(),
                core.started_at(),
            )
        };
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|error| error.to_string())?;
        let switched = send_proxy_selection(
            &client,
            port,
            &secret,
            &group,
            &name,
            Duration::from_secs(5),
        );
        if let Err(error) = switched {
            if error.starts_with(PROXY_SWITCH_UNCONFIRMED) {
                let mut core = crate::backend_event::lock_best_effort(&state.0);
                let same_instance = core.last_port() == Some(port)
                    && core.last_secret() == secret
                    && core.started_at() == instance;
                if same_instance {
                    core.mark_runtime_reload_unconfirmed();
                }
                drop(core);
                if same_instance {
                    crate::speed_test::speed_test_cancel(None);
                    crate::speed_test::lookup_exit_ip_cancel();
                    crate::speed_test::notify_reloaded(&app);
                }
            }
            return Err(error);
        }
        let core = crate::backend_event::lock_best_effort(&state.0);
        if core.last_port() != Some(port)
            || core.last_secret() != secret
            || core.started_at() != instance
            || crate::prism::pipeline::core_start_in_progress()
        {
            return Err(format!(
                "{PROXY_SWITCH_UNCONFIRMED}: core changed during the switch"
            ));
        }
        drop(core);
        Ok(())
    })
    .await
    .map_err(|error| format!("{PROXY_SWITCH_UNCONFIRMED}: {error}"))?
}

fn dns_candidate(
    source: &str,
    live: &JsonValue,
    enabled: bool,
    dns: Option<&JsonValue>,
) -> Result<YamlValue, String> {
    let mut candidate: YamlValue =
        serde_yaml::from_str(source).map_err(|error| format!("Invalid runtime config: {error}"))?;
    let map = candidate
        .as_mapping_mut()
        .ok_or("Runtime config must be a mapping")?;
    if !live.is_object() {
        return Err("Core returned an invalid general config".to_owned());
    }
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
            keep_profile_dns_routing(overlay_map, profile_dns.as_ref());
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

/// DNS keys that route resolution rather than choose its servers. The
/// overlay's `nameserver`/`fallback` replace the profile's, but these keep
/// the profile's choice when the overlay itself does not set them.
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

/// Complete the overlay's `dns` section from the profile's.
///
/// Mihomo resolves proxy server names with `proxy-server-nameserver`, and
/// without one with the main resolver. The overlay always sets `fallback`
/// (foreign `DoH`) and never `fallback-filter`, so mihomo's default filter
/// (`GeoIP` CN) sends every name that resolves outside China — most node
/// servers — to the fallback servers. Where those are unreachable, every
/// node fails to resolve and every latency test times out. v2.5.0 sent the
/// overlay through `PATCH /configs`, which ignores `dns`, so this never
/// happened before the overlay became a full reload.
///
/// The profile's own routing keys are kept, and node servers resolve with
/// the overlay's `nameserver` list when neither the overlay nor the profile
/// names a `proxy-server-nameserver`.
fn keep_profile_dns_routing(
    overlay: &mut serde_yaml::Mapping,
    profile: Option<&serde_yaml::Mapping>,
) {
    if let Some(profile_dns) = profile {
        for name in PROFILE_DNS_ROUTING_KEYS {
            if merged_mapping_get(overlay, name, 0).is_some() {
                continue;
            }
            if let Some(value) = merged_mapping_get(profile_dns, name, 0) {
                overlay.insert(YamlValue::String(name.to_owned()), value.clone());
            }
        }
    }
    let has_proxy_servers = merged_mapping_get(overlay, "proxy-server-nameserver", 0)
        .and_then(YamlValue::as_sequence)
        .is_some_and(|servers| !servers.is_empty());
    if !has_proxy_servers {
        if let Some(servers) = merged_mapping_get(overlay, "nameserver", 0)
            .filter(|value| value.as_sequence().is_some_and(|list| !list.is_empty()))
            .cloned()
        {
            remove_keys_resolved(overlay, &["proxy-server-nameserver"]);
            overlay.insert(
                YamlValue::String("proxy-server-nameserver".to_owned()),
                servers,
            );
        }
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri hands commands the handle by value.
pub fn runtime_dns_ready(app: tauri::AppHandle) -> Result<bool, String> {
    let generation = crate::speed_test::speed_test_ready_generation()?;
    let state = app.state::<crate::core_manager::MihomoState>();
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
    let state = app.state::<crate::core_manager::MihomoState>();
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

#[tauri::command]
pub async fn apply_runtime_dns(
    app: tauri::AppHandle,
    enabled: bool,
    dns: Option<JsonValue>,
    generation: Option<u64>,
) -> Result<(), String> {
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
    apply_runtime_dns_inner(app, true, None, true, None).await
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
) -> Result<(), String> {
    let admitted_generation = generation.unwrap_or_else(crate::speed_test::speed_test_generation);
    let mode_guard = crate::core_manager::core::subscription::lock_mode_for_overlay(&app).await?;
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
            return Err(if background_only {
                "DNS_READ_RETRY: core changed before DNS admission".to_owned()
            } else {
                DNS_UPDATE_RETIRED.to_owned()
            });
        }
        // A newly opened page owns current/unsaved choices. It performs its
        // startup restoration; a previously queued background restore yields.
        if background_only && (app.get_webview_window("main").is_some() || is_shutting_down()) {
            return Ok(());
        }
        // Read saved intent only after admission. A page may have opened,
        // saved another preference and closed while this worker waited.
        let (requested_enabled, requested_dns) = if background_only {
            let settings_state = app.state::<crate::SettingsState>();
            let settings = crate::backend_event::lock_best_effort(&settings_state.0);
            let Some(saved_enabled) = settings.dns_rewrite_enabled else {
                // A returning page may still hold the legacy local-storage
                // choice. Wait for migration instead of inventing an on value.
                return Ok(());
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
            return Err("DNS update unavailable during core startup or reload".to_owned());
        }
        let state = app.state::<crate::core_manager::MihomoState>();
        let (port, secret, instance, source) = {
            let core = crate::backend_event::lock_best_effort(&state.0);
            let port = core.last_port().ok_or("Core is stopped")?;
            if core.runtime_reload_unconfirmed() {
                return Err(
                    "DNS update requires a confirmed core configuration; restart the core first"
                        .to_owned(),
                );
            }
            let source = core.confirmed_runtime_config().ok_or(
                "DNS update requires a confirmed core configuration; reload or restart first",
            )?;
            // A recreated page confirms its saved-off preference through this
            // command too. A fresh confirmed core needs no disabling reload.
            if !requested_enabled && !core.dns_overlay_applied() {
                return Ok(());
            }
            if port == 0 {
                return Err("DNS update requires an enabled core controller".to_owned());
            }
            (
                port,
                core.last_secret().to_owned(),
                core.started_at(),
                source.to_owned(),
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
        let general_response = client
            .get(format!("http://127.0.0.1:{port}/configs"))
            .bearer_auth(&secret)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(read_error)?;
        let live = read_controller_json(general_response, "live general config", background_only)
            .map_err(current_error)?;
        if background_only && (app.get_webview_window("main").is_some() || is_shutting_down()) {
            return Ok(());
        }
        let proxy_response = client
            .get(format!("http://127.0.0.1:{port}/proxies"))
            .bearer_auth(&secret)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(read_error)?;
        let proxies = read_controller_json(proxy_response, "live proxy snapshot", background_only)
            .map_err(current_error)?;
        let mut candidate = dns_candidate(&source, &live, requested_enabled, requested_dns.as_ref())
            .map_err(current_error)?;
        let selections =
            preserve_selector_choices(&mut candidate, &proxies).map_err(current_error)?;
        let payload = serde_yaml::to_string(&candidate)
            .map_err(|error| current_error(error.to_string()))?;
        crate::speed_test::validate_diagnostic_ports_with_held(
            &payload,
            crate::speed_test::held_port(&app),
        )
        .map_err(current_error)?;
        if !same_core() {
            return Err(current_error("Core changed during DNS update".to_owned()));
        }
        let mut route = crate::speed_test::injected_route(&candidate);
        // DNS is an overlay. Preserve its pre-overlay base for disable/reapply;
        // a save-only disk candidate must never become this reload's source.
        route.confirmed_config = Some(source);
        if background_only && (app.get_webview_window("main").is_some() || is_shutting_down()) {
            return Ok(());
        }
        let sent = client
            .put(format!("http://127.0.0.1:{port}/configs?force=true"))
            .bearer_auth(&secret)
            .json(&serde_json::json!({ "payload": payload }))
            .send();
        match sent {
            Ok(reload_response) if reload_response.status().is_success() => {
                if !same_core() {
                    return Err(current_error(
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
                            return Err(current_error(format!(
                                "DNS update outcome is unconfirmed; proxy selections could not be restored: {error}"
                            )));
                        }
                    };
                if !same_core() {
                    return Err(current_error(
                        "DNS update outcome is unconfirmed; core changed during selection restore"
                            .to_owned(),
                    ));
                }
                if !crate::speed_test::confirm_listener(&app, route, port, &secret, instance) {
                    return Err(current_error(
                        "DNS update outcome is unconfirmed; runtime confirmation was not accepted"
                            .to_owned(),
                    ));
                }
                {
                    let mut core = crate::backend_event::lock_best_effort(&state.0);
                    let retired = core.last_port() != Some(port)
                        || core.last_secret() != secret
                        || core.started_at() != instance;
                    if retired {
                        return Err(DNS_UPDATE_RETIRED.to_owned());
                    }
                    if crate::prism::pipeline::core_start_in_progress() {
                        return Err(
                            "DNS update outcome is unconfirmed; core changed during confirmation"
                                .to_owned(),
                        );
                    }
                    core.set_dns_overlay_applied(requested_enabled);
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
                Ok(())
            }
            Ok(reload_response) => Err(current_error(format!(
                "Core rejected DNS update with HTTP {}",
                reload_response.status()
            ))),
            Err(error) => {
                if !same_instance() {
                    return Err(DNS_UPDATE_RETIRED.to_owned());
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
                    return Err(current_error(
                        "DNS update outcome is unconfirmed; restart the core, then retry"
                            .to_owned(),
                    ));
                }
                Err(current_error(format!(
                    "DNS update did not reach the core: {}",
                    error.without_url()
                )))
            }
        }
    })
    .await
    .map_err(|error| format!("DNS update task failed: {error}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let source = "dns:\n  enable: true\n  nameserver: [192.0.2.1]\n  proxy-server-nameserver: [192.0.2.53]\n  fallback-filter: {geoip: false}\n  nameserver-policy: {'+.lan': 192.0.2.9}\n";
        let dns = serde_json::json!({
            "enable": true,
            "nameserver": ["https://doh.pub/dns-query"],
            "fallback": ["https://dns.google/dns-query"],
        });
        let candidate = dns_candidate(source, &serde_json::json!({}), true, Some(&dns)).unwrap();
        let out = &candidate["dns"];
        assert_eq!(
            out["proxy-server-nameserver"][0].as_str(),
            Some("192.0.2.53")
        );
        assert_eq!(out["fallback-filter"]["geoip"].as_bool(), Some(false));
        assert_eq!(
            out["nameserver-policy"]["+.lan"].as_str(),
            Some("192.0.2.9")
        );
        assert_eq!(
            out["nameserver"][0].as_str(),
            Some("https://doh.pub/dns-query")
        );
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
        core.set_confirmed_runtime_config(Some("dns: {enable: true}".to_owned()));
        core.set_dns_overlay_applied(true);
        assert!(core.dns_overlay_applied());
        core.set_confirmed_runtime_config(Some("dns: {enable: false}".to_owned()));
        assert!(!core.dns_overlay_applied());
        core.set_dns_overlay_applied(true);
        core.set_confirmed_runtime_config(None);
        assert!(!core.dns_overlay_applied());
        assert!(core.confirmed_runtime_config().is_none());
        core.set_dns_overlay_applied(true);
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
}
