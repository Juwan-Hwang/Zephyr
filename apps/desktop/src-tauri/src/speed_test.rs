//! Download speed test and exit-IP lookup.
//!
//! mihomo's REST API can only measure a node's delay, so a download through one
//! chosen node needs its own way in. Every runtime config gets a hidden select
//! group, [`SPEED_TEST_GROUP`], that holds all the profile's nodes, and a mixed
//! listener on loopback bound to that group. A guarded native command points
//! the group at the node under test and the download below
//! goes through the listener, so it never touches the user's own selection and
//! no rule can send it DIRECT.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use serde::Serialize;
use tauri::Emitter as _;
use zephyr_kernel::ClashRequest;

use crate::kernel::control::ClashApi;

/// Name of the hidden group the speed-test listener routes through.
pub const SPEED_TEST_GROUP: &str = "ZEPHYR-SPEED-TEST";
/// Name of the injected listener.
pub const SPEED_TEST_LISTENER: &str = "zephyr-speed-test";
/// Event that carries live progress.
pub const PROGRESS_EVENT: &str = "speed-test-progress";
const INVALIDATED_EVENT: &str = "diagnostics-invalidated";

pub(crate) fn notify_reloaded(app: &tauri::AppHandle) {
    let _ = app.emit(INVALIDATED_EVENT, ());
}

pub(crate) fn reconcile_unknown_listener(
    app: &tauri::AppHandle,
    candidate_owned: bool,
    expected_instance: Option<Instant>,
) {
    use tauri::Manager as _;
    let state = app.state::<crate::core_manager::CoreState>();
    if let Ok(mut core) = state.0.lock() {
        reconcile_unknown_core(&mut core, candidate_owned, expected_instance);
    };
}

fn reconcile_unknown_core(
    core: &mut crate::core_manager::core::CoreData,
    candidate_owned: bool,
    expected_instance: Option<Instant>,
) {
    if expected_instance.is_none()
        || core.started_at() != expected_instance
        || core.last_port().is_none()
    {
        return;
    }
    // A bound socket cannot prove a timed-out PUT has finished. Keep
    // admission closed until this particular process is replaced.
    let owned = core
        .speed_test_group_owned()
        .filter(|before| *before == candidate_owned);
    core.set_speed_test_listener(None);
    core.set_speed_test_group_owned(owned);
    core.mark_runtime_reload_unconfirmed();
    core.set_confirmed_runtime_config(None);
}

/// Bumped by [`speed_test_cancel`] with no run; every download stops when it changes.
static CANCEL_GEN: AtomicU64 = AtomicU64::new(0);
/// Runs cancelled during this process session, including requests still on
/// their way to native code. A newer run is never touched by an older cancel.
/// Tombstones cannot be evicted merely because native work is not active yet.
static RUN_CANCELLATIONS: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// Bumped by [`lookup_exit_ip_cancel`]; a lookup sends nothing more once it changes.
static LOOKUP_GEN: AtomicU64 = AtomicU64::new(0);
// Keep the selector pinned through the body of each diagnostic or private
// transfer. A queued selection must keep its lease even if the IPC is dropped.
pub(crate) static PRIVATE_ROUTE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());
const ROUTE_BUSY: &str = "The diagnostic route is in use";
static RELOADS: AtomicUsize = AtomicUsize::new(0);
static LOOKUP_CANCELLED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(crate) const MAX_SECS: u64 = 60;
const MAX_BYTES_CAP: u64 = 1 << 30;
const MAX_RUN_ID_BYTES: usize = 128;

fn validate_run_id(run: Option<&str>) -> Result<(), String> {
    if run.is_some_and(|id| id.len() > MAX_RUN_ID_BYTES) {
        return Err("Diagnostic run ID is too long".to_owned());
    }
    Ok(())
}

fn key(s: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(s.to_owned())
}

thread_local! {
    /// The port the running core's listener holds, while a config for that
    /// core is being rebuilt on this thread (see [`with_running_port`]).
    static RUNNING_PORT: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
}

/// Run `f` (which prepares a config for the core that runs now) keeping the
/// listener on `port`, the one that core holds: a fresh port would leave the
/// config naming a listener the core never opened if its reload fails.
pub fn with_running_port<T>(port: Option<u16>, f: impl FnOnce() -> T) -> T {
    struct RestorePort(Option<u16>);
    impl Drop for RestorePort {
        fn drop(&mut self) {
            RUNNING_PORT.with(|value| value.set(self.0));
        }
    }
    let _restore = RestorePort(RUNNING_PORT.with(|value| value.replace(port)));
    f()
}

/// A free loopback port for the listener. The last one is kept while it is
/// still free, so a restart usually reuses it; one another program has taken
/// meanwhile (or the previous core still holds) is replaced by a fresh one.
/// A rebuild for the running core keeps the port that core holds.
fn listener_port(config: &serde_yaml::Value) -> Option<u16> {
    static PORT: std::sync::Mutex<Option<u16>> = std::sync::Mutex::new(None);
    if let Some(p) = RUNNING_PORT.with(std::cell::Cell::get) {
        *PORT.lock().ok()? = Some(p);
        return Some(p);
    }
    let free = |p: u16| std::net::TcpListener::bind(("127.0.0.1", p)).is_ok();
    let last = *PORT.lock().ok()?;
    if let Some(p) = last.filter(|&p| free(p) && !conflicts_with_proxy_port(config, p)) {
        return Some(p);
    }
    for _ in 0..8 {
        let fresh = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|listener| listener.local_addr())
            .map(|address| address.port())
            .ok()?;
        if !conflicts_with_proxy_port(config, fresh) {
            *PORT.lock().ok()? = Some(fresh);
            return Some(fresh);
        }
    }
    None
}

fn names_in(seq: Option<&serde_yaml::Value>) -> Vec<String> {
    seq.and_then(serde_yaml::Value::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(entry_name)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn entry_name(item: &serde_yaml::Value) -> Option<&str> {
    item.as_mapping()?.iter().find_map(|(field, value)| {
        let mut untagged = field;
        while let serde_yaml::Value::Tagged(tag) = untagged {
            untagged = &tag.value;
        }
        if untagged.as_str() == Some("name") {
            value.as_str()
        } else {
            None
        }
    })
}

/// Whether a `proxy-groups` entry is the hidden group [`inject`] adds (a
/// profile's own group of that name is not).
#[must_use]
pub fn is_injected_group(item: &serde_yaml::Value) -> bool {
    let s = |k: &str| item.get(k).and_then(serde_yaml::Value::as_str);
    s("name") == Some(SPEED_TEST_GROUP)
        && s("type") == Some("select")
        && item.get("hidden").and_then(serde_yaml::Value::as_bool) == Some(true)
        && item.get("include-all").and_then(serde_yaml::Value::as_bool) == Some(true)
        && s("x-zephyr-owner") == Some(owner_token())
}

fn owner_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

/// Whether `item` (an entry of `list` named `name`) is the one [`inject`] adds.
fn app_owned(list: Option<&serde_yaml::Value>, name: &str) -> Option<bool> {
    let mut matches = list?
        .as_sequence()?
        .iter()
        .filter(|v| entry_name(v) == Some(name));
    let item = matches.next()?;
    if matches.any(|entry| !owned_entry(entry, name)) {
        return Some(false);
    }
    Some(owned_entry(item, name))
}

fn owned_entry(item: &serde_yaml::Value, name: &str) -> bool {
    let s = |k: &str| item.get(k).and_then(serde_yaml::Value::as_str);
    if name == SPEED_TEST_GROUP {
        is_injected_group(item)
    } else {
        s("name") == Some(SPEED_TEST_LISTENER)
            && s("type") == Some("mixed")
            && s("listen") == Some("127.0.0.1")
            && s("proxy") == Some(SPEED_TEST_GROUP)
            && has_credentials(item)
    }
}

/// A profile's listener with arbitrary credentials is not app-owned.
fn has_credentials(item: &serde_yaml::Value) -> bool {
    item.get("users")
        .and_then(serde_yaml::Value::as_sequence)
        .and_then(|u| u.first())
        .is_some_and(|u| {
            let s = |k: &str| u.get(k).and_then(serde_yaml::Value::as_str);
            let (user, pass) = listener_credentials();
            s("username") == Some(user) && s("password") == Some(pass)
        })
}

/// Resolve merge sources before their parents in the diagnostic-only copy.
/// The original profile is retained for publication. `serde_yaml`'s top-down
/// merge pass can otherwise let a later source beat an earlier nested one.
fn resolve_diagnostic_merges(value: &mut serde_yaml::Value, depth: usize) -> Result<(), String> {
    if depth > 128 {
        return Err("Runtime diagnostic YAML nesting exceeds the limit".to_owned());
    }
    #[allow(clippy::wildcard_enum_match_arm)]
    match value {
        serde_yaml::Value::Mapping(map) => {
            for child in map.values_mut() {
                resolve_diagnostic_merges(child, depth + 1)?;
            }
            value.apply_merge().map_err(|error| error.to_string())?;
        }
        serde_yaml::Value::Sequence(items) => {
            for child in items {
                resolve_diagnostic_merges(child, depth + 1)?;
            }
        }
        serde_yaml::Value::Tagged(tagged) => {
            resolve_diagnostic_merges(&mut tagged.value, depth + 1)?;
            *value = tagged.value.clone();
        }
        _ => {}
    }
    Ok(())
}

/// Add the hidden group and the loopback listener to a runtime config, or
/// put back whichever of the two a script dropped.
///
/// Leaves the config alone, and returns `None`, when the profile has its own
/// group, proxy or listener under either name, or when `proxy-groups` /
/// `listeners` is not a list: the user's own config always wins over the
/// speed test. Returns the listener's port otherwise.
pub fn inject(yaml: &mut serde_yaml::Value, requested_port: u16) -> Option<u16> {
    let mut effective = yaml.clone();
    if resolve_diagnostic_merges(&mut effective, 0).is_err() {
        return None;
    }
    // The core resolves merges inside list entries too. A name inherited by
    // a user entry must reserve it just like a directly written name.
    for (list, reserved) in [
        ("proxy-groups", SPEED_TEST_GROUP),
        ("proxies", SPEED_TEST_GROUP),
        ("listeners", SPEED_TEST_LISTENER),
    ] {
        if let (Some(raw), Some(resolved)) = (
            yaml.get(list).and_then(serde_yaml::Value::as_sequence),
            effective.get(list).and_then(serde_yaml::Value::as_sequence),
        ) {
            if raw.iter().zip(resolved).any(|(before, after)| {
                entry_name(after) == Some(reserved) && entry_name(before) != Some(reserved)
            }) {
                if list == "listeners" {
                    if let Some(entries) = yaml
                        .get_mut("listeners")
                        .and_then(serde_yaml::Value::as_sequence_mut)
                    {
                        entries.retain(|entry| !owned_entry(entry, SPEED_TEST_LISTENER));
                    }
                    remove_unreferenced_group(yaml);
                } else {
                    remove_injected_route(yaml);
                }
                return None;
            }
        }
    }
    // A script may append a user entry after our previous injection. Remove
    // only our entries when that happens, so the user's name remains unique.
    let conflicts = |list: &str, name: &str| {
        yaml.get(list)
            .and_then(serde_yaml::Value::as_sequence)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .filter(|entry| entry_name(entry) == Some(name))
                    .count()
                    > 1
                    && app_owned(yaml.get(list), name) == Some(false)
            })
    };
    if conflicts("proxy-groups", SPEED_TEST_GROUP) {
        remove_injected_route(yaml);
        return None;
    }
    if conflicts("listeners", SPEED_TEST_LISTENER) {
        if let Some(entries) = yaml
            .get_mut("listeners")
            .and_then(serde_yaml::Value::as_sequence_mut)
        {
            entries.retain(|entry| !owned_entry(entry, SPEED_TEST_LISTENER));
        }
        remove_unreferenced_group(yaml);
        return None;
    }
    // A user listener may occupy the requested diagnostic port and still
    // reference our selector. Resolve that ownership before port cleanup.
    if app_owned(yaml.get("listeners"), SPEED_TEST_LISTENER) == Some(false) {
        remove_unreferenced_group(yaml);
        return None;
    }
    let port = if RUNNING_PORT.with(std::cell::Cell::get).is_some() {
        requested_port
    } else {
        owned_listener_port(yaml).unwrap_or(requested_port)
    };
    // Check inherited ports before any merge-related early return, so a
    // reinjected config cannot retain our listener on the user's new port.
    if conflicts_with_proxy_port(&effective, port) {
        retire_owned_listener(yaml);
        return None;
    }
    // An inherited provider can conflict with a previously injected group.
    // Clean up our route before the inherited-list guard returns below.
    if effective
        .as_mapping()
        .and_then(|map| {
            zephyr_core::config::sanitizer::merged_mapping_get(map, "proxy-providers", 0)
        })
        .and_then(serde_yaml::Value::as_mapping)
        .is_some_and(|providers| {
            zephyr_core::config::sanitizer::merged_mapping_get(providers, SPEED_TEST_GROUP, 0)
                .is_some()
        })
    {
        remove_injected_route(yaml);
        return None;
    }
    let proxies =
        zephyr_core::config::sanitizer::merged_mapping_get(effective.as_mapping()?, "proxies", 0);
    if names_in(proxies)
        .iter()
        .any(|name| name == SPEED_TEST_GROUP)
    {
        remove_injected_route(yaml);
        return None;
    }
    let map = yaml.as_mapping()?;
    // Unrelated inherited settings do not prevent diagnostics. Do not hide
    // inherited route lists by injecting explicit values. Effective ports were
    // checked above, and injection does not overwrite those keys.
    if map.contains_key(key("<<"))
        && ["proxy-groups", "listeners", "proxies", "proxy-providers"]
            .iter()
            .any(|name| yaml.get(*name).is_none() && effective.get(*name).is_some())
    {
        // This branch cannot canonicalize the selector without flattening
        // inherited lists. Retire our listener even when the marker survives:
        // an override may have changed the selector's safe REJECT fallback.
        retire_owned_listener(yaml);
        return None;
    }
    let groups_key = key("proxy-groups");
    let listeners_key = key("listeners");
    // A tagged key (`!custom proxy-groups`) is the same entry to the core: a
    // plain one beside it would be a duplicate the core refuses.
    if map.keys().any(|k| {
        matches!(k, serde_yaml::Value::Tagged(t)
            if t.value.as_str().is_some_and(|s| s == "proxy-groups" || s == "listeners"))
    }) {
        retire_owned_listener(yaml);
        return None;
    }
    for k in [&groups_key, &listeners_key] {
        if let Some(v) = map.get(k) {
            if !v.is_sequence() && !v.is_null() {
                return None;
            }
        }
    }
    // Ours (from an earlier injection) is kept; a profile's own is a conflict.
    let has_group = match app_owned(map.get(&groups_key), SPEED_TEST_GROUP) {
        Some(false) => {
            remove_injected_route(yaml);
            return None;
        }
        Some(true) => true,
        None => false,
    };
    let has_listener = app_owned(map.get(&listeners_key), SPEED_TEST_LISTENER) == Some(true);
    let map = yaml.as_mapping_mut()?;

    let mut group = serde_yaml::Mapping::new();
    group.insert(key("name"), key(SPEED_TEST_GROUP));
    group.insert(key("type"), key("select"));
    // Every node, provider nodes included; never another group.
    group.insert(key("include-all"), serde_yaml::Value::Bool(true));
    // Filter direct-capable provider replacements when the core rebuilds the
    // group at dial time. This does not pin an adapter's identity across updates.
    group.insert(key("exclude-type"), key("Direct|Compatible|Pass"));
    // A missing member falls back to REJECT. A same-name replacement still
    // needs the type filter above; the name check alone cannot bind an adapter.
    group.insert(
        key("proxies"),
        serde_yaml::Value::Sequence(vec![key("REJECT")]),
    );
    group.insert(key("hidden"), serde_yaml::Value::Bool(true));
    // Shape alone cannot distinguish a user's identically named selector.
    // Mihomo ignores this extension; it survives our YAML/script round trips.
    group.insert(key("x-zephyr-owner"), key(owner_token()));

    let mut listener = serde_yaml::Mapping::new();
    listener.insert(key("name"), key(SPEED_TEST_LISTENER));
    listener.insert(key("type"), key("mixed"));
    listener.insert(key("listen"), key("127.0.0.1"));
    listener.insert(key("port"), serde_yaml::Value::Number(port.into()));
    listener.insert(key("proxy"), key(SPEED_TEST_GROUP));
    listener.insert(key("udp"), serde_yaml::Value::Bool(false));
    // Its own credentials, never the profile's global `authentication`
    // (which the app does not know) and never none: any local program could
    // otherwise proxy through every node without a password.
    let (user, pass) = listener_credentials();
    let mut entry = serde_yaml::Mapping::new();
    entry.insert(key("username"), key(user));
    entry.insert(key("password"), key(pass));
    listener.insert(
        key("users"),
        serde_yaml::Value::Sequence(vec![serde_yaml::Value::Mapping(entry)]),
    );

    for (k, item, present) in [
        (groups_key, serde_yaml::Value::Mapping(group), has_group),
        (
            listeners_key,
            serde_yaml::Value::Mapping(listener),
            has_listener,
        ),
    ] {
        if present {
            // All entries with this name passed the ownership check. Restore
            // one canonical entry even if a script duplicated ours.
            if let Some(entries) = map.get_mut(&k).and_then(serde_yaml::Value::as_sequence_mut) {
                let name = item.get("name").and_then(serde_yaml::Value::as_str);
                entries
                    .retain(|entry| entry.get("name").and_then(serde_yaml::Value::as_str) != name);
                entries.push(item);
            }
            continue;
        }
        // Through a tag (`!groups [...]`) too: replacing the list would drop
        // the profile's own groups or listeners.
        if let Some(seq) = map.get_mut(&k).and_then(serde_yaml::Value::as_sequence_mut) {
            seq.push(item);
        } else {
            map.insert(k, serde_yaml::Value::Sequence(vec![item]));
        }
    }
    injected_port(yaml)
}

fn owned_listener_port(yaml: &serde_yaml::Value) -> Option<u16> {
    let listeners = yaml.get("listeners");
    if app_owned(listeners, SPEED_TEST_LISTENER) != Some(true) {
        return None;
    }
    let listener = listeners?.as_sequence()?.iter().find(|entry| {
        entry.get("name").and_then(serde_yaml::Value::as_str) == Some(SPEED_TEST_LISTENER)
    })?;
    u16::try_from(listener.get("port")?.as_u64()?).ok()
}

fn conflicts_with_proxy_port(yaml: &serde_yaml::Value, port: u16) -> bool {
    let field =
        |name| zephyr_core::config::sanitizer::merged_mapping_get(yaml.as_mapping()?, name, 0);
    if field("external-controller")
        .and_then(serde_yaml::Value::as_str)
        .and_then(|address| address.rsplit(':').next())
        .and_then(|value| value.parse::<u16>().ok())
        == Some(port)
    {
        return true;
    }
    if field("dns")
        .and_then(serde_yaml::Value::as_mapping)
        .is_some_and(|dns| {
            let get = |name| zephyr_core::config::sanitizer::merged_mapping_get(dns, name, 0);
            get("enable").and_then(serde_yaml::Value::as_bool) == Some(true)
                && get("listen")
                    .and_then(serde_yaml::Value::as_str)
                    .and_then(|address| address.rsplit_once(':'))
                    .is_some_and(|(host, value)| {
                        value.parse::<u16>() == Ok(port)
                            && matches!(
                                host.trim_matches(['[', ']']),
                                "" | "0.0.0.0" | "::" | "127.0.0.1" | "localhost"
                            )
                    })
        })
    {
        return true;
    }
    if field("tunnels")
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|tunnels| {
            tunnels
                .iter()
                .any(|tunnel| tunnel_conflicts_with_port(tunnel, port))
        })
    {
        return true;
    }
    let matches_port = |value: &serde_yaml::Value| {
        if let Some(number) = value.as_u64() {
            return number == u64::from(port);
        }
        value.as_str().is_some_and(|text| {
            text.split([',', '/']).any(|entry| {
                if let Some((lo, hi)) = entry.split_once('-') {
                    match (lo.trim().parse::<u16>(), hi.trim().parse::<u16>()) {
                        (Ok(start), Ok(end)) => start <= port && port <= end,
                        _ => false,
                    }
                } else {
                    entry.trim().parse::<u16>() == Ok(port)
                }
            })
        })
    };
    let owned_port = owned_listener_port(yaml);
    if field("listeners")
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|listeners| {
            listeners.iter().any(|entry| {
                let owned = owned_port.is_some()
                    && entry.get("name").and_then(serde_yaml::Value::as_str)
                        == Some(SPEED_TEST_LISTENER);
                !owned
                    && entry.as_mapping().is_some_and(|map| {
                        zephyr_core::config::sanitizer::merged_mapping_get(map, "port", 0)
                            .is_some_and(matches_port)
                    })
            })
        })
    {
        return true;
    }
    [
        "mixed-port",
        "port",
        "socks-port",
        "redir-port",
        "tproxy-port",
    ]
    .iter()
    .filter_map(|name| field(name))
    .any(matches_port)
}

fn tunnel_conflicts_with_port(tunnel: &serde_yaml::Value, port: u16) -> bool {
    let local_address = |address: &str| {
        address.rsplit_once(':').is_some_and(|(host, value)| {
            value.parse::<u16>() == Ok(port)
                && matches!(
                    host.trim_matches(['[', ']']),
                    "" | "0.0.0.0" | "::" | "127.0.0.1" | "localhost"
                )
        })
    };
    if let Some(compact) = tunnel.as_str() {
        let mut parts = compact.split(',').map(str::trim);
        return parts
            .next()
            .is_some_and(|networks| networks.split('/').any(|network| network == "tcp"))
            && parts.next().is_some_and(local_address);
    }
    let Some(mapping) = tunnel.as_mapping() else {
        return false;
    };
    let field = |name| zephyr_core::config::sanitizer::merged_mapping_get(mapping, name, 0);
    field("network")
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|networks| {
            networks
                .iter()
                .any(|network| network.as_str() == Some("tcp"))
        })
        && field("address")
            .and_then(serde_yaml::Value::as_str)
            .is_some_and(local_address)
}

fn remove_injected_route(yaml: &mut serde_yaml::Value) {
    for (list, name) in [
        ("proxy-groups", SPEED_TEST_GROUP),
        ("listeners", SPEED_TEST_LISTENER),
    ] {
        if let Some(entries) = yaml
            .as_mapping_mut()
            .and_then(|map| zephyr_core::config::sanitizer::merged_mapping_get_mut(map, list, 0))
            .and_then(serde_yaml::Value::as_sequence_mut)
        {
            entries.retain(|entry| !owned_entry(entry, name));
        }
    }
}

fn remove_unreferenced_group(yaml: &mut serde_yaml::Value) {
    let mut without_group = yaml.clone();
    if let Some(groups) = without_group
        .as_mapping_mut()
        .and_then(|map| {
            zephyr_core::config::sanitizer::merged_mapping_get_mut(map, "proxy-groups", 0)
        })
        .and_then(serde_yaml::Value::as_sequence_mut)
    {
        groups.retain(|group| !is_injected_group(group));
    }
    // Preserve any possible user reference, including rule strings and tagged
    // values. A retained group still has independent app ownership below.
    if serde_yaml::to_string(&without_group).is_ok_and(|text| !text.contains(SPEED_TEST_GROUP)) {
        *yaml = without_group;
    }
}

fn retire_owned_listener(yaml: &mut serde_yaml::Value) {
    if let Some(listeners) = yaml
        .as_mapping_mut()
        .and_then(|map| zephyr_core::config::sanitizer::merged_mapping_get_mut(map, "listeners", 0))
        .and_then(serde_yaml::Value::as_sequence_mut)
    {
        listeners.retain(|entry| !owned_entry(entry, SPEED_TEST_LISTENER));
    }
    remove_unreferenced_group(yaml);
}

/// Username and password of the listener, random and fixed for this process.
fn listener_credentials() -> (&'static str, &'static str) {
    static PASS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    (
        "zephyr",
        PASS.get_or_init(|| uuid::Uuid::new_v4().simple().to_string()),
    )
}

/// The renderer has no need for credentials belonging to native diagnostics.
/// Visit merge sources too; serialization can retain their listener lists.
pub(crate) fn remove_private_listeners_from_response(value: &mut serde_json::Value) {
    #[allow(clippy::wildcard_enum_match_arm)]
    match value {
        serde_json::Value::Object(map) => {
            // A merge source can retain the secret even when its username is
            // overridden, so also remove raw copies of the private password.
            if map.get("password").and_then(serde_json::Value::as_str)
                == Some(listener_credentials().1)
            {
                map.remove("password");
            }
            for child in map.values_mut() {
                remove_private_listeners_from_response(child);
            }
        }
        serde_json::Value::Array(entries) => {
            let (username, password) = listener_credentials();
            entries.retain(|entry| {
                let Ok(mut effective) = serde_yaml::to_value(entry) else {
                    return true;
                };
                let _ = resolve_diagnostic_merges(&mut effective, 0);
                let private_user = |user: &serde_yaml::Value| {
                    user.get("username").and_then(serde_yaml::Value::as_str) == Some(username)
                        && user.get("password").and_then(serde_yaml::Value::as_str)
                            == Some(password)
                };
                !private_user(&effective)
                    && !effective
                        .get("users")
                        .and_then(serde_yaml::Value::as_sequence)
                        .is_some_and(|users| users.iter().any(private_user))
            });
            for child in entries {
                remove_private_listeners_from_response(child);
            }
        }
        _ => {}
    }
}

/// [`inject`] with this run's port. Nothing is recorded here: a prepared
/// config is not a running one (a start can still fail, a rebuild can run
/// with the core stopped). The start/reload path confirms the listener before
/// publishing it in core state.
pub fn inject_for_runtime(yaml: &mut serde_yaml::Value) {
    let mut effective = yaml.clone();
    if resolve_diagnostic_merges(&mut effective, 0).is_err() {
        return;
    }
    if let Some(p) = listener_port(&effective) {
        // Runtime preparation has already selected the held or a free port.
        // Override stale embedded ports without changing inject's standalone
        // idempotence for callers that have not performed that selection.
        with_running_port(Some(p), || {
            let _ = inject(yaml, p);
        });
    }
}

/// Produce evidence from this process's injection secrets. A colliding
/// profile name does not grant the adapter permission to rebuild the group.
#[must_use]
pub fn managed_speed_test(
    yaml: &serde_yaml::Value,
) -> Option<zephyr_kernel::managed::SpeedTest<'static>> {
    let port = injected_port(yaml)?;
    let (username, password) = listener_credentials();
    Some(zephyr_kernel::managed::SpeedTest {
        owner: owner_token(),
        username,
        password,
        port,
    })
}

/// The speed-test listener of a config: its port and the credentials it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub port: u16,
    pub auth: Option<(String, String)>,
}

/// Group ownership survives a script replacing only the diagnostic listener.
#[derive(Clone, Default)]
pub struct DiagnosticRoute {
    pub listener: Option<Listener>,
    pub group_owned: bool,
    // Captured with the route before dispatch, published only after acceptance.
    pub(crate) confirmed_config: Option<crate::kernel::state::AcceptedText>,
    pub(crate) dns: crate::kernel::state::EffectiveDns,
    pub(crate) revision: Option<u64>,
    pub(crate) report: zephyr_kernel::RenderReport,
}

impl DiagnosticRoute {
    pub(crate) fn set_projection(&mut self, projection: Option<String>) {
        if let Some(text) = &mut self.confirmed_config {
            text.projection = projection;
        }
    }
}

#[must_use]
pub fn injected_route(yaml: &serde_yaml::Value) -> DiagnosticRoute {
    route_with_base(yaml, serde_yaml::to_string(yaml).ok().as_deref())
}

pub(crate) fn route_with_base(yaml: &serde_yaml::Value, base: Option<&str>) -> DiagnosticRoute {
    route_with_accepted(yaml, base.map(crate::kernel::state::AcceptedText::new))
}

pub(crate) fn route_with_accepted(
    yaml: &serde_yaml::Value,
    mut confirmed_config: Option<crate::kernel::state::AcceptedText>,
) -> DiagnosticRoute {
    let root = untagged_root(yaml);
    let listener = injected_listener(root);
    if let (Some(text), Some(route)) = (&mut confirmed_config, &listener) {
        let (username, password) = listener_credentials();
        text.speed = Some(std::sync::Arc::new(
            zephyr_kernel::managed::SpeedTest {
                owner: owner_token(),
                username,
                password,
                port: route.port,
            }
            .into(),
        ));
    }
    DiagnosticRoute {
        listener,
        group_owned: app_owned(root.get("proxy-groups"), SPEED_TEST_GROUP) == Some(true),
        confirmed_config,
        dns: crate::kernel::state::EffectiveDns::read(root, false),
        revision: None,
        report: zephyr_kernel::RenderReport::default(),
    }
}

fn untagged_root(yaml: &serde_yaml::Value) -> &serde_yaml::Value {
    let mut root = yaml;
    while let serde_yaml::Value::Tagged(tagged) = root {
        root = &tagged.value;
    }
    root
}

/// The listener [`inject`] added to `yaml`, if it has one. A profile's own
/// group or listener under the reserved names is never taken for it.
#[must_use]
pub fn injected_listener(yaml: &serde_yaml::Value) -> Option<Listener> {
    let root = untagged_root(yaml);
    if app_owned(root.get("proxy-groups"), SPEED_TEST_GROUP) != Some(true)
        || app_owned(root.get("listeners"), SPEED_TEST_LISTENER) != Some(true)
    {
        return None;
    }
    let l =
        root.get("listeners")?.as_sequence()?.iter().find(|l| {
            l.get("name").and_then(serde_yaml::Value::as_str) == Some(SPEED_TEST_LISTENER)
        })?;
    let port = l
        .get("port")?
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p != 0)?;
    let auth = l
        .get("users")
        .and_then(serde_yaml::Value::as_sequence)
        .and_then(|u| u.first())
        .and_then(|u| {
            let s = |k: &str| {
                u.get(k)
                    .and_then(serde_yaml::Value::as_str)
                    .map(str::to_owned)
            };
            Some((s("username")?, s("password")?))
        });
    Some(Listener { port, auth })
}

/// Port of the listener [`inject`] added to `yaml`, if it has one.
#[must_use]
pub fn injected_port(yaml: &serde_yaml::Value) -> Option<u16> {
    injected_listener(yaml).map(|l| l.port)
}

/// Last confirmed bound port, independent of a candidate written to disk.
#[must_use]
pub fn held_port(app: &tauri::AppHandle) -> Option<u16> {
    recorded_listener(app).map(|listener| listener.port)
}

/// Parse ownership and listener from the same candidate before its reload.
#[must_use]
pub fn route_from_config(config: &str) -> DiagnosticRoute {
    serde_yaml::from_str(config)
        .map(|yaml| route_with_base(&yaml, Some(config)))
        .unwrap_or_default()
}

/// Refuse settings candidates that reuse the diagnostic listener's port.
#[cfg(test)]
pub(crate) fn validate_diagnostic_ports(config: &str) -> Result<(), String> {
    validate_diagnostic_ports_with_held(config, None)
}

pub(crate) fn validate_diagnostic_ports_with_held(
    config: &str,
    held_port: Option<u16>,
) -> Result<(), String> {
    let mut yaml: serde_yaml::Value = serde_yaml::from_str(config)
        .map_err(|error| format!("Failed to parse runtime ports: {error}"))?;
    // Startup declines injection for unsupported merge shapes. Such profiles
    // have no private diagnostic socket whose ports need protecting. Do not
    // turn that optional feature into a failure for unrelated settings saves.
    let owns_listener = yaml
        .as_mapping()
        .and_then(|map| zephyr_core::config::sanitizer::merged_mapping_get(map, "listeners", 0))
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|entries| entries.iter().any(has_credentials));
    if let Err(error) = resolve_diagnostic_merges(&mut yaml, 0) {
        return if owns_listener || held_port.is_some() {
            Err(format!("Invalid runtime port merge: {error}"))
        } else {
            Ok(())
        };
    }
    let root = untagged_root(&yaml);
    if app_owned(root.get("listeners"), SPEED_TEST_LISTENER) == Some(true)
        && app_owned(root.get("proxy-groups"), SPEED_TEST_GROUP) != Some(true)
    {
        return Err("Diagnostic listener requires its app-owned selector".to_owned());
    }
    let candidate_port = injected_listener(root).map(|listener| listener.port);
    for port in candidate_port.into_iter().chain(held_port) {
        if conflicts_with_proxy_port(root, port) {
            return Err(format!(
                "Proxy port conflicts with diagnostic listener port {port}; choose another port",
            ));
        }
    }
    Ok(())
}

/// Confirm a local mixed listener without sending any request off-machine.
/// Completing SOCKS negotiation confirms the port accepts the configured
/// credentials. It is a protocol check, not authentication of a hostile local
/// process. No CONNECT request (and therefore no destination) is sent.
fn listener_bound(listener: &Listener) -> Option<()> {
    use std::io::{Read as _, Write as _};
    let (user, pass) = listener.auth.as_ref()?;
    let user_len = u8::try_from(user.len()).ok()?;
    let pass_len = u8::try_from(pass.len()).ok()?;
    let timeout = Duration::from_millis(500);
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], listener.port));
    let mut socket = std::net::TcpStream::connect_timeout(&address, timeout).ok()?;
    socket.set_read_timeout(Some(timeout)).ok()?;
    socket.set_write_timeout(Some(timeout)).ok()?;
    socket.write_all(&[5, 1, 2]).ok()?;
    let mut reply = [0; 2];
    socket.read_exact(&mut reply).ok()?;
    if reply != [5, 2] {
        return None;
    }
    let mut auth = vec![1, user_len];
    auth.extend_from_slice(user.as_bytes());
    auth.push(pass_len);
    auth.extend_from_slice(pass.as_bytes());
    socket.write_all(&auth).ok()?;
    socket.read_exact(&mut reply).ok()?;
    (reply == [1, 0]).then_some(())
}

/// Called off async workers after a successful start/reload. A 2xx reload is
/// not evidence that its listener bound successfully. Keep a previous bound
/// listener only when the candidate still owns the diagnostic route.
/// Returns whether the current instance accepted runtime-state publication.
#[must_use]
pub fn confirm_listener(
    app: &tauri::AppHandle,
    candidate: DiagnosticRoute,
    port: u16,
    secret: &str,
    instance: Option<Instant>,
) -> bool {
    use tauri::Manager as _;
    let state = app.state::<crate::core_manager::CoreState>();
    let previous = {
        let Ok(core) = state.0.lock() else {
            return false;
        };
        if instance.is_none()
            || core.last_port() != Some(port)
            || core.last_secret() != secret
            || core.started_at() != instance
        {
            return false;
        }
        core.speed_test_listener().cloned()
    };
    #[cfg(target_os = "linux")]
    if !crate::kernel::reload::confirm_device(&state, port, secret, instance, candidate.revision) {
        return false;
    }
    let group_owned = candidate.group_owned;
    let confirmed = candidate.listener.and_then(|listener| {
        for attempt in 0..3 {
            if listener_bound(&listener).is_some() {
                return Some(listener);
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        previous.filter(|old| old != &listener && listener_bound(old).is_some())
    });
    if let Ok(mut core) = state.0.lock() {
        if core.last_port() == Some(port)
            && core.last_secret() == secret
            && core.started_at() == instance
            && core.accepts_revision(candidate.revision)
        {
            core.set_speed_test_listener(confirmed);
            core.set_speed_test_group_owned(Some(group_owned));
            core.record_applied(
                candidate.confirmed_config,
                candidate.revision,
                candidate.report,
                candidate.dns,
            );
            return !core.runtime_reload_unconfirmed();
        }
    };
    false
}

fn recorded_listener(app: &tauri::AppHandle) -> Option<Listener> {
    use tauri::Manager as _;
    let state = app.state::<crate::core_manager::CoreState>();
    let mut core = state.0.lock().ok()?;
    if crate::core_manager::core::core_process::read_exit(app, &mut core).ok()? {
        drop(core);
        speed_test_cancel(None);
        lookup_exit_ip_cancel();
        return None;
    }
    core.last_port()?;
    let listener = core.speed_test_listener().cloned();
    drop(core);
    listener
}

/// A proxy through `listener`, with its credentials.
fn listener_proxy(listener: &Listener) -> Result<reqwest::Proxy, String> {
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{}", listener.port))
        .map_err(|e| e.to_string())?;
    Ok(match &listener.auth {
        Some((user, pass)) => proxy.basic_auth(user, pass),
        None => proxy,
    })
}

/// The listener confirmed by the last successful start or reload. Polling
/// reads memory only; a rejected candidate on disk cannot change this value.
fn running_listener(app: &tauri::AppHandle) -> Option<Listener> {
    let generation = CANCEL_GEN.load(Ordering::SeqCst);
    if diagnostics_in_transition() {
        return None;
    }
    let listener = recorded_listener(app);
    if diagnostics_in_transition() || CANCEL_GEN.load(Ordering::SeqCst) != generation {
        return None;
    }
    listener
}

fn diagnostics_in_transition() -> bool {
    RELOADS.load(Ordering::SeqCst) != 0 || crate::prism::pipeline::core_start_in_progress()
}

/// Port of the speed-test listener, or `None` when the running config has none.
#[tauri::command]
#[must_use]
#[allow(clippy::needless_pass_by_value)] // Tauri hands commands the handle by value
pub fn speed_test_port(app: tauri::AppHandle) -> Option<u16> {
    running_listener(&app).map(|l| l.port)
}

/// Capture once before a run's latency precheck, and send with every download.
#[tauri::command]
#[must_use]
pub fn speed_test_generation() -> u64 {
    CANCEL_GEN.load(Ordering::SeqCst)
}

/// A UI admission read must also reject a generation held by a transition.
#[tauri::command]
pub fn speed_test_ready_generation() -> Result<u64, String> {
    if diagnostics_in_transition() {
        return Err("Core configuration is changing".to_owned());
    }
    let generation = CANCEL_GEN.load(Ordering::SeqCst);
    if diagnostics_in_transition() || CANCEL_GEN.load(Ordering::SeqCst) != generation {
        return Err("Core configuration is changing".to_owned());
    }
    Ok(generation)
}

/// Group ownership is independent of whether its listener bound successfully.
#[tauri::command]
#[must_use]
#[allow(clippy::needless_pass_by_value)]
pub fn speed_test_group_owned(app: tauri::AppHandle) -> Option<bool> {
    use tauri::Manager as _;
    let generation = CANCEL_GEN.load(Ordering::SeqCst);
    if diagnostics_in_transition() {
        return None;
    }
    let state = app.state::<crate::core_manager::CoreState>();
    let core = state.0.lock().ok()?;
    let owned = if core.last_port().is_some() {
        core.speed_test_group_owned()
    } else {
        Some(false)
    };
    drop(core);
    if diagnostics_in_transition() || CANCEL_GEN.load(Ordering::SeqCst) != generation {
        return None;
    }
    owned
}

/// Called inside the user's run-checked write. A user-defined namesake is
/// independent. Never allow ordinary commands to repurpose our private group.
pub(crate) fn check_user_selection(
    app: &tauri::AppHandle,
    group: &str,
    target: &str,
) -> Result<(), String> {
    use tauri::Manager as _;
    if group == SPEED_TEST_GROUP || target == SPEED_TEST_GROUP {
        let state = app.state::<crate::core_manager::CoreState>();
        let core = state.0.lock().map_err(|_lock| CORE_UNAVAILABLE)?;
        if core.speed_test_group_owned() != Some(false) {
            return Err("This selector is reserved for private requests".to_owned());
        }
    }
    Ok(())
}

/// Select only our confirmed diagnostic group, serialized with config reloads.
#[tauri::command]
pub async fn speed_test_select_node(
    app: tauri::AppHandle,
    name: String,
    generation: u64,
    run: Option<String>,
    unlock_generation: Option<u64>,
) -> Result<(), String> {
    validate_run_id(run.as_deref())?;
    if name.is_empty() || matches!(name.as_str(), "DIRECT" | "REJECT" | "PASS" | "COMPATIBLE") {
        return Err("no proxy leaf selected".to_owned());
    }
    tokio::task::spawn_blocking(move || {
        use tauri::Manager as _;
        let _selection = PRIVATE_ROUTE.try_write().map_err(|_busy| ROUTE_BUSY)?;
        // An unlock run's selection also stops for its Stop: one pressed while
        // this waits for the config lock ends the wait and never sends the PUT.
        let cancelled = || {
            diagnostics_in_transition()
                || CANCEL_GEN.load(Ordering::SeqCst) != generation
                || run_cancelled(run.as_deref())
                || unlock_generation.is_some_and(|g| UNLOCK_GEN.load(Ordering::SeqCst) != g)
        };
        // The lock is held from here through the PUT, so a config
        // replacement cannot redirect the write; while a writer holds it, the
        // wait is polled so a Stop or cancel ends it.
        let _config = loop {
            match crate::prism::pipeline::RUN_CONFIG_LOCK.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::WouldBlock) => {
                    if cancelled() {
                        return Err("diagnostic selection cancelled".to_owned());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(std::sync::TryLockError::Poisoned(error)) => {
                    return Err(format!("Run config lock poisoned: {error}"));
                }
            }
        };
        if cancelled() {
            return Err("diagnostic selection cancelled".to_owned());
        }
        let (port, secret) = {
            let state = app.state::<crate::core_manager::CoreState>();
            let core = state
                .0
                .lock()
                .map_err(|error| format!("core state unavailable: {error}"))?;
            if core.speed_test_group_owned() != Some(true) || core.speed_test_listener().is_none() {
                return Err("diagnostic route is not confirmed".to_owned());
            }
            (
                core.last_port().ok_or(CORE_STOPPED)?,
                core.last_secret().to_owned(),
            )
        };
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|error| error.to_string())?;
        // A stop/cancel can begin without the config lock. A replacement may
        // only publish after this lock is released, so this PUT cannot reach
        // a new user-owned namesake installed by an app reload.
        if cancelled() {
            return Err("diagnostic selection cancelled".to_owned());
        }
        let sent = ClashApi::new(port, &secret)
            .request_blocking(&client, &ClashRequest::select(SPEED_TEST_GROUP, &name))
            .send();
        let response = sent.map_err(|error| {
            if crate::config_manager::reload_may_still_land(&error) {
                // An unanswered selection may land after a later one. Suspend
                // the route until a confirmed reload/start establishes it again.
                let state = app.state::<crate::core_manager::CoreState>();
                let mut core = crate::backend_event::lock_best_effort(&state.0);
                core.set_speed_test_listener(None);
                drop(core);
                lookup_exit_ip_cancel();
                let previous_generation = CANCEL_GEN.fetch_add(1, Ordering::SeqCst);
                let _ = app.emit(
                    "diagnostics-invalidated",
                    serde_json::json!({
                        "rulesChanged": false,
                        "selectionsPreserved": true,
                        "previousGeneration": previous_generation,
                        "generation": previous_generation.wrapping_add(1),
                    }),
                );
            }
            error.without_url().to_string()
        })?;
        response
            .error_for_status()
            .map_err(|error| error.without_url().to_string())?;
        if cancelled() {
            return Err("diagnostic selection cancelled".to_owned());
        }
        Ok(())
    })
    .await
    .map_err(|error| format!("Diagnostic selection task failed: {error}"))?
}

/// Stop every download of run `run`, running now or started after this; with
/// no run, every download that is running now.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri hands commands their arguments by value
pub fn speed_test_cancel(run: Option<String>) {
    if validate_run_id(run.as_deref()).is_err() {
        return;
    }
    match run.filter(|r| !r.is_empty()) {
        Some(r) => {
            RUN_CANCELLATIONS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(r);
        }
        None => {
            CANCEL_GEN.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Whether run `run` was stopped (an empty or missing id never is).
fn run_cancelled(run: Option<&str>) -> bool {
    run.filter(|r| !r.is_empty()).is_some_and(|r| {
        RUN_CANCELLATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(r)
    })
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SpeedResult {
    pub bytes: u64,
    pub elapsed_ms: u64,
    /// Highest speed over any one second, bytes per second.
    pub peak_bps: u64,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress<'a> {
    id: &'a str,
    run: Option<&'a str>,
    bytes: u64,
    bps: u64,
}

pub(crate) fn checked_url(url: &str) -> Result<url::Url, String> {
    // This address is explicitly chosen by the user for measurement, including
    // private lab/LAN endpoints. Unlike imported remote-content URLs, it is
    // intentionally not restricted to public destinations; redirects stay
    // inside the selected proxy route and return no response content to the UI.
    let parsed = url::Url::parse(url.trim()).map_err(|e| format!("invalid url: {e}"))?;
    match parsed.scheme() {
        "http" | "https" if parsed.host_str().is_some() => Ok(parsed),
        _ => Err("only http and https addresses are supported".to_owned()),
    }
}

/// Bytes per second, rounded down; 0 for an empty span.
fn rate(bytes: u64, span: Duration) -> u64 {
    let micros = span.as_micros();
    if micros == 0 {
        return 0;
    }
    u64::try_from(u128::from(bytes) * 1_000_000 / micros).unwrap_or(u64::MAX)
}

/// Tracks one-second windows, interpolating cumulative samples at their edges.
#[derive(Debug, Default)]
pub struct PeakMeter {
    window: std::collections::VecDeque<(Duration, u64)>,
    total: u64,
    peak: u64,
}

impl PeakMeter {
    /// Record that `total` bytes had arrived `at` after the start.
    pub fn record(&mut self, at: Duration, total: u64) -> u64 {
        self.total = total;
        // The download's start (nothing yet) is the first window's start, so
        // bytes that arrive before the first full second still count.
        if self.window.is_empty() {
            self.window.push_back((Duration::ZERO, 0));
        }
        let second = Duration::from_secs(1);
        let previous = *self.window.back().unwrap_or(&(Duration::ZERO, 0));
        self.window.push_back((at, total));
        let cutoff = at.saturating_sub(second);
        // Every maximum in the piecewise-linear measurement has one edge at
        // a sample. Evaluate starts whose one-second endpoint just became
        // available before discarding samples older than the current window.
        let mut between_samples = 0;
        while let Some(&(start, bytes)) = self.window.front() {
            let end = start.saturating_add(second);
            if end > previous.0 && end <= at {
                between_samples = between_samples
                    .max(interpolate_bytes(previous, (at, total), end).saturating_sub(bytes));
            }
            if (start == Duration::ZERO && bytes == 0 && at < second)
                || self.window.get(1).is_none_or(|&(time, _)| time > cutoff)
            {
                break;
            }
            self.window.pop_front();
        }
        let before = *self.window.front().unwrap_or(&(at, total));
        let after = *self.window.get(1).unwrap_or(&(at, total));
        // A sub-second burst is not a full window. Short transfers still get
        // their average from `peak` once the download ends.
        let bps = if at >= second {
            total.saturating_sub(interpolate_bytes(before, after, cutoff))
        } else {
            0
        }
        .max(between_samples);
        self.peak = self.peak.max(bps);
        bps
    }

    /// Best one-second speed, or the average when the download was too short
    /// to fill a second.
    #[must_use]
    pub fn peak(&self, elapsed: Duration) -> u64 {
        if self.peak > 0 {
            self.peak
        } else {
            rate(self.total, elapsed)
        }
    }
}

fn interpolate_bytes(before: (Duration, u64), after: (Duration, u64), at: Duration) -> u64 {
    let span = after.0.saturating_sub(before.0).as_nanos();
    if span == 0 {
        return before.1;
    }
    let offset = at.saturating_sub(before.0).as_nanos().min(span);
    let delta = u128::from(after.1.saturating_sub(before.1)) * offset / span;
    before
        .1
        .saturating_add(u64::try_from(delta).unwrap_or(u64::MAX))
}

/// Resolves once [`speed_test_cancel`] has been called after `gen` was read,
/// or for run `run`.
async fn cancelled_since(gen: u64, run: Option<&str>) {
    while CANCEL_GEN.load(Ordering::SeqCst) == gen && !run_cancelled(run) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Download `url` through the speed-test listener for up to `max_secs` or
/// `max_bytes`, sending `speed-test-progress` events tagged with `id`.
#[tauri::command]
#[allow(clippy::too_many_arguments)] // IPC fields include the run's cancellation generation.
pub async fn speed_test_download(
    app: tauri::AppHandle,
    url: String,
    max_secs: u64,
    max_bytes: Option<u64>,
    id: String,
    run: Option<String>,
    generation: u64,
) -> Result<SpeedResult, String> {
    crate::kernel::prepared::native::startup::require_outbound(&app).await?;
    validate_run_id(run.as_deref())?;
    // A queued run keeps the generation captured before its first precheck.
    // Taking a fresh value here would revive it after a rejected reload.
    let gen = generation;
    if CANCEL_GEN.load(Ordering::SeqCst) != gen || run_cancelled(run.as_deref()) {
        return Ok(SpeedResult {
            bytes: 0,
            elapsed_ms: 0,
            peak_bps: 0,
            cancelled: true,
        });
    }
    let target = checked_url(&url)?;
    let _route = PRIVATE_ROUTE.try_read().map_err(|_busy| ROUTE_BUSY)?;
    let listener = running_listener(&app).ok_or("speed test is not available for this profile")?;
    let secs = max_secs.clamp(1, MAX_SECS);
    let byte_cap = max_bytes.unwrap_or(MAX_BYTES_CAP).min(MAX_BYTES_CAP);

    let proxy = listener_proxy(&listener)?;
    // Bytes as they cross the network: a compressed answer must not count
    // as its expanded size.
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .connect_timeout(Duration::from_secs(8))
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .build()
        .map_err(|e| e.to_string())?;
    let deadline = Duration::from_secs(secs);
    let start = Instant::now();
    let stopped = |start: Instant| SpeedResult {
        bytes: 0,
        elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        peak_bps: 0,
        cancelled: true,
    };
    // Stopped before this call arrived: send nothing.
    if CANCEL_GEN.load(Ordering::SeqCst) != gen || run_cancelled(run.as_deref()) {
        return Ok(stopped(start));
    }
    // A named direct adapter is not a proxy leaf. Check the actual selected
    // adapter just as exit-IP lookup does before sending diagnostic traffic.
    tokio::select! {
        biased;
        () = cancelled_since(gen, run.as_deref()) => return Ok(stopped(start)),
        result = tokio::time::timeout(deadline, confirm_proxy_leaf(&app, Some(&id), || {
            CANCEL_GEN.load(Ordering::SeqCst) != gen || run_cancelled(run.as_deref())
        })) => result.map_err(|elapsed| format!("timed out: {elapsed}"))??,
    }
    let remaining = deadline.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return Err("timed out before diagnostic download".to_owned());
    }
    let request = tokio::time::timeout(remaining, client.get(target).send());
    let resp = tokio::select! {
        biased;
        () = cancelled_since(gen, run.as_deref()) => return Ok(stopped(start)),
        r = request => r
            .map_err(|elapsed| format!("timed out: {elapsed}"))?
            .map_err(|e| e.without_url().to_string())?,
    };
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let mut stream = resp.bytes_stream();
    // The rate is timed from the answer's arrival: the wait for its headers
    // is the node's latency, and in a short download it would sink the rate.
    // The time limit still counts from the request.
    let body_start = Instant::now();
    let body_budget = deadline.saturating_sub(body_start.duration_since(start));
    let mut meter = PeakMeter::default();
    let mut bytes = 0u64;
    let mut last_emit = Duration::ZERO;
    let mut cancelled = false;
    loop {
        let left = deadline.saturating_sub(start.elapsed());
        if left.is_zero() || bytes >= byte_cap {
            break;
        }
        if CANCEL_GEN.load(Ordering::SeqCst) != gen || run_cancelled(run.as_deref()) {
            cancelled = true;
            break;
        }
        let next = tokio::time::timeout(left.min(Duration::from_millis(500)), stream.next()).await;
        if CANCEL_GEN.load(Ordering::SeqCst) != gen || run_cancelled(run.as_deref()) {
            cancelled = true;
            break;
        }
        if start.elapsed() >= deadline {
            break;
        }
        match next {
            Err(_) => {}
            Ok(None) => {
                meter.record(body_start.elapsed(), bytes);
                break;
            }
            // A transfer cut off midway is a failed test, never a result to rank.
            Ok(Some(Err(e))) => return Err(e.without_url().to_string()),
            // Cap the measured body bytes. Protocol overhead and bytes already
            // buffered by the transport can make actual network traffic larger.
            Ok(Some(Ok(chunk))) => bytes += (chunk.len() as u64).min(byte_cap - bytes),
        }
        let at = body_start.elapsed();
        let bps = meter.record(at, bytes);
        if at.saturating_sub(last_emit) >= Duration::from_millis(500) {
            last_emit = at;
            let _ = app.emit(
                PROGRESS_EVENT,
                Progress {
                    id: &id,
                    run: run.as_deref(),
                    bytes,
                    bps,
                },
            );
        }
    }
    let elapsed = start.elapsed();
    let body_elapsed = body_start.elapsed().min(body_budget);
    meter.record(body_elapsed, bytes);
    cancelled |= CANCEL_GEN.load(Ordering::SeqCst) != gen || run_cancelled(run.as_deref());
    if !cancelled && byte_cap > 0 && bytes == 0 {
        return Err("Diagnostic download received no body data".to_owned());
    }
    Ok(SpeedResult {
        bytes,
        elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        peak_bps: meter.peak(body_elapsed),
        cancelled,
    })
}

/// What sites see for traffic through the proxy. `ip` and `country` are
/// always set; the rest come from ip-info.com, or in part from Cloudflare's
/// speed-test metadata and its trace, and every one of them may be missing.
/// Kept in memory by the frontend only.
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct ExitIp {
    pub ip: String,
    /// ISO 3166 country code, upper case; empty when unknown.
    pub country: String,
    /// "ip-info.com" or "cloudflare" (its metadata or its trace).
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continent_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_eu: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub district: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asn: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_type: Option<String>,
    /// "hosting", "residential", ... (a classification, not VPN detection).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_anycast: Option<bool>,
    /// The Cloudflare data centre the exit reached (IATA code, upper case):
    /// roughly where the exit sits on the network. Cloudflare sources only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colo: Option<String>,
    /// That data centre's city, from the metadata only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub colo_city: Option<String>,
    /// Whether the exit is Cloudflare WARP: "off", "on" or "plus" (WARP+).
    /// From the trace only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warp: Option<String>,
    /// Whether the exit goes through Cloudflare Gateway (Zero Trust): "off"
    /// or "on". From the trace only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
}

/// A Cloudflare data-centre code: three ASCII letters, upper case.
fn colo_code(raw: &str) -> Option<String> {
    let code = raw.trim();
    (code.len() == 3 && code.chars().all(|c| c.is_ascii_alphabetic()))
        .then(|| code.to_ascii_uppercase())
}

/// One of `allowed`, lower case, or None for anything else.
fn trace_flag(raw: &str, allowed: &[&str]) -> Option<String> {
    let value = raw.trim().to_ascii_lowercase();
    allowed.contains(&value.as_str()).then_some(value)
}

/// A two-letter country code, upper case; empty for anything else.
fn country_code(raw: &str) -> String {
    let code = raw.trim();
    if code.len() == 2
        && code.chars().all(|c| c.is_ascii_alphabetic())
        && !code.eq_ignore_ascii_case("XX")
    {
        code.to_ascii_uppercase()
    } else {
        String::new()
    }
}

/// Parse Cloudflare's `/cdn-cgi/trace` body: the address, country, data
/// centre and WARP / Gateway state. The rest of it (user agent, TLS and HTTP
/// versions, key exchange, timestamps, internal flags) describes Zephyr's own
/// request, the same through every node, and is left out.
#[must_use]
pub fn parse_trace(body: &str) -> Option<ExitIp> {
    let mut out = ExitIp::default();
    for line in body.lines() {
        if let Some(ip) = line.strip_prefix("ip=") {
            ip.trim().clone_into(&mut out.ip);
        } else if let Some(loc) = line.strip_prefix("loc=") {
            out.country = country_code(loc);
        } else if let Some(colo) = line.strip_prefix("colo=") {
            out.colo = colo_code(colo);
        } else if let Some(warp) = line.strip_prefix("warp=") {
            out.warp = trace_flag(warp, &["off", "on", "plus"]);
        } else if let Some(gateway) = line.strip_prefix("gateway=") {
            out.gateway = trace_flag(gateway, &["off", "on"]);
        }
    }
    "cloudflare".clone_into(&mut out.source);
    out.ip.parse::<std::net::IpAddr>().ok().map(|_| out)
}

/// Parse the body of Cloudflare's speed-test metadata
/// (`speed.cloudflare.com/meta`): the address, country, region, city,
/// postal code, coordinates (as strings), AS and the Cloudflare data centre
/// the exit reached. Every field but the address may be missing.
#[must_use]
pub fn parse_cf_meta(body: &str) -> Option<ExitIp> {
    use serde_json::Value;
    let v: Value = serde_json::from_str(body).ok()?;
    let obj = v.as_object()?;
    let text = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let coord = |k: &str, limit: f64| {
        let n = match obj.get(k)? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
        }?;
        (n.is_finite() && n.abs() <= limit).then_some(n)
    };
    let ip = text("clientIp")?;
    ip.parse::<std::net::IpAddr>().ok()?;
    let asn = obj
        .get("asn")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0);
    let colo_obj = obj.get("colo").and_then(Value::as_object);
    let colo = colo_obj
        .and_then(|c| c.get("iata"))
        .and_then(Value::as_str)
        .and_then(colo_code);
    // The city names that data centre: without a valid code it would be
    // paired with whatever code the trace supplies.
    let colo_city = colo_obj
        .filter(|_| colo.is_some())
        .and_then(|c| c.get("city"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(ExitIp {
        ip,
        country: text("country")
            .as_deref()
            .map(country_code)
            .unwrap_or_default(),
        source: "cloudflare".to_owned(),
        region: text("region"),
        city: text("city"),
        postal: text("postalCode"),
        latitude: coord("latitude", 90.0),
        longitude: coord("longitude", 180.0),
        asn,
        as_name: text("asOrganization"),
        colo,
        colo_city,
        ..ExitIp::default()
    })
}

/// Parse ip-info.com's `/json` body. Every field may be null or missing.
#[must_use]
pub fn parse_ip_info(body: &str) -> Option<ExitIp> {
    use serde_json::Value;
    let v: Value = serde_json::from_str(body).ok()?;
    let obj = v.as_object()?;
    let text = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let num = |k: &str| match obj.get(k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    };
    let flag = |k: &str| obj.get(k).and_then(Value::as_bool);
    let ip = text("ip")?;
    ip.parse::<std::net::IpAddr>().ok()?;
    let asn = match obj.get("asn") {
        Some(Value::Number(n)) => n.as_u64().and_then(|v| u32::try_from(v).ok()),
        Some(Value::String(s)) => s
            .trim()
            .trim_start_matches(['A', 'S', 'a', 's'])
            .parse()
            .ok(),
        _ => None,
    };
    Some(ExitIp {
        ip,
        country: text("country")
            .as_deref()
            .map(country_code)
            .unwrap_or_default(),
        source: "ip-info.com".to_owned(),
        country_name: text("country_name"),
        continent_name: text("continent_name"),
        is_eu: flag("is_eu"),
        region: text("region"),
        region_code: text("region_code"),
        city: text("city"),
        district: text("district"),
        postal: text("postal"),
        latitude: num("latitude"),
        longitude: num("longitude"),
        timezone: text("timezone"),
        asn,
        as_name: text("as_name"),
        isp: text("isp")
            .or_else(|| text("org"))
            .or_else(|| text("as_name")),
        org: text("org"),
        connection_type: text("connection_type"),
        user_type: text("user_type"),
        is_anycast: flag("is_anycast"),
        ..ExitIp::default()
    })
}

/// Cloudflare's metadata answer completed from its trace: the WARP and
/// Gateway state only the trace gives, and the data centre and country when
/// the metadata lacked them. Only when both saw the same exit address; a
/// trace from another address (IPv4 against IPv6, say) or none at all leaves
/// `meta` as it was.
#[must_use]
pub fn with_trace_extras(mut meta: ExitIp, trace: Option<ExitIp>) -> ExitIp {
    let same_exit = |t: &ExitIp| {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().ok();
        ip(&t.ip).is_some() && ip(&t.ip) == ip(&meta.ip)
    };
    if let Some(seen) = trace.filter(same_exit) {
        meta.warp = seen.warp;
        meta.gateway = seen.gateway;
        if meta.colo.is_none() {
            meta.colo = seen.colo;
        }
        if meta.country.is_empty() {
            meta.country = seen.country;
        }
    }
    meta
}

/// Whether a failed ip-info.com request is worth another try: a connection
/// failure (`None`) or a 503/504. Any other answer, a 4xx above all, is not.
const fn worth_retrying(status: Option<u16>) -> bool {
    matches!(status, None | Some(503 | 504))
}

/// The diagnostic route changed (the core restarted or reloaded, the
/// listener or selection was reset, the window is torn down): every exit-IP
/// lookup and every unlock check in flight is stopped, and no retry or
/// fallback request is sent after.
pub fn lookup_exit_ip_cancel() {
    cancel_lookups_only();
    ROUTE_GEN.fetch_add(1, Ordering::SeqCst);
    ROUTE_CHANGED.notify_waiters();
}

/// Stop the exit-IP lookups running now, and nothing else.
fn cancel_lookups_only() {
    LOOKUP_GEN.fetch_add(1, Ordering::SeqCst);
    LOOKUP_CANCELLED.notify_waiters();
}

/// Commands the frontend calls by these names.
pub mod commands {
    /// Stop every exit-IP lookup that is running now (the user turned the
    /// setting off, or the frontend reset its exit address). Unlock checks
    /// in flight are not touched: the diagnostic route is unchanged.
    #[tauri::command]
    pub fn lookup_exit_ip_cancel() {
        super::cancel_lookups_only();
    }
}

/// Bumped with every route change ([`lookup_exit_ip_cancel`]), never by the
/// frontend's lookup-only cancel, so turning the exit-IP display off stops
/// exit-IP lookups without failing unlock checks that are in flight.
static ROUTE_GEN: AtomicU64 = AtomicU64::new(0);
static ROUTE_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn route_changed(gen: u64) -> bool {
    ROUTE_GEN.load(Ordering::SeqCst) != gen
}

/// Resolves once the route the unlock check started on changed.
async fn route_changed_wait(gen: u64) {
    loop {
        let notified = ROUTE_CHANGED.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if route_changed(gen) {
            return;
        }
        notified.await;
    }
}

/// Full config reloads can reset the hidden selection. Invalidate before the
/// PUT and refuse new diagnostics until the response and binding confirmation.
pub(crate) struct ReloadGuard {
    previous_generation: u64,
    exclusive: bool,
    active: bool,
}

impl ReloadGuard {
    pub(crate) fn acquire() -> Self {
        let exclusive = RELOADS.fetch_add(1, Ordering::SeqCst) == 0;
        lookup_exit_ip_cancel();
        let previous_generation = CANCEL_GEN.fetch_add(1, Ordering::SeqCst);
        Self {
            previous_generation,
            exclusive,
            active: true,
        }
    }

    pub(crate) fn finish_preserving(mut self) -> Option<(u64, u64)> {
        lookup_exit_ip_cancel();
        let before_finish = CANCEL_GEN.fetch_add(1, Ordering::SeqCst);
        let exclusive_finish = RELOADS.fetch_sub(1, Ordering::SeqCst) == 1;
        let generation_after_finish = CANCEL_GEN.load(Ordering::SeqCst);
        self.active = false;
        (self.exclusive
            && exclusive_finish
            && before_finish == self.previous_generation.wrapping_add(1)
            && generation_after_finish == before_finish.wrapping_add(1))
        .then_some((self.previous_generation, before_finish.wrapping_add(1)))
    }
}

impl Drop for ReloadGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // A proxy read may have started while this transition was active.
        // Invalidate it before the last nested guard makes ownership readable.
        lookup_exit_ip_cancel();
        speed_test_cancel(None);
        RELOADS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn lookup_cancelled(gen: u64) -> bool {
    LOOKUP_GEN.load(Ordering::SeqCst) != gen
}

/// One ip-info.com request through `client`: the answer, or whether its
/// failure is worth another try ([`worth_retrying`]).
async fn ip_info_once(client: &reqwest::Client) -> Result<ExitIp, bool> {
    match client.get("https://ip-info.com/json").send().await {
        Ok(resp) if resp.status().is_success() => read_capped(resp)
            .await
            .ok()
            .and_then(|b| parse_ip_info(&b))
            .ok_or(false),
        Ok(resp) => Err(worth_retrying(Some(resp.status().as_u16()))),
        Err(_) => Err(worth_retrying(None)),
    }
}

/// Cloudflare's speed-test metadata through `client`. The endpoint answers
/// 403 without the speed-test page as the referrer.
async fn cf_meta(client: &reqwest::Client) -> Option<ExitIp> {
    let resp = client
        .get("https://speed.cloudflare.com/meta")
        .header(reqwest::header::REFERER, "https://speed.cloudflare.com/")
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    parse_cf_meta(&read_capped(resp).await.ok()?)
}

/// Cloudflare's trace through `client`: the address, country, data centre
/// and WARP / Gateway state.
async fn cf_trace(client: &reqwest::Client) -> Option<ExitIp> {
    let body = fetch_text(client, "https://www.cloudflare.com/cdn-cgi/trace")
        .await
        .ok()?;
    parse_trace(&body)
}

/// `meta` completed from Cloudflare's trace ([`with_trace_extras`]), within
/// what is left of [`LOOKUP_DEADLINE`] for the lookup that began at
/// `started`, less a second. A selection check or trace that fails or runs
/// out of time keeps `meta` as it is; an error once the lookup started at
/// `gen` was cancelled or its route moved ([`route_moved_error`]).
async fn completed_from_trace(
    client: &reqwest::Client,
    app: &tauri::AppHandle,
    leaf: &str,
    gen: u64,
    meta: ExitIp,
    started: std::time::Instant,
) -> Result<ExitIp, String> {
    if lookup_cancelled(gen) {
        return Err("cancelled".to_owned());
    }
    // Leave a second of the deadline so a slow selection check or trace
    // cannot cost the metadata answer already in hand.
    let room = LOOKUP_DEADLINE
        .saturating_sub(started.elapsed())
        .saturating_sub(Duration::from_secs(1));
    let enrich = async {
        match confirm_selected_leaf(app, leaf, gen).await {
            Ok(()) => Ok(cf_trace(client).await),
            // The route moved: the metadata may describe another node.
            Err(error) if route_moved_error(&error) => Err(error),
            // A controller that cannot be reached only costs the extras.
            Err(_unreachable) => Ok(None),
        }
    };
    let trace = tokio::time::timeout(room, enrich)
        .await
        .unwrap_or(Ok(None))?;
    if lookup_cancelled(gen) {
        return Err("cancelled".to_owned());
    }
    Ok(with_trace_extras(meta, trace))
}

/// The exit address through `client`: ip-info.com first, then at once
/// Cloudflare's metadata, then its trace. A metadata answer is completed
/// from the trace ([`with_trace_extras`]), which alone tells WARP and Gateway,
/// within what is left of [`LOOKUP_DEADLINE`]; a trace that fails keeps the
/// metadata answer. A node whose proxy refuses
/// ip-info.com (a whitelisting HTTP proxy, say) but lets Cloudflare through
/// is answered right away instead of after ip-info.com's retries. Only when
/// every source failed and ip-info.com's failure looked transient is the
/// round tried again, up to three times (1 s, 2 s, 4 s apart), within
/// [`LOOKUP_DEADLINE`] in all. An error once the lookup started at `gen` was
/// cancelled.
async fn exit_ip_sources(
    client: &reqwest::Client,
    app: &tauri::AppHandle,
    leaf: &str,
    gen: u64,
) -> Result<Option<ExitIp>, String> {
    let started = std::time::Instant::now();
    for wait in [1, 2, 4, 0] {
        confirm_selected_leaf(app, leaf, gen).await?;
        let retry = match ip_info_once(client).await {
            Ok(found) => return Ok(Some(found)),
            Err(retry) => retry,
        };
        if lookup_cancelled(gen) {
            return Err("cancelled".to_owned());
        }
        confirm_selected_leaf(app, leaf, gen).await?;
        if let Some(found) = cf_meta(client).await {
            return completed_from_trace(client, app, leaf, gen, found, started)
                .await
                .map(Some);
        }
        if lookup_cancelled(gen) {
            return Err("cancelled".to_owned());
        }
        confirm_selected_leaf(app, leaf, gen).await?;
        if let Some(found) = cf_trace(client).await {
            return Ok(Some(found));
        }
        if lookup_cancelled(gen) {
            return Err("cancelled".to_owned());
        }
        if wait == 0 || !retry {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
    Ok(None)
}

/// The longest one exit-IP request may take.
const LOOKUP_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// The longest one exit-IP lookup may take, retries included. It holds the
/// hidden speed-test group the whole time, so a node whose requests all time
/// out must not keep a queued download test waiting through every round:
/// this leaves room for one full round (three requests) and part of the next.
const LOOKUP_DEADLINE: Duration = Duration::from_secs(30);
// Room for ip-info.com, Cloudflare's metadata and its trace all timing out,
// but well short of the four rounds a node that never answers would take.
const _: () = assert!(
    LOOKUP_DEADLINE.as_secs() > 3 * LOOKUP_REQUEST_TIMEOUT.as_secs()
        && LOOKUP_DEADLINE.as_secs() < 2 * 3 * LOOKUP_REQUEST_TIMEOUT.as_secs()
);

/// Largest exit-IP answer read: every service sends well under 2 KiB.
const MAX_LOOKUP_BODY: usize = 64 * 1024;

/// The body of `resp` as text, or an error once it passes [`MAX_LOOKUP_BODY`].
async fn read_capped(resp: reqwest::Response) -> Result<String, String> {
    read_body_up_to(resp, MAX_LOOKUP_BODY).await
}

async fn read_body_up_to(resp: reqwest::Response, limit: usize) -> Result<String, String> {
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(next) = stream.next().await {
        let chunk = next.map_err(|e| e.to_string())?;
        if body.len() + chunk.len() > limit {
            return Err("response too large".to_owned());
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|e| e.to_string())
}

/// GET `url` and return the body; any non-2xx status is an error.
async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.to_string())?;
    read_capped(resp).await
}

/// The address sites see for traffic through the local proxy on `port`:
/// ip-info.com first (location, network), then Cloudflare's speed-test
/// metadata (location, AS, data centre), then its trace (IP, country, data
/// centre, WARP and Gateway), for at most [`LOOKUP_DEADLINE`]. When the
/// metadata answers, the trace is still requested in the time left to add
/// WARP and Gateway (and a missing data centre or country) if it reports the
/// same address. Always through the proxy: with no port there is no
/// lookup, never a direct request that would show the real address.
#[tauri::command]
pub async fn lookup_exit_ip(
    app: tauri::AppHandle,
    port: u16,
    leaf: String,
    generation: u64,
) -> Result<ExitIp, String> {
    crate::kernel::prepared::native::startup::require_outbound(&app).await?;
    if port == 0 {
        return Err("no proxy port".to_owned());
    }
    let gen = LOOKUP_GEN.load(Ordering::SeqCst);
    if speed_test_ready_generation()? != generation {
        return Err("the diagnostic selection generation changed".to_owned());
    }
    // Only through the listener the caller pinned, as the core runs it now,
    // with its credentials: another port could be anything.
    let _route = PRIVATE_ROUTE.try_read().map_err(|_busy| ROUTE_BUSY)?;
    let listener = running_listener(&app)
        .filter(|l| l.port == port)
        .ok_or("the speed-test listener changed")?;
    let proxy = listener_proxy(&listener)?;
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(LOOKUP_REQUEST_TIMEOUT)
        .user_agent(concat!("Zephyr/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())?;
    let lookup = async {
        tokio::time::timeout(LOOKUP_DEADLINE, exit_ip_sources(&client, &app, &leaf, gen))
            .await
            .map_err(|_elapsed| "the lookup timed out".to_owned())??
            .ok_or_else(|| "no lookup service answered".to_owned())
    };
    // A cancel ends the request in flight (and its retry wait) too, so the
    // download queue behind it is not held until a timeout.
    tokio::select! {
        biased;
        () = lookup_cancelled_wait(gen) => Err("cancelled".to_owned()),
        r = lookup => r,
    }
}

/// The port survives a reload but the selector may reset. Check the requested
/// leaf against the authenticated controller after capturing the generation;
/// our own full reload invalidates it before changing any route. Arbitrary
/// concurrent controller writes from other programs are outside this guard.
async fn confirm_selected_leaf(app: &tauri::AppHandle, leaf: &str, gen: u64) -> Result<(), String> {
    confirm_proxy_leaf(app, Some(leaf), || lookup_cancelled(gen)).await
}

async fn confirm_proxy_leaf(
    app: &tauri::AppHandle,
    expected: Option<&str>,
    cancelled: impl Fn() -> bool + Send + Sync,
) -> Result<(), String> {
    use tauri::Manager as _;
    let expected_listener = running_listener(app).ok_or(CORE_UNAVAILABLE)?;
    let (port, secret) = {
        let state = app.state::<crate::core_manager::CoreState>();
        let core = state
            .0
            .lock()
            .map_err(|error| format!("core state unavailable: {error}"))?;
        let endpoint = (
            core.last_port().ok_or(CORE_STOPPED)?,
            core.last_secret().to_owned(),
        );
        drop(core);
        endpoint
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|error| error.to_string())?;
    if cancelled() {
        return Err("cancelled".to_owned());
    }
    let group = controller_proxy(&client, port, &secret, SPEED_TEST_GROUP, &cancelled).await?;
    let leaf = group
        .get("now")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or(NO_LEAF_SELECTED)?;
    if matches!(leaf, "DIRECT" | "REJECT" | "PASS" | "COMPATIBLE")
        || expected.is_some_and(|name| name != leaf)
        || !group
            .get("all")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|members| {
                members
                    .iter()
                    .filter(|member| member.as_str() == Some(leaf))
                    .count()
                    == 1
            })
    {
        return Err(SELECTION_CHANGED.to_owned());
    }
    if cancelled() {
        return Err("cancelled".to_owned());
    }
    let proxy = controller_proxy(&client, port, &secret, leaf, &cancelled).await?;
    if !is_proxy_leaf(&proxy) {
        return Err(NOT_A_LEAF.to_owned());
    }
    if cancelled() {
        return Err("cancelled".to_owned());
    }
    if running_listener(app).as_ref() != Some(&expected_listener) {
        return Err(LISTENER_CHANGED.to_owned());
    }
    // A route change while the listener was compared is not missed.
    if cancelled() {
        return Err("cancelled".to_owned());
    }
    Ok(())
}

fn is_proxy_leaf(proxy: &serde_json::Value) -> bool {
    let kind = proxy.get("type").and_then(serde_json::Value::as_str);
    proxy.get("all").is_none()
        && kind.is_some_and(|proxy_type| {
            !matches!(
                proxy_type.to_ascii_lowercase().as_str(),
                "direct" | "reject" | "rejectdrop" | "pass" | "compatible" | "dns"
            )
        })
}

async fn controller_proxy(
    client: &reqwest::Client,
    port: u16,
    secret: &str,
    name: &str,
    cancelled: &(impl Fn() -> bool + Sync),
) -> Result<serde_json::Value, String> {
    if crate::runtime_dns::controller_name_requires_collection(name) {
        let response = ClashApi::new(port, secret)
            .request(client, &ClashRequest::proxies())
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| error.without_url().to_string())?;
        let body = read_body_up_to(response, crate::core_manager::core::MAX_RESPONSE_SIZE).await?;
        let proxies: serde_json::Value = serde_json::from_str(&body)
            .map_err(|error| format!("invalid proxy response: {error}"))?;
        if let Some(proxy) = proxies.get("proxies").and_then(|map| map.get(name)) {
            return Ok(proxy.clone());
        }
        return controller_provider_leaf(client, port, secret, name, cancelled).await;
    }
    let response = ClashApi::new(port, secret)
        .request(client, &ClashRequest::proxy(name))
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if name != SPEED_TEST_GROUP && response.status() == reqwest::StatusCode::NOT_FOUND {
        return controller_provider_leaf(client, port, secret, name, cancelled).await;
    }
    let accepted = response
        .error_for_status()
        .map_err(|error| error.without_url().to_string())?;
    let body = read_body_up_to(accepted, crate::core_manager::core::MAX_RESPONSE_SIZE).await?;
    serde_json::from_str(&body).map_err(|error| format!("invalid proxy response: {error}"))
}

async fn controller_provider_leaf(
    client: &reqwest::Client,
    port: u16,
    secret: &str,
    name: &str,
    cancelled: &(impl Fn() -> bool + Sync),
) -> Result<serde_json::Value, String> {
    if cancelled() {
        return Err("cancelled".to_owned());
    }
    // Provider leaves are absent from /proxies/:name. Its collection exposes
    // exact names without path decoding and the same adapter type metadata.
    let providers = ClashApi::new(port, secret)
        .request(client, &ClashRequest::proxy_providers())
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|error| error.without_url().to_string())?;
    let body = read_body_up_to(providers, crate::core_manager::core::MAX_RESPONSE_SIZE).await?;
    let data: serde_json::Value = serde_json::from_str(&body)
        .map_err(|error| format!("invalid provider response: {error}"))?;
    provider_leaf(&data, name)
        .cloned()
        .ok_or_else(|| "the selected proxy changed".to_owned())
}

fn provider_leaf<'a>(data: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    let mut matching = data
        .get("providers")?
        .as_object()?
        .values()
        .filter_map(|provider| {
            provider
                .get("proxies")
                .and_then(serde_json::Value::as_array)
        })
        .flatten()
        .filter(|proxy| proxy.get("name").and_then(serde_json::Value::as_str) == Some(name));
    let found = matching.next()?;
    // The provider map does not expose the selected group's provider order.
    // A duplicate name cannot prove which endpoint this diagnostic would use.
    matching.next().is_none().then_some(found)
}

/// Resolves once the lookup started at `gen` was cancelled.
async fn lookup_cancelled_wait(gen: u64) {
    loop {
        let notified = LOOKUP_CANCELLED.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if lookup_cancelled(gen) {
            return;
        }
        notified.await;
    }
}

/// Bumped by [`unlock_check_cancel`]: the unlock checks in flight stop.
/// Separate from [`LOOKUP_GEN`], so stopping an unlock run never cancels an
/// exit-address lookup; an unlock run still stops when the diagnostic route
/// changes ([`ROUTE_GEN`]: core restart, reload, selection change).
static UNLOCK_GEN: AtomicU64 = AtomicU64::new(0);
static UNLOCK_CANCELLED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Stop the unlock checks running now (the user pressed Stop).
#[tauri::command]
pub fn unlock_check_cancel() {
    UNLOCK_GEN.fetch_add(1, Ordering::SeqCst);
    UNLOCK_CANCELLED.notify_waiters();
}

/// The current unlock-cancel generation: a run reads it once when it starts
/// and passes it to every `unlock_check`, so a Stop pressed before a check
/// reaches the backend still stops it.
#[tauri::command]
pub fn unlock_check_generation() -> u64 {
    UNLOCK_GEN.load(Ordering::SeqCst)
}

/// Resolves once the unlock checks started at `gen` were stopped.
async fn unlock_cancelled_wait(gen: u64) {
    loop {
        let notified = UNLOCK_CANCELLED.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if UNLOCK_GEN.load(Ordering::SeqCst) != gen {
            return;
        }
        notified.await;
    }
}

/// AI and streaming availability through the speed-test listener on `port`,
/// with `leaf` selected. Same guards as `lookup_exit_ip`: only the pinned
/// listener, the selection confirmed before and after. Stopped by
/// [`unlock_check_cancel`], and while in flight by a change of the
/// diagnostic route (a call that arrives after one is not: a core restart
/// or reload resets the run on the frontend instead). A lookup-only cancel
/// (the exit-IP display setting) does not touch it. Each check reads the service's own verdict; see
/// `zephyr-unlock`.
#[tauri::command]
pub async fn unlock_check(
    app: tauri::AppHandle,
    port: u16,
    leaf: String,
    generation: u64,
    only: Option<Vec<String>>,
    unlock_generation: Option<u64>,
) -> Result<Vec<zephyr_unlock::CheckResult>, String> {
    crate::kernel::prepared::native::startup::require_outbound(&app).await?;
    if port == 0 {
        return Err("no proxy port".to_owned());
    }
    let gen = ROUTE_GEN.load(Ordering::SeqCst);
    // The run's own generation when it gave one: a Stop since the run
    // started cancels this check even though it arrived after the Stop.
    // Without one, a Stop that came before this call cannot be seen.
    let unlock_gen = unlock_generation.ok_or("no unlock generation")?;
    if UNLOCK_GEN.load(Ordering::SeqCst) != unlock_gen {
        return Err("cancelled".to_owned());
    }
    // A route in transition (a reload under way) has moved as surely as one
    // whose generation changed: the run stops either way.
    if speed_test_ready_generation().ok() != Some(generation) {
        return Err(UNLOCK_ROUTE_MOVED.to_owned());
    }
    let _route = PRIVATE_ROUTE.try_read().map_err(|_busy| ROUTE_BUSY)?;
    let listener = running_listener(&app)
        .filter(|l| l.port == port)
        .ok_or(UNLOCK_ROUTE_MOVED)?;
    let proxy = listener_proxy(&listener)?;
    // Stop reaches every step, the controller confirmations included: a slow
    // controller must not keep the diagnostic group after Stop.
    unlock_step(gen, unlock_gen, confirm_unlock_leaf(&app, &leaf, gen)).await??;
    let probe = zephyr_unlock::Probe::new(|| reqwest::Client::builder().proxy(proxy.clone()))?;
    let ids = only.unwrap_or_default();
    let results = unlock_step(
        gen,
        unlock_gen,
        zephyr_unlock::run(&probe, &ids, Duration::from_secs(45)),
    )
    .await?;
    // A selection that moved during the run makes every result suspect.
    unlock_step(gen, unlock_gen, confirm_unlock_leaf(&app, &leaf, gen)).await??;
    Ok(results)
}

/// The selection check for an unlock run: stopped by a route change, not by
/// a lookup-only cancel.
/// A selection or listener that no longer matches the run, or a core that
/// is gone, is the route moving, so the run stops; a controller that cannot
/// be reached stays an ordinary failure. Exit-IP lookups keep their own
/// errors.
async fn confirm_unlock_leaf(app: &tauri::AppHandle, leaf: &str, gen: u64) -> Result<(), String> {
    confirm_proxy_leaf(app, Some(leaf), || route_changed(gen))
        .await
        .map_err(|error| {
            // Its only cancellation is the route moving (a Stop is answered
            // by `unlock_step`), so its `cancelled` is a moved route too.
            if route_moved_error(&error) {
                UNLOCK_ROUTE_MOVED.to_owned()
            } else {
                error
            }
        })
}

/// Whether a [`confirm_proxy_leaf`] error means the route moved (the
/// selection, the listener or the core changed, or a cancel), rather than
/// the controller failing to answer.
fn route_moved_error(error: &str) -> bool {
    [
        "cancelled",
        SELECTION_CHANGED,
        LISTENER_CHANGED,
        CORE_UNAVAILABLE,
        CORE_STOPPED,
        NO_LEAF_SELECTED,
        NOT_A_LEAF,
    ]
    .contains(&error)
}

/// `confirm_proxy_leaf`'s answer when the group no longer selects the leaf.
const SELECTION_CHANGED: &str = "the selected proxy changed";
/// `confirm_proxy_leaf`'s answer when the diagnostic group selects nothing.
const NO_LEAF_SELECTED: &str = "no proxy leaf selected";
/// `confirm_proxy_leaf`'s answer when the selected name no longer names a
/// proxy leaf (a provider refresh made it a group or a built-in).
const NOT_A_LEAF: &str = "the selected adapter is not a proxy leaf";
/// `confirm_proxy_leaf`'s answer when the diagnostic listener was replaced.
const LISTENER_CHANGED: &str = "the diagnostic core or listener changed";
/// `confirm_proxy_leaf`'s answer when no diagnostic core is running.
const CORE_UNAVAILABLE: &str = "diagnostic core is unavailable";
/// `confirm_proxy_leaf`'s answer when the core has stopped.
const CORE_STOPPED: &str = "core is stopped";

/// The error an unlock check returns when the route or the diagnostic
/// selection moved under it (a reload, even one the core rejected): not an
/// answer of the service, so the page stops the run instead of failing the
/// rest of its services. A Stop answers `cancelled`.
pub const UNLOCK_ROUTE_MOVED: &str = "route_moved";

/// `step`, unless the route changes or the unlock checks are stopped first.
async fn unlock_step<T>(
    gen: u64,
    unlock_gen: u64,
    step: impl std::future::Future<Output = T>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        () = route_changed_wait(gen) => Err(UNLOCK_ROUTE_MOVED.to_owned()),
        () = unlock_cancelled_wait(unlock_gen) => Err("cancelled".to_owned()),
        // A step that finished as the route moved or Stop landed answers as
        // they would have: route first, as the waiters are ordered.
        r = step => {
            if route_changed(gen) {
                Err(UNLOCK_ROUTE_MOVED.to_owned())
            } else if UNLOCK_GEN.load(Ordering::SeqCst) != unlock_gen {
                Err("cancelled".to_owned())
            } else {
                Ok(r)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(s: &str) -> serde_yaml::Value {
        serde_yaml::from_str(s).unwrap()
    }

    #[test]
    #[allow(clippy::panic)]
    fn scoped_running_port_restores_nested_and_unwinding_calls() {
        let before = RUNNING_PORT.with(std::cell::Cell::get);
        with_running_port(Some(4567), || {
            with_running_port(Some(4568), || {
                assert_eq!(RUNNING_PORT.with(std::cell::Cell::get), Some(4568));
            });
            assert_eq!(RUNNING_PORT.with(std::cell::Cell::get), Some(4567));
            let failed = std::panic::catch_unwind(|| {
                with_running_port(Some(4569), || panic!("scoped preparation failed"));
            });
            assert!(failed.is_err());
            assert_eq!(RUNNING_PORT.with(std::cell::Cell::get), Some(4567));
        });
        assert_eq!(RUNNING_PORT.with(std::cell::Cell::get), before);
    }

    #[test]
    fn diagnostic_port_conflicts_include_listener_ranges() {
        for ports in ["4566-4568", "4000/4566-4568", "4000,4567"] {
            let mut config = yaml(&format!(
                "listeners: [{{name: user, type: mixed, port: '{ports}'}}]"
            ));
            assert_eq!(inject(&mut config, 4567), None);
            assert!(config.get("proxy-groups").is_none());
        }
        let mut config = yaml("listeners: [{name: user, type: mixed, port: '4568-4569'}]");
        assert_eq!(inject(&mut config, 4567), Some(4567));
    }

    #[test]
    fn diagnostic_ports_reserve_tcp_tunnel_bindings() {
        for source in [
            "tunnels: [{network: [tcp, udp], address: '127.0.0.1:4567'}]",
            "tunnels: ['tcp/udp,0.0.0.0:4567,example.com:443,DIRECT']",
            "tunnels: ['tcp,[::]:4567,example.com:443']",
            "<<: {tunnels: [{network: [tcp], address: ':4567'}]}",
        ] {
            let yaml = serde_yaml::from_str(source).unwrap();
            assert!(conflicts_with_proxy_port(&yaml, 4567), "{source}");
            assert!(!conflicts_with_proxy_port(&yaml, 4568), "{source}");
        }
        for source in [
            "tunnels: [{network: [udp], address: '127.0.0.1:4567'}]",
            "tunnels: ['udp,0.0.0.0:4567,example.com:443']",
            "tunnels: ['tcp,192.0.2.1:4567,example.com:443']",
        ] {
            let yaml = serde_yaml::from_str(source).unwrap();
            assert!(!conflicts_with_proxy_port(&yaml, 4567), "{source}");
        }
    }

    #[test]
    fn tagged_listener_ports_conflict_with_diagnostic_ports() {
        let mut config = yaml("listeners: [{name: user, type: mixed, !custom port: 4567}]\n");
        let original = config.clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config, original);
        assert!(injected_route(&config).listener.is_none());
    }

    #[test]
    fn nested_merge_ports_and_reserved_names_use_first_source_precedence() {
        for source in [
            "<<: [{<<: {mixed-port: 4567}}, {mixed-port: 7890}]\n",
            "<<: [{<<: {proxies: [{name: ZEPHYR-SPEED-TEST, type: direct}]}}, {proxies: []}]\n",
        ] {
            let mut config = yaml(source);
            let original = config.clone();
            assert_eq!(inject(&mut config, 4567), None);
            assert_eq!(config, original);
        }
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        config["<<"] = yaml("[{<<: {mixed-port: 4567}}, {mixed-port: 7890}]");
        assert!(validate_diagnostic_ports(&serde_yaml::to_string(&config).unwrap()).is_err());
    }

    #[test]
    fn fresh_runtime_skips_a_cached_port_used_by_the_profile() {
        let mut old_config = yaml("mode: rule\n");
        with_running_port(Some(4567), || inject_for_runtime(&mut old_config));
        let mut next_config = yaml("mixed-port: 4567\n");
        inject_for_runtime(&mut next_config);
        assert_ne!(injected_port(&next_config), Some(4567));
        assert!(injected_port(&next_config).is_some());
        assert_eq!(
            next_config["mixed-port"],
            serde_yaml::Value::Number(4567.into())
        );
    }

    #[test]
    fn fresh_runtime_replaces_an_occupied_embedded_diagnostic_port() {
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let old_port = occupied.local_addr().unwrap().port();
        let mut config = yaml("mode: rule\n");
        inject(&mut config, old_port).unwrap();
        inject_for_runtime(&mut config);
        assert!(injected_port(&config).is_some());
        assert_ne!(injected_port(&config), Some(old_port));
    }

    #[test]
    fn runtime_injection_survives_managed_preparation() {
        use zephyr_kernel::{
            managed, BuildFeatures, BuildIdentity, Feature, KernelKind, KernelVersion, Platform,
        };
        let build = BuildFeatures {
            identity: BuildIdentity::new(
                KernelKind::SingBox,
                KernelVersion::parse_token("1.14.10").unwrap(),
                Platform::Linux,
                "a".repeat(64),
                "b".repeat(64),
            )
            .unwrap(),
            advertised: Some(vec![Feature::ClashApi]),
        };
        let host = managed::Host {
            profile_id: "speed",
            controller_port: 19090,
            secret: "abcdefghijklmnopqrstuvwxyz012345",
        };
        for nodes in [
            "[]",
            "[{name: E, type: http, server: 127.0.0.1, port: 11080}]",
        ] {
            let mut config = yaml(&format!("mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: {}\nproxies: {nodes}\nrules: ['MATCH,DIRECT']\n",host.secret));
            with_running_port(Some(4567), || inject_for_runtime(&mut config));
            let proof = managed_speed_test(&config).unwrap();
            let pending = managed::prepare(
                &serde_yaml::to_string(&config).unwrap(),
                &build,
                managed::Providers::default(),
                managed::NativeTrust::Unconfirmed,
                &host,
                Some(&proof),
                [0; 32],
            )
            .unwrap();
            let bound = pending.bind(std::collections::BTreeMap::new()).unwrap();
            bound.finish(&[]).unwrap();
        }
        let mut foreign =
            yaml("proxy-groups: [{name: ZEPHYR-SPEED-TEST, type: select, proxies: [DIRECT]}]");
        inject_for_runtime(&mut foreign);
        assert!(managed_speed_test(&foreign).is_none());
    }

    #[test]
    fn inject_appends_group_and_listener() {
        let mut v = yaml("proxies:\n  - {name: a, type: direct}\nproxy-groups:\n  - {name: P, type: select, proxies: [a]}\nlisteners:\n  - {name: mine, type: socks, port: 1080}\n");
        assert_eq!(inject(&mut v, 4567), Some(4567));
        let groups = v["proxy-groups"].as_sequence().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["name"], key("P"));
        let g = &groups[1];
        assert_eq!(g["name"], key(SPEED_TEST_GROUP));
        assert_eq!(g["hidden"], serde_yaml::Value::Bool(true));
        assert_eq!(g["include-all"], serde_yaml::Value::Bool(true));
        assert_eq!(g["exclude-type"], key("Direct|Compatible|Pass"));
        assert_eq!(
            g["proxies"],
            serde_yaml::Value::Sequence(vec![key("REJECT")])
        );
        assert_eq!(injected_port(&v), Some(4567));
        let ls = v["listeners"].as_sequence().unwrap();
        assert_eq!(ls.len(), 2);
        assert_eq!(ls[1]["port"], serde_yaml::Value::Number(4567.into()));
        assert_eq!(ls[1]["listen"], key("127.0.0.1"));
        assert_eq!(ls[1]["proxy"], key(SPEED_TEST_GROUP));
    }

    #[test]
    fn a_tagged_list_key_is_left_alone() {
        let mut v = yaml("!custom proxy-groups:\n  - {name: P, type: select, proxies: [DIRECT]}\n");
        assert_eq!(inject(&mut v, 4567), None);
        assert!(v.get("proxy-groups").is_none());
        let mut v = yaml("!custom listeners: []\n");
        assert_eq!(inject(&mut v, 4567), None);
        assert!(v.get("listeners").is_none());
    }

    #[test]
    fn only_the_injected_group_counts_as_ours() {
        let mut v = yaml("mode: rule\n");
        inject(&mut v, 1).unwrap();
        let ours = &v["proxy-groups"][0];
        assert!(is_injected_group(ours));
        let theirs = yaml("{name: ZEPHYR-SPEED-TEST, type: url-test, hidden: true, proxies: [a]}");
        assert!(!is_injected_group(&theirs));
        let lookalike = yaml("{name: ZEPHYR-SPEED-TEST, type: select, hidden: true, include-all: true, proxies: [DIRECT]}");
        assert!(!is_injected_group(&lookalike));
    }

    #[test]
    fn inject_creates_missing_lists() {
        let mut v = yaml("mode: rule\n");
        assert!(inject(&mut v, 1).is_some());
        assert_eq!(v["proxy-groups"].as_sequence().unwrap().len(), 1);
        assert_eq!(v["listeners"].as_sequence().unwrap().len(), 1);
    }

    #[test]
    fn reinjection_replaces_owned_direct_fallback_with_reject() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        config["proxy-groups"][0]["proxies"] = serde_yaml::Value::Sequence(vec![key("DIRECT")]);
        assert_eq!(inject(&mut config, 4567), Some(4567));
        assert_eq!(
            config["proxy-groups"][0]["proxies"],
            serde_yaml::Value::Sequence(vec![key("REJECT")])
        );
    }

    #[test]
    fn inject_leaves_conflicting_profiles_alone() {
        for src in [
            "proxy-groups:\n  - {name: ZEPHYR-SPEED-TEST, type: select, proxies: [DIRECT]}\n",
            "proxy-groups:\n  - {name: ZEPHYR-SPEED-TEST, type: select, hidden: true, include-all: true, proxies: [DIRECT]}\n",
            "proxies:\n  - {name: ZEPHYR-SPEED-TEST, type: direct}\n",
            "listeners:\n  - {name: zephyr-speed-test, type: mixed, port: 1}\n",
            "listeners: oops\n",
            "proxy-groups: {a: 1}\n",
        ] {
            let mut v = yaml(src);
            let before = v.clone();
            assert_eq!(inject(&mut v, 9), None, "{src}");
            assert_eq!(v, before, "{src}");
        }
    }

    #[test]
    fn inject_puts_back_the_half_a_script_dropped() {
        let mut full = yaml("proxies:\n  - {name: a, type: direct}\n");
        assert_eq!(inject(&mut full, 4567), Some(4567));
        // Idempotent: a second pass adds nothing.
        let again = full.clone();
        assert_eq!(inject(&mut full, 1111), Some(4567));
        assert_eq!(full, again);

        let mut no_listener = full.clone();
        no_listener["listeners"] = serde_yaml::Value::Sequence(Vec::new());
        assert_eq!(inject(&mut no_listener, 5000), Some(5000));
        assert_eq!(no_listener["proxy-groups"].as_sequence().unwrap().len(), 1);
        assert_eq!(no_listener["listeners"].as_sequence().unwrap().len(), 1);

        let mut no_group = full.clone();
        no_group["proxy-groups"] = serde_yaml::Value::Sequence(Vec::new());
        assert_eq!(inject(&mut no_group, 5000), Some(4567));
        assert_eq!(no_group["proxy-groups"].as_sequence().unwrap().len(), 1);
        assert_eq!(no_group["listeners"].as_sequence().unwrap().len(), 1);
    }

    #[test]
    fn injection_restores_the_owned_selector_after_broad_script_edits() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let group = config["proxy-groups"][0].clone();
        config["proxy-groups"][0]["filter"] = key("^A$");
        config["proxy-groups"][0]["exclude-filter"] = key("B");
        inject(&mut config, 4567).unwrap();
        assert_eq!(config["proxy-groups"][0], group);
    }

    #[test]
    fn injection_keeps_custom_listeners_when_their_port_conflicts() {
        let mut config =
            yaml("listeners:\n  - {name: mine, type: mixed, listen: 127.0.0.1, port: 4567}\n");
        let before = config.clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config, before);

        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        config["listeners"]
            .as_sequence_mut()
            .unwrap()
            .push(before["listeners"][0].clone());
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config["listeners"], before["listeners"]);
    }

    #[test]
    fn provider_leaf_validation_rejects_direct_routes_and_selectors() {
        let providers = serde_json::json!({"providers": {"subscription": {"proxies": [
            {"name": "node", "type": "Shadowsocks"},
            {"name": "direct-alias", "type": "Direct"}
        ]}}});
        assert!(is_proxy_leaf(provider_leaf(&providers, "node").unwrap()));
        assert!(!is_proxy_leaf(
            provider_leaf(&providers, "direct-alias").unwrap()
        ));
        assert!(!is_proxy_leaf(
            &serde_json::json!({"type": "Selector", "all": ["node"]})
        ));
        assert!(provider_leaf(&providers, "missing").is_none());
    }

    #[test]
    fn provider_leaf_rejects_ambiguous_names() {
        let providers = serde_json::json!({"providers": {
            "first": {"proxies": [{"name": "node", "type": "Shadowsocks"}]},
            "second": {"proxies": [{"name": "node", "type": "Direct"}]}
        }});
        assert!(provider_leaf(&providers, "node").is_none());
    }

    #[test]
    fn injected_listener_has_its_own_credentials() {
        let mut v = yaml("authentication: ['u:p']\n");
        inject(&mut v, 4567).unwrap();
        let users = v["listeners"][0]["users"].as_sequence().unwrap();
        assert_eq!(users.len(), 1);
        let (user, pass) = listener_credentials();
        assert_eq!(users[0]["username"], key(user));
        assert_eq!(users[0]["password"], key(pass));
        assert!(pass.len() >= 32);
        let found = injected_listener(&v).unwrap();
        assert_eq!(found.port, 4567);
        assert_eq!(found.auth, Some((user.to_owned(), pass.to_owned())));
    }

    #[test]
    fn a_profiles_own_group_is_not_taken_for_the_listener() {
        let v = yaml("proxy-groups:\n  - {name: ZEPHYR-SPEED-TEST, type: select, proxies: [DIRECT]}\nlisteners:\n  - {name: zephyr-speed-test, type: mixed, listen: 127.0.0.1, port: 7000, proxy: ZEPHYR-SPEED-TEST}\n");
        assert_eq!(injected_port(&v), None);
    }

    #[test]
    fn a_listener_without_credentials_is_never_ours() {
        let mut v = yaml("mode: rule\n");
        inject(&mut v, 4567).unwrap();
        v["listeners"][0]
            .as_mapping_mut()
            .unwrap()
            .remove(key("users"));
        assert_eq!(injected_port(&v), None);
        let before = v.clone();
        assert_eq!(inject(&mut v, 4567), None);
        assert_eq!(v, before);
    }

    #[test]
    fn a_listener_with_foreign_credentials_is_never_ours() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        config["listeners"][0]["users"][0]["password"] = key("someone-elses-password");
        assert_eq!(injected_listener(&config), None);
        let before = config.clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config, before);
        assert!(injected_route(&config).group_owned);
    }

    #[test]
    fn a_user_listener_on_the_candidate_port_keeps_only_referenced_groups() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        config["listeners"][0]
            .as_mapping_mut()
            .unwrap()
            .remove(key("users"));
        config["listeners"][0]["proxy"] = key("DIRECT");
        let user_listener = config["listeners"].clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config["listeners"], user_listener);
        assert!(config["proxy-groups"].as_sequence().unwrap().is_empty());
    }

    #[test]
    fn a_differently_named_user_listener_keeps_its_referenced_selector() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let user = yaml(
            "{name: custom-listener, type: mixed, listen: 127.0.0.1, port: 4567, proxy: ZEPHYR-SPEED-TEST}",
        );
        config["listeners"]
            .as_sequence_mut()
            .unwrap()
            .push(user.clone());
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config["listeners"], serde_yaml::Value::Sequence(vec![user]));
        assert!(injected_route(&config).group_owned);
        assert_eq!(injected_port(&config), None);
    }

    #[test]
    fn listener_confirmation_authenticates_without_connecting_to_a_destination() {
        use std::io::{Read as _, Write as _};
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let listener = Listener {
            port: server.local_addr().unwrap().port(),
            auth: Some(("u".to_owned(), "p".to_owned())),
        };
        let thread = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut greeting = [0; 3];
            socket.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 2]);
            socket.write_all(&[5, 2]).unwrap();
            let mut auth = [0; 5];
            socket.read_exact(&mut auth).unwrap();
            assert_eq!(auth, [1, 1, b'u', 1, b'p']);
            socket.write_all(&[1, 0]).unwrap();
            assert_eq!(socket.read(&mut [0; 1]).unwrap(), 0);
        });
        assert_eq!(listener_bound(&listener), Some(()));
        thread.join().unwrap();
    }

    #[test]
    fn a_provider_under_the_group_name_is_left_alone() {
        let mut v = yaml(
            "proxy-providers:\n  ZEPHYR-SPEED-TEST: {type: http, url: 'https://example.com/a'}\n",
        );
        let before = v.clone();
        assert_eq!(inject(&mut v, 4567), None);
        assert_eq!(v, before);
    }

    #[test]
    fn rebuild_for_running_core_keeps_its_port() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let mut v = yaml("mode: rule\n");
        with_running_port(Some(port), || inject_for_runtime(&mut v));
        assert_eq!(injected_port(&v), Some(port));
        v["listeners"][0]["port"] = serde_yaml::Value::Number(1234.into());
        with_running_port(Some(port), || inject_for_runtime(&mut v));
        assert_eq!(injected_port(&v), Some(port));
    }

    #[test]
    fn dns_tcp_listener_reserves_only_overlapping_diagnostic_ports() {
        for address in ["127.0.0.1:4567", "0.0.0.0:4567", "[::]:4567", ":4567"] {
            let mut config = yaml(&format!("dns: {{enable: true, listen: '{address}'}}\n"));
            assert_eq!(inject(&mut config, 4567), None);
        }
        for source in [
            "dns: {enable: false, listen: '127.0.0.1:4567'}\n",
            "dns: {enable: true, listen: '127.0.0.1:5353'}\n",
            "dns: {enable: true, listen: '192.0.2.1:4567'}\n",
        ] {
            let mut config = yaml(source);
            assert_eq!(inject(&mut config, 4567), Some(4567));
        }
    }

    #[test]
    fn tagged_top_level_proxies_reserve_the_diagnostic_group_name() {
        let mut config = yaml("!custom proxies: [{name: ZEPHYR-SPEED-TEST, type: direct}]\n");
        let original = config.clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config, original);
    }

    #[test]
    fn diagnostic_route_never_steals_a_configured_proxy_port() {
        for main_port in [
            "mixed-port",
            "port",
            "socks-port",
            "redir-port",
            "tproxy-port",
        ] {
            let mut config = yaml(&format!("{main_port}: 4567\n"));
            let before = config.clone();
            assert_eq!(inject(&mut config, 4567), None);
            assert_eq!(config, before);

            let mut config = yaml("mode: rule\n");
            inject(&mut config, 4567).unwrap();
            config[main_port] = serde_yaml::Value::Number(4567.into());
            assert_eq!(inject(&mut config, 9999), None);
            assert_eq!(injected_port(&config), None);
            assert_eq!(config[main_port].as_u64(), Some(4567));
        }
    }

    #[test]
    fn cancel_by_run_reaches_a_download_that_had_not_started() {
        speed_test_cancel(Some("run-test-1".to_owned()));
        assert!(run_cancelled(Some("run-test-1")));
        assert!(!run_cancelled(Some("run-test-2")));
        // Other core lifecycle tests can cancel all downloads concurrently;
        // the run-scoped history itself still leaves unrelated runs alone.
        speed_test_cancel(Some("run-test-3".to_owned()));
        assert!(run_cancelled(Some("run-test-1")));
        assert!(!run_cancelled(None));
        assert!(!run_cancelled(Some("")));
    }

    #[test]
    fn late_unknown_reload_does_not_mark_stopped_or_replacement_cores() {
        let mut core = crate::core_manager::core::CoreData::new();
        let old = Instant::now();
        reconcile_unknown_core(&mut core, true, Some(old));
        assert!(!core.runtime_reload_unconfirmed());
        core.set_last_port(Some(9090));
        core.set_started_at(Some(old + Duration::from_secs(1)));
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        reconcile_unknown_core(&mut core, true, Some(old));
        assert!(!core.runtime_reload_unconfirmed());
        assert_eq!(core.confirmed_runtime_config(), Some("mode: rule"));
        let current = core.started_at();
        reconcile_unknown_core(&mut core, true, current);
        assert!(core.runtime_reload_unconfirmed());
        assert!(core.confirmed_runtime_config().is_none());
    }

    #[test]
    fn oversized_run_ids_cannot_be_admitted_or_retained() {
        let oversized = "r".repeat(MAX_RUN_ID_BYTES + 1);
        assert!(validate_run_id(Some(&oversized)).is_err());
        speed_test_cancel(Some(oversized.clone()));
        assert!(!run_cancelled(Some(&oversized)));
        let largest = "r".repeat(MAX_RUN_ID_BYTES);
        assert!(validate_run_id(Some(&largest)).is_ok());
        speed_test_cancel(Some(largest.clone()));
        assert!(run_cancelled(Some(&largest)));
    }

    #[test]
    fn cancellation_survives_later_runs_before_an_old_call_arrives() {
        let delayed = "delayed-run-cancellation-test";
        speed_test_cancel(Some(delayed.to_owned()));
        for index in 0..64 {
            speed_test_cancel(Some(format!("later-cancellation-test-{index}")));
        }
        assert!(run_cancelled(Some(delayed)));
        assert!(!run_cancelled(Some("unrelated-not-cancelled-test")));
    }

    #[test]
    fn unknown_country_in_any_case_is_empty() {
        assert_eq!(country_code("xx"), "");
        assert_eq!(country_code("XX"), "");
        assert_eq!(country_code("jp"), "JP");
    }

    #[test]
    fn peak_meter_ignores_short_bursts_and_takes_best_second() {
        let mut m = PeakMeter::default();
        // 1 MB in the first 10 ms must not count as 100 MB/s.
        assert_eq!(m.record(Duration::from_millis(10), 1_000_000), 0);
        m.record(Duration::from_millis(1010), 2_000_000);
        m.record(Duration::from_millis(2010), 6_000_000);
        m.record(Duration::from_millis(3010), 7_000_000);
        let peak = m.peak(Duration::from_millis(3010));
        assert!((3_900_000..=4_000_000).contains(&peak), "{peak}");
    }

    #[test]
    fn peak_meter_handles_uneven_samples() {
        // Chunks every 600 ms at a steady 1 MB/s: the window must still span
        // a full second, so the peak is the speed, not the fallback average.
        let mut m = PeakMeter::default();
        let mut best = 0;
        for i in 1..=10u64 {
            best = best.max(m.record(Duration::from_millis(i * 600), i * 600_000));
        }
        assert!((990_000..=1_010_000).contains(&best), "{best}");
        assert_eq!(m.peak(Duration::from_millis(6000)), best);
    }

    #[test]
    fn peak_meter_does_not_dilute_an_uneven_window() {
        let mut meter = PeakMeter::default();
        meter.record(Duration::from_millis(600), 1);
        meter.record(Duration::from_millis(1200), 1);
        assert_eq!(
            meter.record(Duration::from_millis(1800), 12_000_001),
            12_000_000
        );
    }

    #[test]
    fn peak_meter_includes_windows_ending_between_samples() {
        let mut meter = PeakMeter::default();
        meter.record(Duration::from_millis(600), 0);
        meter.record(Duration::from_millis(1200), 6_000_000);
        meter.record(Duration::from_millis(1800), 9_000_000);
        assert_eq!(meter.peak(Duration::from_millis(1800)), 8_000_000);
    }

    #[test]
    fn final_body_sample_completes_the_first_peak_window() {
        let mut meter = PeakMeter::default();
        meter.record(Duration::from_millis(100), 10_000_000);
        meter.record(Duration::from_millis(600), 10_000_000);
        meter.record(Duration::from_millis(1100), 10_000_000);
        assert_eq!(meter.peak(Duration::from_millis(1100)), 10_000_000);
        let mut short = PeakMeter::default();
        short.record(Duration::from_millis(100), 500_000);
        short.record(Duration::from_millis(500), 500_000);
        assert_eq!(short.peak(Duration::from_millis(500)), 1_000_000);
    }

    #[test]
    fn inject_skips_a_config_with_a_top_level_merge_key() {
        let mut v: serde_yaml::Value =
            serde_yaml::from_str("base: &b\n  proxy-groups: []\n<<: *b\n").unwrap();
        assert_eq!(inject(&mut v, 17999), None);
    }

    #[test]
    fn injection_allows_unrelated_root_merge_settings() {
        let mut config = yaml("defaults: &d {log-level: warning}\n<<: *d\nmode: rule\n");
        assert_eq!(inject(&mut config, 4567), Some(4567));
    }

    #[test]
    fn injection_allows_nonconflicting_inherited_proxy_ports() {
        let mut config = yaml("<<: {mixed-port: 7890, socks-port: 7891}\nmode: rule\n");
        assert_eq!(inject(&mut config, 4567), Some(4567));
        assert!(config.get("mixed-port").is_none());
        assert_eq!(
            config["<<"]["mixed-port"],
            serde_yaml::Value::Number(7890.into())
        );
    }

    #[test]
    fn inherited_groups_without_a_selector_remove_only_the_owned_listener() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let custom = yaml("{name: custom, type: mixed, port: 7000, proxy: DIRECT}");
        config["listeners"]
            .as_sequence_mut()
            .unwrap()
            .push(custom.clone());
        config.as_mapping_mut().unwrap().remove(key("proxy-groups"));
        config["<<"] = yaml("proxy-groups: []\n");
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config["<<"], yaml("proxy-groups: []\n"));
        assert!(config.get("proxy-groups").is_none());
        assert_eq!(
            config["listeners"],
            serde_yaml::Value::Sequence(vec![custom])
        );
    }

    #[test]
    fn inherited_proxy_list_retires_a_modified_diagnostic_route() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        config["proxy-groups"][0]["proxies"] = serde_yaml::Value::Sequence(vec![key("DIRECT")]);
        let inherited = yaml("proxies: [{name: custom, type: direct}]\n");
        config["<<"] = inherited.clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config["<<"], inherited);
        assert!(injected_route(&config).listener.is_none());
    }

    #[test]
    fn inherited_listener_port_collision_retires_only_diagnostics() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let user = yaml("{name: mine, type: mixed, port: 7892, proxy: DIRECT}");
        config["listeners"]
            .as_sequence_mut()
            .unwrap()
            .push(user.clone());
        let entries = config
            .as_mapping_mut()
            .unwrap()
            .remove(key("listeners"))
            .unwrap();
        config["<<"] = yaml("{}");
        config["<<"]["listeners"] = entries;
        config["mixed-port"] = serde_yaml::Value::Number(4567.into());
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(
            config["<<"]["listeners"],
            serde_yaml::Value::Sequence(vec![user])
        );
    }

    #[test]
    fn renderer_config_omits_only_the_private_listener() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let user = serde_json::json!({
            "name": "mine", "users": [{"username": "user", "password": "own"}]
        });
        let mut response = serde_json::to_value(&config).unwrap();
        response["listeners"]
            .as_array_mut()
            .unwrap()
            .push(user.clone());
        remove_private_listeners_from_response(&mut response);
        assert_eq!(response["listeners"], serde_json::json!([user]));
        assert!(injected_listener(&config).is_some());
    }

    #[test]
    fn renderer_config_omits_renamed_diagnostics_with_credentials_in_any_position() {
        let (username, password) = listener_credentials();
        let user = serde_json::json!({"username": "user", "password": "own"});
        let mut response = serde_json::json!({
            "listeners": [
                {"name": "mine", "users": [user]},
                {"name": "renamed", "users": [
                    user, {"username": username, "password": password}
                ]}
            ],
            "<<": {"listeners": [
                {"name": "another-name", "users": [
                    {"username": username, "password": password}
                ]}
            ]}
        });
        remove_private_listeners_from_response(&mut response);
        assert_eq!(
            response["listeners"],
            serde_json::json!([
                {"name": "mine", "users": [user]}
            ])
        );
        assert_eq!(response["<<"]["listeners"], serde_json::json!([]));
    }

    #[test]
    fn renderer_config_omits_private_credentials_inherited_through_merges() {
        let (username, password) = listener_credentials();
        let user = serde_json::json!({
            "name": "mine", "<<": {"users": [{"username": "user", "password": "own"}]}
        });
        let mut response = serde_json::json!({
            "listeners": [
                user,
                {"name": "renamed", "<<": {"users": [
                    {"<<": {"username": username, "password": password}}
                ]}}
            ],
            "shadowed": {
                "username": "renamed", "<<": {"username": username, "password": password}
            }
        });
        remove_private_listeners_from_response(&mut response);
        assert_eq!(response["listeners"], serde_json::json!([user]));
        assert!(!response.to_string().contains(password));
    }

    #[test]
    fn tagged_route_keys_retire_only_the_owned_diagnostic_entries() {
        for field in ["proxy-groups", "listeners"] {
            let mut config = yaml("mode: rule\n");
            inject(&mut config, 4567).unwrap();
            let user = yaml("{name: mine, type: mixed, port: 7892, proxy: DIRECT}");
            config["listeners"]
                .as_sequence_mut()
                .unwrap()
                .push(user.clone());
            let map = config.as_mapping_mut().unwrap();
            let entries = map.remove(key(field)).unwrap();
            map.insert(yaml(&format!("!custom {field}")), entries);
            assert_eq!(inject(&mut config, 4567), None);
            let mut resolved = config.clone();
            resolve_diagnostic_merges(&mut resolved, 0).unwrap();
            let resolved_map = resolved.as_mapping().unwrap();
            let listeners =
                zephyr_core::config::sanitizer::merged_mapping_get(resolved_map, "listeners", 0)
                    .unwrap();
            assert_eq!(listeners, &serde_yaml::Value::Sequence(vec![user]));
            assert!(injected_route(&config).listener.is_none());
        }
    }

    #[test]
    fn inherited_listener_conflict_keeps_a_referenced_owned_group() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let inherited =
            yaml("{<<: {name: zephyr-speed-test}, type: mixed, port: 7000, proxy: DIRECT}");
        let referencing =
            yaml("{name: custom-listener, type: mixed, port: 7001, proxy: ZEPHYR-SPEED-TEST}");
        config["listeners"]
            .as_sequence_mut()
            .unwrap()
            .extend([inherited.clone(), referencing.clone()]);
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(
            config["listeners"],
            serde_yaml::Value::Sequence(vec![inherited, referencing])
        );
        assert!(injected_route(&config).group_owned);
        assert!(injected_port(&config).is_none());
    }

    #[test]
    fn inherited_reserved_names_are_preserved_without_injection() {
        for source in [
            "proxy-groups: [{<<: {name: ZEPHYR-SPEED-TEST, type: select, proxies: [DIRECT]}}]",
            "proxies: [{<<: {name: ZEPHYR-SPEED-TEST, type: direct}}]",
            "listeners: [{<<: {name: zephyr-speed-test, type: mixed, port: 1234}}]",
        ] {
            let mut config = yaml(source);
            let original = config.clone();
            assert_eq!(inject(&mut config, 4567), None);
            assert_eq!(config, original);
        }
    }

    #[test]
    fn copied_owned_entries_are_collapsed_and_controller_ports_are_reserved() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        for list in ["proxy-groups", "listeners"] {
            let duplicate = config[list][0].clone();
            config[list].as_sequence_mut().unwrap().push(duplicate);
        }
        assert_eq!(inject(&mut config, 9999), Some(4567));
        assert_eq!(config["proxy-groups"].as_sequence().unwrap().len(), 1);
        assert_eq!(config["listeners"].as_sequence().unwrap().len(), 1);
        config["external-controller"] = key("127.0.0.1:4567");
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config["external-controller"], key("127.0.0.1:4567"));
    }

    #[test]
    fn user_namesake_after_our_group_replaces_only_our_diagnostic_route() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let user = yaml("{name: ZEPHYR-SPEED-TEST, type: select, proxies: [DIRECT]}");
        config["proxy-groups"]
            .as_sequence_mut()
            .unwrap()
            .push(user.clone());
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(
            config["proxy-groups"],
            serde_yaml::Value::Sequence(vec![user])
        );
        assert!(config["listeners"].as_sequence().unwrap().is_empty());
    }

    #[test]
    fn tagged_user_names_reserve_the_diagnostic_group() {
        let mut config = yaml(
            "proxy-groups:\n  - !custom name: ZEPHYR-SPEED-TEST\n    type: select\n    proxies: [DIRECT]\n",
        );
        let original = config.clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config, original);
    }

    #[test]
    fn replacing_our_group_removes_its_leftover_listener() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let user = yaml("{name: ZEPHYR-SPEED-TEST, type: select, proxies: [DIRECT]}");
        config["proxy-groups"] = serde_yaml::Value::Sequence(vec![user.clone()]);
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(
            config["proxy-groups"],
            serde_yaml::Value::Sequence(vec![user])
        );
        assert!(config["listeners"].as_sequence().unwrap().is_empty());
    }

    #[test]
    fn tagged_root_retains_confirmable_diagnostic_route() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let tagged = format!("!custom\n{}", serde_yaml::to_string(&config).unwrap());
        let route = route_from_config(&tagged);
        assert!(route.group_owned);
        assert_eq!(route.listener.unwrap().port, 4567);
    }

    #[test]
    fn unsupported_merges_without_a_diagnostic_listener_do_not_block_saves() {
        let source = "<<: [42]\nipv6: true\n";
        assert!(validate_diagnostic_ports(source).is_ok());
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        config["<<"] = yaml("[42]");
        let error =
            validate_diagnostic_ports(&serde_yaml::to_string(&config).unwrap()).unwrap_err();
        assert!(error.starts_with("Invalid runtime port merge"));
    }

    #[test]
    fn runtime_port_edits_cannot_conflict_with_the_diagnostic_listener() {
        let mut config = yaml("mixed-port: 7890\n");
        inject(&mut config, 4567).unwrap();
        assert!(validate_diagnostic_ports(&serde_yaml::to_string(&config).unwrap()).is_ok());
        config["mixed-port"] = serde_yaml::Value::Number(4567.into());
        assert!(validate_diagnostic_ports(&serde_yaml::to_string(&config).unwrap()).is_err());
        config["mixed-port"] = key("4567");
        assert!(validate_diagnostic_ports(&serde_yaml::to_string(&config).unwrap()).is_err());
    }

    #[test]
    fn runtime_port_validation_protects_the_held_port_without_an_injected_listener() {
        for field in ["listeners", "!custom listeners"] {
            let occupied = format!("{field}: [{{name: user, type: mixed, port: 4567}}]\n");
            assert!(validate_diagnostic_ports_with_held(&occupied, Some(4567)).is_err());
            let free = format!("{field}: [{{name: user, type: mixed, port: 4568}}]\n");
            assert!(validate_diagnostic_ports_with_held(&free, Some(4567)).is_ok());
        }
        assert!(validate_diagnostic_ports_with_held(
            "dns: {enable: true, listen: '127.0.0.1:4567'}\n",
            Some(4567),
        )
        .is_err());
        assert!(validate_diagnostic_ports_with_held(
            "dns: {enable: true, listen: '127.0.0.1:4568'}\n",
            Some(4567),
        )
        .is_ok());
    }

    #[test]
    fn proxy_name_collision_retires_diagnostics_before_inherited_provider_return() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        config["proxies"] = yaml("[{name: ZEPHYR-SPEED-TEST, type: direct}]");
        config["<<"] = yaml("{proxy-providers: {remote: {type: file, path: nodes.yaml}}}");
        assert_eq!(inject(&mut config, 4567), None);
        assert!(!config["proxy-groups"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(is_injected_group));
        assert!(injected_listener(&config).is_none());
        assert_eq!(config["proxies"][0]["name"], "ZEPHYR-SPEED-TEST");
    }

    #[test]
    fn proxy_name_collision_removes_inherited_private_listener_only() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let mut listeners = config
            .as_mapping_mut()
            .unwrap()
            .remove(key("listeners"))
            .unwrap();
        listeners
            .as_sequence_mut()
            .unwrap()
            .push(yaml("{name: user-listener, type: mixed, port: 5678}"));
        config["<<"] = yaml("{}");
        config["<<"]["listeners"] = listeners;
        config["proxies"] = yaml("[{name: ZEPHYR-SPEED-TEST, type: direct}]");
        assert_eq!(inject(&mut config, 4567), None);
        let remaining = config["<<"]["listeners"].as_sequence().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0]["name"], "user-listener");
        assert_eq!(config["proxies"][0]["name"], "ZEPHYR-SPEED-TEST");
        assert!(injected_listener(&config).is_none());
    }

    #[test]
    fn tagged_reserved_provider_names_prevent_duplicate_diagnostic_groups() {
        for source in [
            "proxy-providers: {!custom ZEPHYR-SPEED-TEST: {type: file, path: nodes.yaml}}\n",
            "!custom proxy-providers: {ZEPHYR-SPEED-TEST: {type: file, path: nodes.yaml}}\n",
        ] {
            let mut config = yaml(source);
            let original = config.clone();
            assert_eq!(inject(&mut config, 4567), None);
            assert_eq!(config, original);
        }
    }

    #[test]
    fn merged_reserved_provider_prevents_diagnostic_injection() {
        let mut config =
            yaml("proxy-providers:\n  <<: {ZEPHYR-SPEED-TEST: {type: file, path: nodes.yaml}}\n");
        let original = config.clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config, original);
    }

    #[test]
    fn inherited_reserved_provider_removes_an_existing_diagnostic_route() {
        let mut config = yaml("mode: rule\n");
        inject(&mut config, 4567).unwrap();
        let inherited =
            yaml("proxy-providers: {ZEPHYR-SPEED-TEST: {type: file, path: nodes.yaml}}\n");
        config["<<"] = inherited.clone();
        assert_eq!(inject(&mut config, 4567), None);
        assert_eq!(config["<<"], inherited);
        assert!(config.get("proxy-providers").is_none());
        assert!(!injected_route(&config).group_owned);
        assert!(config["listeners"].as_sequence().unwrap().is_empty());
    }

    #[test]
    fn tagged_proxy_port_prevents_diagnostic_injection_and_settings_save() {
        let mut config = yaml("!custom mixed-port: 4567\n");
        assert_eq!(inject(&mut config, 4567), None);
        let mut runtime = yaml("mixed-port: 7890\n");
        inject(&mut runtime, 4567).unwrap();
        let tagged = serde_yaml::to_string(&runtime)
            .unwrap()
            .replace("mixed-port: 7890", "!custom mixed-port: 4567");
        assert!(validate_diagnostic_ports(&tagged).is_err());
    }

    #[test]
    fn peak_meter_keeps_bytes_arriving_at_the_origin() {
        let mut meter = PeakMeter::default();
        meter.record(Duration::ZERO, 8_000_000);
        meter.record(Duration::from_millis(1100), 8_000_000);
        assert_eq!(meter.peak(Duration::from_millis(1100)), 8_000_000);
    }

    #[test]
    fn peak_meter_counts_a_fast_first_second() {
        // 8 MB in the first 100 ms, then 1 MB/s: the first second is the peak.
        let mut m = PeakMeter::default();
        m.record(Duration::from_millis(100), 8_000_000);
        m.record(Duration::from_millis(600), 8_500_000);
        m.record(Duration::from_millis(1100), 9_000_000);
        m.record(Duration::from_millis(2100), 10_000_000);
        let peak = m.peak(Duration::from_millis(2100));
        assert_eq!(peak, 8_900_000);
    }

    #[test]
    fn peak_meter_falls_back_to_average() {
        let mut m = PeakMeter::default();
        m.record(Duration::from_millis(100), 500_000);
        assert_eq!(m.peak(Duration::from_millis(500)), 1_000_000);
    }

    #[test]
    fn trace_parsing() {
        let body = "fl=1\nh=www.cloudflare.com\nip=203.0.113.9\nts=1\nuag=Zephyr/1\nloc=jp\ncolo=nrt\ntls=TLSv1.3\nwarp=plus\ngateway=off\n";
        assert_eq!(
            parse_trace(body),
            Some(ExitIp {
                ip: "203.0.113.9".into(),
                country: "JP".into(),
                source: "cloudflare".into(),
                colo: Some("NRT".into()),
                warp: Some("plus".into()),
                gateway: Some("off".into()),
                ..ExitIp::default()
            })
        );
        let odd = parse_trace("ip=203.0.113.9\ncolo=NRT1\nwarp=maybe\ngateway=plus\n").unwrap();
        assert_eq!((odd.colo, odd.warp, odd.gateway), (None, None, None));
        assert_eq!(parse_trace("ip=2001:db8::1\nloc=XX\n").unwrap().country, "");
        assert_eq!(parse_trace("ip=not-an-ip\n"), None);
        assert_eq!(parse_trace(""), None);
    }

    #[test]
    fn meta_completed_from_trace() {
        let meta = ExitIp {
            ip: "2001:db8::1".into(),
            source: "cloudflare".into(),
            city: Some("Trabzon".into()),
            ..ExitIp::default()
        };
        let trace = ExitIp {
            ip: "2001:0db8:0000::1".into(),
            country: "TR".into(),
            source: "cloudflare".into(),
            colo: Some("IST".into()),
            warp: Some("on".into()),
            gateway: Some("off".into()),
            ..ExitIp::default()
        };
        let got = with_trace_extras(meta.clone(), Some(trace.clone()));
        assert_eq!(got.country, "TR");
        assert_eq!(got.city.as_deref(), Some("Trabzon"));
        assert_eq!(got.colo.as_deref(), Some("IST"));
        assert_eq!(got.warp.as_deref(), Some("on"));
        assert_eq!(got.gateway.as_deref(), Some("off"));
        // The metadata's own country and data centre win.
        let own = ExitIp {
            country: "DE".into(),
            colo: Some("FRA".into()),
            ..meta.clone()
        };
        let got = with_trace_extras(own, Some(trace.clone()));
        assert_eq!(
            (got.country.as_str(), got.colo.as_deref()),
            ("DE", Some("FRA"))
        );
        // Another exit address, or no trace: unchanged.
        let other = ExitIp {
            ip: "203.0.113.9".into(),
            ..trace
        };
        assert_eq!(with_trace_extras(meta.clone(), Some(other)), meta);
        assert_eq!(with_trace_extras(meta.clone(), None), meta);
    }

    #[test]
    fn route_moved_errors() {
        for moved in [
            "cancelled",
            SELECTION_CHANGED,
            LISTENER_CHANGED,
            CORE_UNAVAILABLE,
            CORE_STOPPED,
            NO_LEAF_SELECTED,
            NOT_A_LEAF,
        ] {
            assert!(route_moved_error(moved), "{moved}");
        }
        // A controller that does not answer keeps the metadata answer.
        assert!(!route_moved_error("error sending request"));
        assert!(!route_moved_error("invalid proxy response: EOF"));
    }

    #[test]
    fn cf_meta_parsing() {
        let body = r#"{"hostname":"speed.cloudflare.com","clientIp":"203.0.113.9","httpProtocol":"HTTP/1.1","asn":9121,"asOrganization":"ADSL Static Pool","country":"tr","city":"Trabzon","region":"Trabzon","postalCode":"61040","latitude":"40.9833","longitude":"39.6667","colo":{"iata":"IST","cca2":"TR","city":"Arnavutkoy"}}"#;
        assert_eq!(
            parse_cf_meta(body),
            Some(ExitIp {
                ip: "203.0.113.9".into(),
                country: "TR".into(),
                source: "cloudflare".into(),
                region: Some("Trabzon".into()),
                city: Some("Trabzon".into()),
                postal: Some("61040".into()),
                latitude: Some(40.9833),
                longitude: Some(39.6667),
                asn: Some(9121),
                as_name: Some("ADSL Static Pool".into()),
                colo: Some("IST".into()),
                colo_city: Some("Arnavutkoy".into()),
                ..ExitIp::default()
            })
        );
        // Only the address is required; junk in the rest is dropped.
        let sparse = parse_cf_meta(
            r#"{"clientIp":"2001:db8::1","country":"XX","latitude":"200","longitude":"x","asn":0,"city":" "}"#,
        )
        .unwrap();
        assert_eq!(sparse.country, "");
        assert_eq!(
            (sparse.latitude, sparse.longitude, sparse.asn, sparse.city),
            (None, None, None, None)
        );
        let odd = parse_cf_meta(r#"{"clientIp":"203.0.113.9","colo":{"iata":"IST1","city":" "}}"#)
            .unwrap();
        assert_eq!((odd.colo, odd.colo_city), (None, None));
        // A city without a valid code is dropped with it.
        let orphan = parse_cf_meta(
            r#"{"clientIp":"203.0.113.9","colo":{"iata":"I5T","city":"Arnavutkoy"}}"#,
        )
        .unwrap();
        assert_eq!((orphan.colo, orphan.colo_city), (None, None));
        assert_eq!(parse_cf_meta(r#"{"clientIp":"not-an-ip"}"#), None);
        assert_eq!(parse_cf_meta("<html>403 Forbidden</html>"), None);
        assert_eq!(parse_cf_meta(""), None);
    }

    #[test]
    fn ip_info_parsing() {
        let body = r#"{"ip":"203.0.113.9","city":"Osaka","region":"Osaka","country":"jp","country_name":"Japan","timezone":"Asia/Tokyo","asn":2516,"as_name":"KDDI","isp":"KDDI Corporation","org":"KDDI","connection_type":"Residential","user_type":"residential"}"#;
        let got = parse_ip_info(body).unwrap();
        assert_eq!(got.ip, "203.0.113.9");
        assert_eq!(got.country, "JP");
        assert_eq!(got.source, "ip-info.com");
        assert_eq!(got.city.as_deref(), Some("Osaka"));
        assert_eq!(got.isp.as_deref(), Some("KDDI Corporation"));
        assert_eq!(got.asn, Some(2516));
        assert_eq!(got.user_type.as_deref(), Some("residential"));
        assert_eq!(got.latitude, None);
    }

    #[test]
    fn ip_info_every_field() {
        let body = r#"{"ip":"3.5.140.2","city":"Seattle","district":"Downtown","region":"Washington","region_code":"WA","region_geoname_id":5815135,"country":"US","country_name":"United States","country_geoname_id":6252001,"continent_name":"North America","is_eu":false,"latitude":47.6062,"longitude":-122.3321,"postal":"98101","timezone":"America/Los_Angeles","weather_code":"USWA0395","asn":"AS16509","as_name":"AMAZON-02","isp":"Amazon.com, Inc.","org":"AWS","connection_type":"Corporate","user_type":"hosting","is_anycast":true}"#;
        assert_eq!(
            parse_ip_info(body),
            Some(ExitIp {
                ip: "3.5.140.2".into(),
                country: "US".into(),
                source: "ip-info.com".into(),
                country_name: Some("United States".into()),
                continent_name: Some("North America".into()),
                is_eu: Some(false),
                region: Some("Washington".into()),
                region_code: Some("WA".into()),
                city: Some("Seattle".into()),
                district: Some("Downtown".into()),
                postal: Some("98101".into()),
                latitude: Some(47.6062),
                longitude: Some(-122.3321),
                timezone: Some("America/Los_Angeles".into()),
                asn: Some(16509),
                as_name: Some("AMAZON-02".into()),
                isp: Some("Amazon.com, Inc.".into()),
                org: Some("AWS".into()),
                connection_type: Some("Corporate".into()),
                user_type: Some("hosting".into()),
                is_anycast: Some(true),
                colo: None,
                colo_city: None,
                warp: None,
                gateway: None,
            })
        );
    }

    #[test]
    fn ip_info_nulls_fall_back() {
        let body = r#"{"ip":"2001:db8::1","city":null,"region":null,"country":"DE","country_name":"Germany","as_name":"Hetzner","isp":null,"org":null,"user_type":null,"latitude":null}"#;
        let got = parse_ip_info(body).unwrap();
        assert_eq!(got.city, None);
        assert_eq!(got.latitude, None);
        assert_eq!(got.country, "DE");
        assert_eq!(got.isp.as_deref(), Some("Hetzner"));
        let body = r#"{"ip":"198.51.100.1","isp":null,"org":"Example Org"}"#;
        assert_eq!(
            parse_ip_info(body).unwrap().isp.as_deref(),
            Some("Example Org")
        );
        assert_eq!(parse_ip_info(r#"{"ip":null}"#), None);
    }

    #[test]
    fn ip_info_retries_only_unavailable() {
        assert!(worth_retrying(None));
        assert!(worth_retrying(Some(503)));
        assert!(worth_retrying(Some(504)));
        assert!(!worth_retrying(Some(429)));
        assert!(!worth_retrying(Some(404)));
        assert!(!worth_retrying(Some(500)));
    }

    #[test]
    fn ip_info_rejects_non_json() {
        assert_eq!(parse_ip_info("<html>429 Too Many Requests</html>"), None);
        assert_eq!(parse_ip_info(""), None);
    }

    #[test]
    fn url_check() {
        assert!(checked_url("https://speed.cloudflare.com/__down?bytes=1").is_ok());
        assert!(checked_url("file:///etc/passwd").is_err());
        assert!(checked_url("nonsense").is_err());
    }
}
