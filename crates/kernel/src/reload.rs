//! How a running kernel picks up a changed config.
pub mod idle;

use std::path::Path;

/// Where the new config comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadSource<'a> {
    /// A file the kernel reads (the canonical `run_config.yaml`).
    File(&'a Path),
    /// The config text itself (the DNS overlay sends its candidate inline).
    Inline(&'a str),
}

/// What to do to make a kernel load a new config. Pure data: the desktop
/// crate executes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReloadPlan {
    /// `PUT /configs?force=true` with the file path or the inline payload.
    ApiReplace,
}

/// Why a reload is happening.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReloadCause {
    /// The user saved or switched a config.
    ConfigSave,
    /// A Prism / override / rule-library rebuild.
    Prism,
    /// The DNS leak-protection overlay changed.
    DnsOverlay,
    /// TUN was switched on or off.
    Tun,
    /// The network changed and Prism rules were recompiled for it.
    NetworkChange,
    /// A subscription updated in the background and the running profile changed.
    SubscriptionUpdate,
    /// Rule sets refreshed in the background.
    RuleSetRefresh,
    /// A global preference that lives in the run config changed.
    Preferences,
    /// The user switched kernels.
    KernelSwitch,
}

/// When a reload should be applied on a kernel whose reloads drop connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReloadUrgency {
    /// Apply now: the user is waiting for it.
    Immediate,
    /// May wait until the connection is idle (background refreshes).
    WhenIdle,
}

impl ReloadCause {
    /// Every cause, in a stable order.
    pub const ALL: [Self; 9] = [
        Self::ConfigSave,
        Self::Prism,
        Self::DnsOverlay,
        Self::Tun,
        Self::NetworkChange,
        Self::SubscriptionUpdate,
        Self::RuleSetRefresh,
        Self::Preferences,
        Self::KernelSwitch,
    ];

    /// How urgent a reload for this cause is. Only background refreshes may
    /// wait. Executors ignore this for kernels whose reloads are not
    /// disruptive (mihomo), which reload immediately for every cause.
    #[must_use]
    pub const fn urgency(self) -> ReloadUrgency {
        match self {
            Self::SubscriptionUpdate | Self::RuleSetRefresh => ReloadUrgency::WhenIdle,
            Self::ConfigSave
            | Self::Prism
            | Self::DnsOverlay
            | Self::Tun
            | Self::NetworkChange
            | Self::Preferences
            | Self::KernelSwitch => ReloadUrgency::Immediate,
        }
    }
}

/// The three outcomes every reload path already distinguishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadOutcome {
    /// The kernel answered that it loaded the config.
    Confirmed,
    /// The kernel refused; the old config keeps running.
    Rejected { status: u16 },
    /// The request may or may not have landed (timeout, lost answer).
    Unknown,
}

impl ReloadOutcome {
    /// Read an HTTP answer: `None` when the request was sent but no status
    /// came back.
    #[must_use]
    pub const fn from_http_status(status: Option<u16>) -> Self {
        match status {
            Some(200..=299) => Self::Confirmed,
            Some(code) => Self::Rejected { status: code },
            None => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urgency_table() {
        let table: Vec<String> = ReloadCause::ALL
            .iter()
            .map(|cause| format!("{cause:?} => {:?}", cause.urgency()))
            .collect();
        insta::assert_snapshot!(table.join("\n"));
    }

    #[test]
    fn http_status_maps_to_outcome() {
        assert_eq!(
            ReloadOutcome::from_http_status(Some(204)),
            ReloadOutcome::Confirmed
        );
        assert_eq!(
            ReloadOutcome::from_http_status(Some(400)),
            ReloadOutcome::Rejected { status: 400 }
        );
        assert_eq!(
            ReloadOutcome::from_http_status(None),
            ReloadOutcome::Unknown
        );
    }
}
