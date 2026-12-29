//! Identity of the running process and its most recently accepted configuration.
use std::sync::{Arc, LazyLock};
use zephyr_kernel::RenderReport;

/// Shared by all instances in this app process. No controller credentials are
/// used as identifiers or sent in generation tags.
static SESSION: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, serde::Serialize)]
pub struct RunRef {
    pub session: &'static str,
    pub instance: u64,
    pub apply: u64,
}

impl RunRef {
    /// Persist the same session identity without borrowing or interning any
    /// strings from a previous application process.
    pub fn durable(self) -> Result<zephyr_kernel::recovery::Run, uuid::Error> {
        Ok(zephyr_kernel::recovery::Run {
            session: uuid::Uuid::parse_str(self.session)?.into_bytes(),
            instance: self.instance,
            apply: self.apply,
        })
    }

    pub(crate) fn new(instance: u64, apply: u64) -> Self {
        Self {
            session: SESSION.as_str(),
            instance,
            apply,
        }
    }
}

/// Decrypted source before injection, always paired with the profile that
/// supplied it. Contains secrets. Never log or expose it to the webview.
#[derive(PartialEq, Eq)]
pub struct ProfileSource {
    pub name: String,
    pub original: String,
}

/// Keep one base buffer for identity delivery in addition to the original
/// profile. A DNS edit can rewrite selector order even on overlay removal.
/// Its actual input cannot be inferred from the enable flag.
#[derive(Clone)]
pub struct AcceptedText {
    base: Arc<str>,
    // Host injection authority follows the exact accepted projection. It
    // does not imply the diagnostic socket is currently listening.
    pub(crate) speed: Option<Arc<crate::kernel::providers::Speed>>,
    pub(crate) profile: Option<Arc<ProfileSource>>,
    // A wake can restore an unsaved TUN setting. This describes the checked
    // base, not a controller observation or a PATCH on the new process.
    pub(crate) wake_tun: Option<bool>,
    pub(crate) dns_input: Option<String>,
    pub(crate) projection: Option<String>,
}

impl AcceptedText {
    pub(crate) fn new(base: impl Into<Arc<str>>) -> Self {
        Self {
            base: base.into(),
            speed: None,
            profile: None,
            wake_tun: None,
            dns_input: None,
            projection: None,
        }
    }

    /// Carry the same accepted base and its provenance through DNS edits.
    /// Neither the previous overlay nor its projection belongs to this edit.
    pub(crate) fn with_dns(&self, input: String, projection: Option<String>) -> Self {
        Self {
            base: Arc::clone(&self.base),
            speed: self.speed.clone(),
            profile: self.profile.clone(),
            wake_tun: self.wake_tun,
            dns_input: Some(input),
            projection,
        }
    }

    #[must_use]
    pub fn base(&self) -> &str {
        &self.base
    }

    #[must_use]
    pub fn effective(&self) -> &str {
        self.dns_input.as_deref().unwrap_or(&self.base)
    }

    #[must_use]
    pub fn delivered(&self) -> &str {
        self.projection
            .as_deref()
            .unwrap_or_else(|| self.effective())
    }
}

/// An acknowledged PATCH invalidates the previous observation even when the
/// controller cannot yet report the new value. Never fall back to the YAML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TunPatch {
    serial: u64,
    pub(crate) enabled: Option<bool>,
}

/// The accepted base is retained in memory for DNS overlay disable/reapply.
/// It contains credentials. Never derive Debug or Serialize for this type.
pub struct AppliedConfig {
    pub run: RunRef,
    pub report: RenderReport,
    pub text: std::sync::Arc<AcceptedText>,
    pub(crate) dns: EffectiveDns,
    pub(crate) tun_patch: Option<TunPatch>,
}

impl AppliedConfig {
    pub(crate) fn record_tun_patch(&mut self, enabled: Option<bool>) {
        // An off/on cycle must not validate an earlier wake or handoff probe.
        let serial = self.tun_patch.map_or(0, |last| last.serial.wrapping_add(1));
        self.tun_patch = Some(TunPatch { serial, enabled });
    }
}

/// Resolved from the final candidate before dispatch, alongside the route.
/// Missing facts must never grant a running generation network authority.
#[derive(Debug, Clone, Default)]
pub(crate) struct EffectiveDns {
    pub ranges: Option<zephyr_core::config::FakeIpRanges>,
    pub overlay: bool,
    pub pool: zephyr_kernel::mihomo::FakePool,
}

impl EffectiveDns {
    pub(crate) fn read(yaml: &serde_yaml::Value, overlay: bool) -> Self {
        Self {
            ranges: zephyr_core::config::FakeIpRanges::confirmed(yaml),
            pool: zephyr_kernel::mihomo::FakePool::read(yaml),
            overlay,
        }
    }

    pub(crate) fn checked_pool(
        &self,
        root: &std::path::Path,
        home: &std::path::Path,
    ) -> Result<Option<zephyr_kernel_install::BundledPool>, String> {
        use zephyr_kernel::mihomo::FakePool;
        match self.pool {
            FakePool::Disabled => Ok(None),
            FakePool::Unknown => Err("Cannot verify the active fake-IP range".to_owned()),
            FakePool::Active { range, persistent } => {
                let pool = zephyr_kernel_install::BundledPool::new(root, home, range, persistent);
                pool.check().map_err(|_error| "Cannot verify fake-IP mappings. Check storage or choose a non-overlapping range.")?;
                Ok(Some(pool))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::core_manager::CoreData;
    use std::time::{Duration, Instant};
    use zephyr_kernel::KernelKind;

    #[test]
    fn identity_uses_a_single_buffer_and_keeps_source_spelling() -> Result<(), &'static str> {
        let original = "# keep comment\r\nmode: 'rule'\r\n";
        let route = crate::speed_test::route_from_config(original);
        let accepted = route.confirmed_config.ok_or("missing source")?;
        assert_eq!(accepted.base(), original);
        assert!(std::ptr::eq(accepted.base(), accepted.effective()));
        assert!(std::ptr::eq(accepted.effective(), accepted.delivered()));
        Ok(())
    }

    #[test]
    fn dns_keeps_source_and_base_but_replaces_the_previous_delivery() -> Result<(), &'static str> {
        use super::{AcceptedText, Arc, ProfileSource};
        let mut text = AcceptedText::new("mode: rule");
        let profile = Arc::new(ProfileSource {
            name: "selected.yaml".to_owned(),
            original: "# source\r\nmode: rule\r\n".to_owned(),
        });
        text.profile = Some(Arc::clone(&profile));
        let first = text.with_dns("overlay".to_owned(), Some("projected".to_owned()));
        let next = first.with_dns("restored".to_owned(), None);
        assert_eq!(first.delivered(), "projected");
        assert_eq!(next.delivered(), "restored");
        assert!(std::ptr::eq(next.base(), text.base()));
        assert!(Arc::ptr_eq(
            next.profile.as_ref().ok_or("missing profile")?,
            &profile
        ));
        assert!(AcceptedText::new(String::new())
            .with_dns(String::new(), None)
            .profile
            .is_none());
        Ok(())
    }

    #[test]
    fn unknown_state_requires_a_new_instance() -> Result<(), &'static str> {
        let mut core = CoreData::new();
        let started = Instant::now();
        core.set_started_at(Some(started));
        assert_eq!(core.kernel(), KernelKind::Mihomo);
        assert_eq!(core.run_ref(), None);
        core.set_confirmed_runtime_config(Some("mode: rule".to_owned()));
        let first = core.run_ref().ok_or("missing first run")?;
        core.set_started_at(Some(started));
        assert_eq!(core.run_ref(), Some(first));
        core.set_confirmed_runtime_config(Some("mode: global".to_owned()));
        let second = core.run_ref().ok_or("missing second run")?;
        assert_eq!(first.session, second.session);
        assert_eq!(first.instance, second.instance);
        assert!(first.apply < second.apply);
        assert!(!core.accepts_revision(Some(first.apply)));
        assert!(!core.accepts_revision(Some(second.apply)));
        assert!(core.accepts_revision(Some(second.apply + 1)));
        let mut other_session = second;
        other_session.session = "stale";
        assert_ne!(core.run_ref(), Some(other_session));
        core.mark_runtime_reload_unconfirmed();
        core.set_confirmed_runtime_config(Some("late".to_owned()));
        assert_eq!(core.run_ref(), None);
        assert_eq!(core.confirmed_runtime_config(), None);
        core.set_started_at(Some(started + Duration::from_secs(1)));
        core.set_confirmed_runtime_config(Some("new".to_owned()));
        let third = core.run_ref().ok_or("missing replacement")?;
        assert_ne!(second.instance, third.instance);
        core.set_started_at(None);
        assert_eq!(core.run_ref(), None);
        Ok(())
    }
}
