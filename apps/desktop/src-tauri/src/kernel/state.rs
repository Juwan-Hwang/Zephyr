//! Identity of the running process and its most recently accepted configuration.
use std::sync::LazyLock;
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

/// The accepted base is retained in memory for DNS overlay disable/reapply.
/// It contains credentials. Never derive Debug or Serialize for this type.
pub struct AppliedConfig {
    pub run: RunRef,
    pub report: RenderReport,
    pub(crate) canonical: String,
    pub(crate) dns: EffectiveDns,
}

/// Resolved from the final candidate before dispatch, alongside the route.
/// Missing facts must never grant a running generation network authority.
#[derive(Debug, Clone, Default)]
pub(crate) struct EffectiveDns {
    pub ranges: Option<zephyr_core::config::FakeIpRanges>,
    pub overlay: bool,
}

#[cfg(test)]
mod tests {
    use crate::core_manager::CoreData;
    use std::time::{Duration, Instant};
    use zephyr_kernel::KernelKind;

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
