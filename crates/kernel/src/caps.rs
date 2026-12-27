//! Capability bits: what a kernel can do, and how.
//!
//! The frontend gates views on these and the backend picks strategies by them
//! (for example whether a TUN switch is a runtime `PATCH` or a reload). They
//! depend on the kernel version and the platform, so adapters compute them in
//! [`crate::KernelAdapter::caps`] instead of exposing constants.

use serde::Serialize;

use crate::kind::KernelKind;

/// What one kernel build on one platform supports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)] // independent feature bits, not a state machine
pub struct KernelCaps {
    pub kind: KernelKind,
    pub config_format: ConfigFormat,
    pub control: ControlDialect,
    pub reload: ReloadKind,
    /// A reload drops every open connection.
    pub reload_is_disruptive: bool,
    /// `PATCH /configs {mode}` switches the mode at run time.
    pub runtime_mode_switch: bool,
    /// `PATCH /configs {tun}` switches TUN at run time.
    pub runtime_tun_toggle: bool,
    /// `GET /configs` reports the real listener ports.
    pub configs_reports_listeners: bool,
    /// `GET /configs` reports `tun.enable`.
    pub configs_reports_tun: bool,
    /// Proxy-group types the kernel runs natively.
    pub group_kinds: &'static [GroupKind],
    /// `/providers/proxies` lists the configured providers.
    pub proxy_providers_api: bool,
    pub provider_healthcheck: bool,
    pub rules_view: RulesView,
    /// `GET /dns/query` resolves through the kernel.
    pub dns_query_api: bool,
    /// The delay test honours plain `http://` test URLs.
    pub delay_accepts_http_url: bool,
    pub geodata: GeoData,
    pub log_format: LogFormat,
    /// Port tunnels (`tunnels:`) are supported.
    pub tunnels: bool,
    /// The loopback listener used by speed, exit-IP and unlock tests works.
    pub diagnostic_listener: bool,
    pub unified_delay: bool,
    /// Node `type:` values of the canonical config the kernel cannot run and
    /// that must be stripped before it sees the config.
    pub unsupported_proxy_types: &'static [&'static str],
}

/// The kernel's native configuration format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ConfigFormat {
    Yaml,
    Json,
}

/// The control API a kernel speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ControlDialect {
    /// mihomo's Clash REST API.
    ClashMihomo,
    /// sing-box's Clash-compatible REST API.
    ClashSingBox,
    /// Private process-bound RPCs. The webview gets no controller address.
    LocalRpc,
    /// No control API.
    None,
}

/// How a running kernel picks up a changed config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ReloadKind {
    /// `PUT /configs` replaces the config in process.
    ApiReplace,
    /// A signal (`SIGHUP`) makes the process reload.
    Signal,
    /// Only a restart applies a new config.
    Restart,
}

/// Proxy-group types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum GroupKind {
    Select,
    UrlTest,
    Fallback,
    LoadBalance,
    Relay,
    Smart,
}

/// What `/rules` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RulesView {
    /// One entry per Clash rule line.
    Native,
    /// The kernel's own rule strings; the UI shows the canonical rules instead.
    Canonical,
}

/// The geo databases a kernel reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum GeoData {
    /// DAT pair supplied by the extension, without an MMDB.
    Dat,
    /// `geoip.dat`, `geosite.dat` and `Country.mmdb`.
    DatMmdb,
    /// Remote `.srs` rule-sets.
    RuleSetSrs,
}

/// The kernel's log line format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum LogFormat {
    Disabled,
    Mihomo,
    SingBox,
}
