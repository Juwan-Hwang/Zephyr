//! A reservation owns its original authenticated pipe until launch or drop.
//! Only the service can promote its private staged copy to a running process.
use super::{
    delivery::Tunnel, lock, monitor, ManagedChild, PreparedService, ProcessOwner, Registration,
    Supervisor,
};
use std::{
    io,
    num::NonZeroU64,
    sync::{Arc, Mutex},
};
use zephyr_kernel::{managed::AuditedConfig, KernelKind};
use zephyr_kernel_install::CheckedConfig;
use zephyr_service::protocol::StartCore;

pub(super) struct Hosted {
    pipe: Mutex<PreparedService>,
    ticket: NonZeroU64,
}

impl Hosted {
    pub(super) fn prepare(
        checked: &CheckedConfig,
        config: &AuditedConfig,
        instance: u64,
    ) -> io::Result<Self> {
        let root = checked.installation_root();
        let app = root.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if root != app.join("kernels")
            || !checked.checked_managed(config)
            || config.private_tun().is_none()
            || config.fake_ip_pool().is_some()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut prepared = Supervisor::prepare_service_managed(
            checked.identity(),
            config.bytes(),
            NonZeroU64::new(instance).ok_or(io::ErrorKind::InvalidInput)?,
            app,
        )?
        .ok_or(io::ErrorKind::PermissionDenied)?;
        let ticket = prepared.confirm(None, None)?;
        Ok(Self {
            pipe: Mutex::new(prepared),
            ticket,
        })
    }

    pub(super) fn confirm(&self, standby: Option<&Self>) -> io::Result<()> {
        self.pipe
            .lock()
            .map_err(|_lock| io::ErrorKind::Interrupted)?
            .confirm(Some(self.ticket), standby.map(|old| old.ticket))?;
        Ok(())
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
            || config.fake_ip_pool().is_some()
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let plan = config
            .private_tun()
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
