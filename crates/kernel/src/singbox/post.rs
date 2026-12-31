//! Host policy for a managed translation. Q7 never passes this boundary.
use super::render::Translation;
use crate::{
    render::{DiagKind, KernelDiagnostic, Severity},
    BuildIdentity, Platform, RenderReport,
};
use serde_json::{json, Value as Json};
use serde_yaml::Value as Yaml;
use sha2::{Digest as _, Sha256};

/// Values injected by the desktop for this snapshot. No Debug or IPC.
pub struct Host<'a> {
    pub profile_id: &'a str,
    pub controller_port: u16,
    /// Fresh per delivery, including restart and rollback.
    pub secret: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostIssue {
    Controller,
    Mode,
    Selection(usize),
    Cache,
    SpeedTestProviders,
    Logging,
    Protection,
    Process,
    InvalidOutput,
}

/// Still needs dependency binding and a comparison against the original policy.
pub struct Managed(
    pub(super) Translation,
    pub(super) String,
    pub(super) Option<usize>,
);

impl Managed {
    #[must_use]
    pub const fn identity(&self) -> &BuildIdentity {
        &self.0.build.identity
    }

    #[must_use]
    pub const fn report(&self) -> &RenderReport {
        self.0.report()
    }

    #[must_use]
    pub fn profile_id(&self) -> &str {
        &self.1
    }
}

impl Translation {
    pub fn apply_host(mut self, host: &Host<'_>) -> Result<Managed, HostIssue> {
        verify_controller(&mut self, host)?;
        apply_implicit_global(&mut self)?;
        apply_selections(&mut self)?;
        let log = match setting(&self.source, "log-level", "info")
            .as_deref()
            .ok_or(HostIssue::Logging)?
        {
            "silent" => json!({"disabled":true}),
            "warning" | "warn" => json!({"timestamp":true,"level":"warn"}),
            level @ ("error" | "info" | "debug") => json!({"timestamp":true,"level":level}),
            _ => return Err(HostIssue::Logging),
        };
        *self.output.get_mut("log").ok_or(HostIssue::Logging)? = log;
        if host.profile_id.trim().is_empty()
            || host.profile_id.len() > 256
            || host.profile_id.chars().any(char::is_control)
        {
            return Err(HostIssue::Cache);
        }
        apply_cache(&mut self, host)?;
        super::guards::remove_unscoped_defaults(&mut self.output)
            .map_err(|_issue| HostIssue::Protection)?;
        super::dns::scope_resolvers(&self.source, &mut self.output)
            .map_err(|_issue| HostIssue::Protection)?;
        super::dns::supply_local_address(&self.source, &mut self.output)
            .map_err(|_issue| HostIssue::Protection)?;
        if let Some(address) =
            super::dns::listener(&self.source).map_err(|_issue| HostIssue::Protection)?
        {
            let entries = self
                .output
                .as_object_mut()
                .ok_or(HostIssue::InvalidOutput)?
                .entry("inbounds")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or(HostIssue::Protection)?;
            if entries
                .iter()
                .any(|item| item.get("tag").and_then(Json::as_str) == Some("dns-in"))
            {
                return Err(HostIssue::Protection);
            }
            // A direct inbound only receives local DNS. Its dedicated hijack
            // rule runs before listener overrides or mode dispatch.
            entries.push(json!({"type":"direct","tag":"dns-in","listen":address.ip(),"listen_port":address.port()}));
        }
        let route = self
            .output
            .get_mut("route")
            .and_then(Json::as_object_mut)
            .ok_or(HostIssue::InvalidOutput)?;
        let guards = super::guards::prefix(&self.source).map_err(|_issue| HostIssue::Protection)?;
        route
            .get_mut("rules")
            .and_then(Json::as_array_mut)
            .ok_or(HostIssue::Protection)?
            .splice(0..0, guards);
        route.remove("find_process");
        match setting(&self.source, "find-process-mode", "off").as_deref() {
            Some("always") => {
                route.insert("find_process".to_owned(), json!(true));
            }
            Some("off") => {}
            Some("strict") => self.report.diagnostics.push(KernelDiagnostic {
                severity: Severity::Info,
                kind: DiagKind::Approximated,
                location: "find-process-mode".to_owned(),
                message: "adapter.process_on_demand".to_owned(),
            }),
            _ => return Err(HostIssue::Process),
        }
        Ok(Managed(self, host.profile_id.to_owned(), None))
    }
}

// 1.14 keeps mode and selection under cache_id, but fake addresses belong
// to the entire database. Never open the prior control namespace. Selection
// recovery comes from host-verified pairs, independently of mode and fake IP.
pub(super) fn remember(source: &Yaml) -> Result<bool, HostIssue> {
    let Some(profile) = source.get("profile").filter(|v| !v.is_null()) else {
        return Ok(true);
    };
    let fields = profile.as_mapping().ok_or(HostIssue::Cache)?;
    fields
        .get("store-selected")
        .map_or(Ok(true), |v| v.as_bool().ok_or(HostIssue::Cache))
}

pub(super) fn cache_id(secret: &str) -> String {
    hex::encode(
        Sha256::new()
            .chain_update(b"zephyr/managed/control-cache/v1")
            .chain_update(secret.as_bytes())
            .finalize(),
    )
}

pub(super) fn valid_secret(secret: &str) -> bool {
    secret.len() == 32 && secret.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

pub(super) fn fake_ip_database(
    source: &Yaml,
    profile_id: &str,
) -> Result<Option<String>, HostIssue> {
    let persist = source
        .get("profile")
        .and_then(|v| v.get("store-fake-ip"))
        .map_or(Ok(true), |v| v.as_bool().ok_or(HostIssue::Cache))?;
    let pool = super::dns::pool(source).map_err(|_invalid| HostIssue::Cache)?;
    let Some(address) = pool.filter(|_| persist) else {
        return Ok(None);
    };

    // Clients can retain an address across resolver, rule and filter changes.
    // A fresh allocator for the same pool could reassign that address to a
    // different domain. Bind the map to the effective pool, not DNS policy.
    // Policy changes still participate in the effective delivery comparison.
    let profile = hex::encode(Sha256::digest(profile_id.as_bytes()));
    let range = hex::encode(address);
    Ok(Some(format!("fakeip-{profile}-{range}.db")))
}

pub(super) fn cache_settings(filename: &str, secret: &str) -> Json {
    json!({"enabled":true,"store_fakeip":true,"path":filename,"cache_id":cache_id(secret)})
}

fn apply_cache(translation: &mut Translation, host: &Host<'_>) -> Result<(), HostIssue> {
    remember(&translation.source)?;
    let database = fake_ip_database(&translation.source, host.profile_id)?;
    let experimental = translation
        .output
        .get_mut("experimental")
        .and_then(Json::as_object_mut)
        .ok_or(HostIssue::Cache)?;
    experimental.remove("cache_file");
    if let Some(filename) = database {
        experimental.insert(
            "cache_file".to_owned(),
            cache_settings(&filename, host.secret),
        );
    }
    Ok(())
}

// Mihomo's built-in selector is independent of the first user group. Reserve
// the actual reject outbound so a remembered rejection remains selectable.
fn apply_implicit_global(translation: &mut Translation) -> Result<(), HostIssue> {
    let invalid = HostIssue::InvalidOutput;
    let entries = |key| {
        translation
            .source
            .get(key)
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
    };
    if entries("proxy-groups")
        .any(|group| group.get("name").and_then(Yaml::as_str) == Some("GLOBAL"))
    {
        return Ok(());
    }
    let mut members = vec!["DIRECT", "REJECT"];
    let available: std::collections::BTreeSet<_> = ["outbounds", "endpoints"]
        .into_iter()
        .filter_map(|key| translation.output.get(key)?.as_array())
        .flatten()
        .filter_map(|node| node.get("tag")?.as_str())
        .collect();
    if available.contains("REJECT") {
        return Err(invalid);
    }
    for entry in entries("proxies")
        .take(translation.expansion.own)
        .chain(entries("proxy-groups"))
    {
        let name = entry.get("name").and_then(Yaml::as_str).ok_or(invalid)?;
        if available.contains(name) {
            members.push(name);
        }
    }
    let outbounds = translation
        .output
        .get_mut("outbounds")
        .and_then(Json::as_array_mut)
        .ok_or(invalid)?;
    let global = outbounds
        .iter_mut()
        .find(|node| node.get("tag").and_then(Json::as_str) == Some("GLOBAL"))
        .ok_or(invalid)?;
    if global.get("type").and_then(Json::as_str) != Some("selector") {
        return Err(invalid);
    }
    *global = json!({"type":"selector","tag":"GLOBAL","default":"DIRECT","outbounds":members});
    outbounds.push(json!({"type":"block","tag":"REJECT"}));
    Ok(())
}

// A DNS overlay can pin a live selection using mihomo's default-selected.
// submorph emits the first member as default. Only replay a pin onto a
// selector that actually contains that member. The independent graph audit
// still verifies the entire source membership, order and resulting default.
fn apply_selections(translation: &mut Translation) -> Result<(), HostIssue> {
    let mut pins = std::collections::BTreeMap::new();
    if let Some(groups) = translation.source.get("proxy-groups") {
        for (i, group) in groups
            .as_sequence()
            .ok_or(HostIssue::InvalidOutput)?
            .iter()
            .enumerate()
        {
            let Some(value) = group.get("default-selected") else {
                continue;
            };
            let selected = value
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(HostIssue::Selection(i))?;
            let name = group
                .get("name")
                .and_then(Yaml::as_str)
                .ok_or(HostIssue::Selection(i))?;
            if group.get("type").and_then(Yaml::as_str) != Some("select")
                || pins.insert(name, (i, selected)).is_some()
            {
                return Err(HostIssue::Selection(i));
            }
        }
    }
    if pins.is_empty() {
        return Ok(());
    }
    for node in translation
        .output
        .get_mut("outbounds")
        .and_then(Json::as_array_mut)
        .ok_or(HostIssue::InvalidOutput)?
    {
        let Some((i, selected)) = node
            .get("tag")
            .and_then(Json::as_str)
            .and_then(|tag| pins.remove(tag))
        else {
            continue;
        };
        if node.get("type").and_then(Json::as_str) != Some("selector")
            || !node
                .get("outbounds")
                .and_then(Json::as_array)
                .is_some_and(|members| members.iter().any(|v| v.as_str() == Some(selected)))
        {
            return Err(HostIssue::Selection(i));
        }
        node.as_object_mut()
            .ok_or(HostIssue::Selection(i))?
            .insert("default".to_owned(), json!(selected));
    }
    if let Some((i, _)) = pins.values().next() {
        return Err(HostIssue::Selection(*i));
    }
    Ok(())
}

fn setting(source: &Yaml, key: &str, default: &str) -> Option<String> {
    source
        .get(key)
        .map_or(Some(default), Yaml::as_str)
        .map(str::to_ascii_lowercase)
}

fn verify_controller(translation: &mut Translation, host: &Host<'_>) -> Result<(), HostIssue> {
    let api = translation
        .output
        .pointer_mut("/experimental/clash_api")
        .and_then(Json::as_object_mut)
        .ok_or(HostIssue::Controller)?;
    let endpoint = format!("127.0.0.1:{}", host.controller_port);
    if host.controller_port == 0
        || !valid_secret(host.secret)
        || translation
            .source
            .get("external-controller")
            .and_then(Yaml::as_str)
            != Some(endpoint.as_str())
        || translation.source.get("secret").and_then(Yaml::as_str) != Some(host.secret)
        || api.get("external_controller").and_then(Json::as_str) != Some(endpoint.as_str())
        || api.get("secret").and_then(Json::as_str) != Some(host.secret)
        || api.keys().any(|key| {
            !matches!(
                key.as_str(),
                "external_controller" | "secret" | "default_mode"
            )
        })
    {
        return Err(HostIssue::Controller);
    }
    let mode = setting(&translation.source, "mode", "rule").ok_or(HostIssue::Mode)?;
    if !matches!(mode.as_str(), "rule" | "global" | "direct")
        || api.get("default_mode").and_then(Json::as_str) != Some(mode.as_str())
    {
        return Err(HostIssue::Mode);
    }
    let origin = match translation.build.identity.platform {
        Platform::Windows => "http://tauri.localhost",
        Platform::MacOs | Platform::Linux => "tauri://localhost",
    };
    api.insert("access_control_allow_origin".to_owned(), json!([origin]));
    api.insert(
        "access_control_allow_private_network".to_owned(),
        json!(true),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::singbox::{
        render::{tests::build, translate, Providers},
        NativeTrust,
    };
    const HOST: Host<'static> = Host {
        profile_id: "profile-a",
        controller_port: 19090,
        secret: "abcdefghijklmnopqrstuvwxyz012345",
    };
    const CONFIG: &str = "mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nmode: rule\nlog-level: warning\nunified-delay: true\nproxies: []\nproxy-groups: [{type: select, name: GLOBAL, proxies: [DIRECT]}]\nrules: ['MATCH,DIRECT']\n";

    fn translated(source: &str, platform: Platform) -> Result<Translation, HostIssue> {
        let mut features = build("1.14.10").map_err(|_error| HostIssue::InvalidOutput)?;
        features.identity.platform = platform;
        translate(
            source,
            &features,
            Providers::default(),
            NativeTrust::Unconfirmed,
        )
        .map_err(|_error| HostIssue::InvalidOutput)
    }

    #[test]
    fn fake_ip_persistence_cannot_override_selection_opt_out() -> Result<(), HostIssue> {
        for selected in [true, false] {
            for fake_ip in [true, false] {
                let text = format!("{CONFIG}profile: {{store-selected: {selected}, store-fake-ip: {fake_ip}}}\ndns: {{enable: true, enhanced-mode: fake-ip, nameserver: [127.0.0.1]}}\n");
                let result = translated(&text, Platform::Linux)?.apply_host(&HOST);
                let managed = result?;
                let cache = managed.0.output.pointer("/experimental/cache_file");
                assert_eq!(cache.is_some(), fake_ip);
                assert_eq!(remember(&managed.0.source)?, selected);
                if let Some(settings) = cache {
                    assert_eq!(settings.get("store_fakeip"), Some(&json!(true)));
                    let other = Host {
                        secret: "ABCDEFGHIJKLMNOPQRSTUVWXYZ012345",
                        ..HOST
                    };
                    let rotated =
                        translated(&text.replace(HOST.secret, other.secret), Platform::Linux)?
                            .apply_host(&other)?;
                    let second = rotated
                        .0
                        .output
                        .pointer("/experimental/cache_file")
                        .ok_or(HostIssue::Cache)?;
                    assert_eq!(settings.get("path"), second.get("path"));
                    assert_ne!(settings.get("cache_id"), second.get("cache_id"));
                    let unrelated = translated(&text, Platform::Linux)?.apply_host(&Host {
                        profile_id: "other",
                        ..HOST
                    })?;
                    assert_ne!(
                        settings.get("path"),
                        unrelated.0.output.pointer("/experimental/cache_file/path")
                    );
                }
            }
        }
        let mut disabled = translated(
            &format!("{CONFIG}profile: {{store-selected: false, store-fake-ip: true}}\n"),
            Platform::Linux,
        )?;
        disabled
            .output
            .get_mut("experimental")
            .and_then(Json::as_object_mut)
            .ok_or(HostIssue::Cache)?
            .insert(
                "cache_file".to_owned(),
                json!({"enabled":true,"cache_id":HOST.profile_id}),
            );
        assert!(disabled
            .apply_host(&HOST)?
            .0
            .output
            .pointer("/experimental/cache_file")
            .is_none());
        Ok(())
    }

    #[test]
    fn enum_case_does_not_change_output_or_diagnostics() -> Result<(), HostIssue> {
        for level in ["INFO", "WARNING", "ERROR", "Silent", "dEbUg"] {
            for mode in ["Always", "OFF", "sTRICT"] {
                let config = format!(
                    "{}find-process-mode: {mode}\n",
                    CONFIG.replace("warning", level)
                );
                let lower = config
                    .replace(level, &level.to_ascii_lowercase())
                    .replace(mode, &mode.to_ascii_lowercase());
                let first = translated(&config, Platform::Linux)?.apply_host(&HOST)?;
                let second = translated(&lower, Platform::Linux)?.apply_host(&HOST)?;
                assert!(first.0.output == second.0.output);
                assert_eq!(first.report(), second.report());
            }
        }
        for invalid in ["true", "42", "null", "unknown"] {
            for (text, reason) in [
                (CONFIG.replace("warning", invalid), HostIssue::Logging),
                (
                    format!("{CONFIG}find-process-mode: {invalid}\n"),
                    HostIssue::Process,
                ),
            ] {
                assert_eq!(
                    translated(&text, Platform::Linux)?.apply_host(&HOST).err(),
                    Some(reason)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn controls_logging_cache_origin_and_process_lookup() -> Result<(), HostIssue> {
        for (platform, origin) in [
            (Platform::Windows, "http://tauri.localhost"),
            (Platform::Linux, "tauri://localhost"),
            (Platform::MacOs, "tauri://localhost"),
        ] {
            let t = translated(&format!("{CONFIG}find-process-mode: always\n"), platform)?
                .apply_host(&HOST)?;
            let output = &t.0.output;
            assert_eq!(
                output.pointer("/experimental/clash_api/access_control_allow_origin"),
                Some(&json!([origin]))
            );
            assert!(output.pointer("/experimental/cache_file").is_none());
            assert_eq!(output.pointer("/route/find_process"), Some(&json!(true)));
            assert_eq!(
                output.get("log"),
                Some(&json!({"timestamp":true,"level":"warn"}))
            );
            assert!(t
                .report()
                .diagnostics
                .iter()
                .all(|d| d.severity == Severity::Info));
        }
        for mode in ["off", "strict"] {
            let t = translated(
                &format!("{CONFIG}find-process-mode: {mode}\n"),
                Platform::Linux,
            )?
            .apply_host(&HOST)?;
            assert!(t.0.output.pointer("/route/find_process").is_none());
            assert_eq!(
                t.report()
                    .diagnostics
                    .iter()
                    .any(|d| d.message == "adapter.process_on_demand"),
                mode == "strict"
            );
        }
        Ok(())
    }

    #[test]
    fn refuses_unowned_controller_or_dashboard_and_lost_secrets() -> Result<(), HostIssue> {
        for source in [
            CONFIG.replace("127.0.0.1", "0.0.0.0"),
            CONFIG.replace("19090", "19091"),
            CONFIG.replace(HOST.secret, "other"),
            format!("{CONFIG}external-ui: dashboard\n"),
        ] {
            assert_eq!(
                translated(&source, Platform::Linux)?
                    .apply_host(&HOST)
                    .err(),
                Some(HostIssue::Controller)
            );
        }
        let mut t = translated(CONFIG, Platform::Linux)?;
        *t.output
            .pointer_mut("/experimental/clash_api/secret")
            .ok_or(HostIssue::InvalidOutput)? = Json::Null;
        assert_eq!(t.apply_host(&HOST).err(), Some(HostIssue::Controller));
        Ok(())
    }
}
