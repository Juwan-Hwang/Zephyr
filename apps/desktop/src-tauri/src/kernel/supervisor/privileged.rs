//! A reservation owns its original authenticated pipe until launch or drop.
//! Only the service can promote its private staged copy to a running process.
use super::{
    delivery::Tunnel, lock, monitor, ManagedChild, PreparedService, ProcessOwner, Registration,
    Supervisor,
};
use crate::kernel::providers::hosted_tun;
use std::{
    io,
    num::NonZeroU64,
    sync::{Arc, Mutex},
};
use zephyr_kernel::{managed::AuditedConfig, KernelKind};
use zephyr_kernel_install::{recovery::BundledDelivery, CheckedConfig};
use zephyr_service::protocol::StartCore;

pub(crate) struct Hosted {
    pipe: Mutex<PreparedService>,
    ticket: NonZeroU64,
}

fn rollback_input(delivery: &BundledDelivery, instance: u64) -> io::Result<(StartCore, &[u8])> {
    let (check, closed) = delivery.hosted_input()?;
    let request = StartCore::bundled_rollback(
        NonZeroU64::new(instance).ok_or(io::ErrorKind::InvalidInput)?,
        check.launch().identity(),
        check.delivered(),
        closed,
    )
    .map_err(|_request| io::ErrorKind::InvalidData)?;
    Ok((request, check.delivered()))
}

impl Hosted {
    pub(crate) fn bundled(
        identity: &zephyr_kernel::BuildIdentity,
        config: &[u8],
        instance: NonZeroU64,
        app: &std::path::Path,
    ) -> io::Result<Self> {
        if identity.kind != KernelKind::Mihomo || !identity.kind.permits_private_tun(config) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // Only the desktop creates the private slot. Do not hold the journal
        // writer over pipe I/O or acquire the retiring child's lease here.
        drop(zephyr_kernel_install::recovery::Store::acquire(
            &app.join("kernels"),
        )?);
        Self::reserve(Supervisor::prepare_service_managed(
            identity, config, instance, app,
        )?)
    }

    pub(crate) fn start_bundled(self, instance: NonZeroU64) -> io::Result<ManagedChild> {
        let prepared = self
            .pipe
            .into_inner()
            .map_err(|_lock| io::ErrorKind::Interrupted)?;
        if prepared.request.kernel != KernelKind::Mihomo
            || prepared.request.instance != instance
            || prepared.request.startup != zephyr_service::protocol::Startup::Delivered
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let supervisor = Supervisor::installed()?;
        let child = prepared.start()?;
        supervisor.track(&child);
        Ok(child)
    }

    pub(super) fn rollback(
        delivery: &BundledDelivery,
        root: &std::path::Path,
        instance: u64,
    ) -> io::Result<Self> {
        // The fallback owner already holds the journal writer. Never take a
        // second writer or lease while the predecessor is still serving.
        let app = root.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if root != app.join("kernels") {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (request, original) = rollback_input(delivery, instance)?;
        Self::reserve(Supervisor::prepare_service(request, original, app)?)
    }

    pub(super) fn bundled_budget(
        &self,
        delivery: &BundledDelivery,
        instance: u64,
    ) -> io::Result<()> {
        let (expected, original) = rollback_input(delivery, instance)?;
        self.budget(&expected, original)
    }

    pub(super) fn start_rollback(
        self,
        delivery: &BundledDelivery,
        instance: u64,
    ) -> io::Result<ManagedChild> {
        let prepared = self
            .pipe
            .into_inner()
            .map_err(|_lock| io::ErrorKind::Interrupted)?;
        if prepared.request != rollback_input(delivery, instance)?.0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        prepared.start()
    }

    pub(super) fn prepare(
        checked: &CheckedConfig,
        config: &AuditedConfig,
        instance: u64,
    ) -> io::Result<Self> {
        let root = checked.installation_root();
        let app = root.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if root != app.join("kernels")
            || !checked.checked_managed(config)
            || hosted_tun(config).is_none()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Self::reserve(Supervisor::prepare_service_managed(
            checked.identity(),
            config.bytes(),
            NonZeroU64::new(instance).ok_or(io::ErrorKind::InvalidInput)?,
            app,
        )?)
    }

    fn reserve(mut prepared: PreparedService) -> io::Result<Self> {
        let ticket = prepared.confirm(None, None)?;
        Ok(Self {
            pipe: Mutex::new(prepared),
            ticket,
        })
    }

    pub(crate) fn confirm(&self, standby: Option<&Self>) -> io::Result<()> {
        self.pipe
            .lock()
            .map_err(|_lock| io::ErrorKind::Interrupted)?
            .confirm(Some(self.ticket), standby.map(|old| old.ticket))?;
        Ok(())
    }

    pub(super) fn rollback_budget(
        &self,
        checked: &CheckedConfig,
        config: &AuditedConfig,
        instance: u64,
    ) -> io::Result<()> {
        let instance = NonZeroU64::new(instance).ok_or(io::ErrorKind::InvalidInput)?;
        let expected = StartCore::managed(instance, checked.identity(), config.bytes())
            .map_err(|_request| io::ErrorKind::InvalidData)?;
        if !checked.checked_managed(config) || hosted_tun(config).is_none() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.budget(&expected, config.bytes())
    }

    fn budget(&self, expected: &StartCore, original: &[u8]) -> io::Result<()> {
        let mut pipe = self
            .pipe
            .lock()
            .map_err(|_lock| io::ErrorKind::Interrupted)?;
        if &pipe.request != expected {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        super::service_rollback_budget(expected, self.ticket, pipe.confirmation(None), || {
            let text = std::str::from_utf8(original).map_err(|_utf8| io::ErrorKind::InvalidData)?;
            pipe.stage(text, Some(self.ticket))
        })
    }

    pub(super) fn start(
        self,
        supervisor: &Supervisor,
        mut checked: CheckedConfig,
        config: &AuditedConfig,
        owner: ProcessOwner,
    ) -> io::Result<ManagedChild> {
        let prepared = self
            .pipe
            .into_inner()
            .map_err(|_lock| io::ErrorKind::Interrupted)?;
        let instance = NonZeroU64::new(owner.run.instance).ok_or(io::ErrorKind::InvalidInput)?;
        let expected = StartCore::managed(instance, checked.identity(), config.bytes())
            .map_err(|_request| io::ErrorKind::InvalidData)?;
        if expected != prepared.request
            || expected.kernel != KernelKind::SingBox
            || !checked.checked_managed(config)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let plan = hosted_tun(config)
            .ok_or(io::ErrorKind::PermissionDenied)?
            .clone();
        // Revalidate the launch pins, but never execute a local command or
        // take a second lease: the service transfers it to the suspended child.
        let (_local, writer) = checked.run_command()?;
        let child = prepared.start()?;
        checked.release_launch_files();
        {
            let mut process = lock(&child.0);
            process.registration = Some(Registration {
                owner,
                kind: expected.kernel,
                output: None,
                exits: supervisor.exits.clone(),
            });
            process.checked = Some(Arc::new(checked));
            process.writer = Some(writer);
            process.delivery.tun = Some(Tunnel {
                owner,
                plan,
                device: None,
            });
        }
        supervisor.track(&child);
        tauri::async_runtime::spawn(monitor(Arc::downgrade(&child.0)));
        Ok(child)
    }
}
