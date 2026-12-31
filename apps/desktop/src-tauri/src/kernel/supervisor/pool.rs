//! Hold the reservation through the first write. Cancellation before dispatch
//! is safe to undo. A lost response cannot prove the allocator never ran.
use super::{lock, BundledPool, BundledWriter, Process, RunRef, UnsentPool};
use crate::{core_manager::CoreState, kernel::state::EffectiveDns};
use std::sync::{Arc, Mutex, Weak};
use tauri::{AppHandle, Manager as _};

const RETIRED: &str = "Cannot verify the owner of the fake-IP pool";

#[derive(Default)]
pub(crate) struct PendingPool(Option<(Target, UnsentPool)>);

struct Target {
    process: Weak<Mutex<Process>>,
    run: RunRef,
}

impl PendingPool {
    pub(crate) fn prepare(
        app: &AppHandle,
        port: u16,
        secret: &str,
        dns: &EffectiveDns,
    ) -> Result<Self, String> {
        let paths = crate::core_manager::resolve_app_paths(app)?;
        let Some(pool) = dns.checked_pool(&paths.app_data_dir.join("kernels"), &paths.core_dir)?
        else {
            return Ok(Self::default());
        };
        let target = {
            let state = app.state::<CoreState>();
            let core = state.0.lock().map_err(|_lock| RETIRED)?;
            let run = core.run_ref().ok_or(RETIRED)?;
            let child = core.process().ok_or(RETIRED)?;
            if core.last_port() != Some(port)
                || core.last_secret() != secret
                || !child.bundled_current(run)
            {
                return Err(RETIRED.to_owned());
            }
            let process = Arc::downgrade(&child.0);
            drop(core);
            Target { process, run }
        };
        Self::reserve(target, &pool)
    }

    fn reserve(target: Target, pool: &BundledPool) -> Result<Self, String> {
        let handle = target.process.upgrade().ok_or(RETIRED)?;
        if lock(&handle)
            .pool
            .as_ref()
            .is_some_and(|writer| writer.continues(pool))
        {
            return Ok(Self::default());
        }
        let writer = pool
            .reserve()
            .map_err(|_io| "Cannot reserve the requested fake-IP range")?;
        Ok(Self(Some((target, UnsentPool(Some(writer))))))
    }

    pub(crate) fn dispatch(self) -> SentPool {
        SentPool(
            self.0
                .and_then(|(target, mut pending)| pending.0.take().map(|writer| (target, writer))),
        )
    }
}

pub(crate) struct SentPool(Option<(Target, BundledWriter)>);

impl SentPool {
    pub(crate) fn resolve(self, accepted: bool, unsent: bool) {
        let Some((target, writer)) = self.0 else {
            return;
        };
        if unsent {
            let _ = writer.unsent();
            return;
        }
        if accepted {
            if let Some(handle) = target.process.upgrade() {
                let mut process = lock(&handle);
                if !process.requested
                    && process
                        .registration
                        .as_ref()
                        .is_some_and(|r| r.owner.run == target.run)
                    && matches!(process.try_wait(), Ok(None))
                {
                    // Only the last allocator may seal the working database.
                    process.pool = Some(writer);
                }
            }
        }
    }
}

// The authorization dialog can outlive this future. Once osascript has
// started, silence or a missing PID is not evidence that no kernel ran.
#[cfg(any(target_os = "macos", all(test, unix)))]
pub(crate) struct PrivilegedPool(UnsentPool);

#[cfg(any(target_os = "macos", all(test, unix)))]
impl PrivilegedPool {
    pub(crate) fn prepare(
        root: &std::path::Path,
        home: &std::path::Path,
        text: &str,
    ) -> Result<Self, String> {
        let yaml =
            serde_yaml::from_str(text).map_err(|_parse| "Cannot verify privileged DNS settings")?;
        let pool = EffectiveDns::read(&yaml, false).checked_pool(root, home)?;
        let writer = pool.as_ref().map(BundledPool::reserve).transpose()
            .map_err(|_io| "Cannot transfer the running fake-IP pool. Stop the kernel cleanly or choose a non-overlapping range.")?;
        Ok(Self(UnsentPool(writer)))
    }

    pub(crate) fn dispatched(self) -> Option<BundledWriter> {
        let Self(mut reservation) = self;
        reservation.0.take()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{tests::waiting_child, ProcessOwner, Supervisor};
    use super::*;
    use std::process::Command;

    #[test]
    fn bundled_pool_privileged_admission_requires_an_independent_writer(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("kernels");
        let home = dir.path();
        let text = "dns: {enable: true, enhanced-mode: fake-ip}";
        let durable = format!("{text}\nprofile: {{store-fake-ip: true}}");
        let prepare = |config: &str| PrivilegedPool::prepare(&root, home, config);
        let ordinary = BundledPool::new(&root, home, [198, 18, 0, 1, 16], true);
        let writer = ordinary.reserve()?;
        std::fs::write(home.join("cache.db"), b"mapping")?;
        assert!(prepare(&durable).is_err());
        assert!(prepare(text).is_err());
        writer.finish()?;
        drop(prepare(&durable)?);
        prepare(&durable)?
            .dispatched()
            .ok_or("missing writer")?
            .unsent()?;
        drop(prepare(&durable)?.dispatched());
        assert!(ordinary.check().is_err());
        assert!(prepare(&durable).is_err());
        assert!(prepare("dns: null")?.dispatched().is_none());
        Ok(())
    }

    #[test]
    fn bundled_pool_failed_creation_releases_only_the_unsent_attempt() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let pool = BundledPool::new(home, home, [198, 18, 0, 1, 16], false);
        assert!(
            Supervisor::spawn_bundled(Command::new(home.join("missing")), Some(&pool)).is_err()
        );
        pool.check()?;
        let child = Supervisor::spawn_bundled(Command::new("/usr/bin/true"), Some(&pool))?;
        child.terminate()?;
        assert!(pool.reserve().is_err());
        Ok(())
    }

    #[test]
    fn bundled_pool_abandoned_put_and_connection_failure_differ_from_lost_reply(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let pool = BundledPool::new(home, home, [198, 18, 0, 1, 16], false);
        let (supervisor, _rx) = Supervisor::channel();
        let (child, _input) = waiting_child();
        let owner = ProcessOwner::primary(7);
        supervisor.register(&child, owner, zephyr_kernel::Kernel::default(), None);
        let reserve = || {
            PendingPool::reserve(
                Target {
                    process: Arc::downgrade(&child.0),
                    run: owner.run,
                },
                &pool,
            )
        };
        drop(reserve()?);
        pool.check()?;
        reserve()?.dispatch().resolve(false, true);
        pool.check()?;
        drop(reserve()?.dispatch());
        assert!(reserve().is_err());
        child.terminate()?;
        assert!(pool.check().is_err());
        Ok(())
    }
}
