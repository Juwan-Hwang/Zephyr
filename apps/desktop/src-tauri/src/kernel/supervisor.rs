//! The holder of a child handle owns its lifetime. Candidates found by name
//! or path never gain the right to signal another process.
use super::state::RunRef;
use serde::Serialize;
#[cfg(windows)]
use std::os::windows::{io::AsRawHandle as _, process::ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::mpsc;
#[cfg(windows)]
use zephyr_kernel::BuildIdentity;
use zephyr_kernel::{ExitClass, Kernel, KernelKind};

#[cfg(any(windows, target_os = "macos"))]
struct ServiceProcess {
    #[cfg(windows)]
    process: std::os::windows::io::OwnedHandle,
    #[cfg(windows)]
    connection: zephyr_service::client::Connection,
    #[cfg(target_os = "macos")]
    connection: zephyr_service::darwin::Connection,
    #[cfg(target_os = "macos")]
    started_at: u64,
    request: zephyr_service::protocol::StartCore,
    pid: u32,
}

/// Closing this pipe before start discards only the staged snapshot.
#[cfg(any(windows, target_os = "macos"))]
struct PreparedService {
    #[cfg(windows)]
    connection: zephyr_service::client::Connection,
    #[cfg(target_os = "macos")]
    connection: zephyr_service::darwin::Connection,
    #[cfg(target_os = "macos")]
    witness: zephyr_kernel_install::recovery::HostWitness,
    #[cfg(target_os = "macos")]
    exe: std::path::PathBuf,
    request: zephyr_service::protocol::StartCore,
    kernels: std::path::PathBuf,
}

#[cfg(any(windows, target_os = "macos"))]
impl PreparedService {
    #[cfg(windows)]
    fn stage(&mut self, text: &str, rollback: Option<std::num::NonZeroU64>) -> std::io::Result<()> {
        use zephyr_kernel_install::ProviderFile;
        use zephyr_service::{client::ClientError, protocol::Request};
        let home = self.kernels.join(self.request.kernel.id()).join("host");
        let name = self.request.instance.to_string();
        std::fs::create_dir_all(&home)?;
        crate::core_manager::core::secure_io::write_file_secure_atomic(&home.join(&name), text)
            .map_err(std::io::Error::other)?;
        let file = ProviderFile::verify(&home, &name, self.request.delivery, &|| true)?;
        let request = match rollback {
            Some(ticket) => Request::ReprepareRollback {
                start: self.request.clone(),
                ticket,
            },
            None => Request::PrepareCore(self.request.clone()),
        };
        let response = self.connection.request(&request);
        if matches!(response, Ok(_) | Err(ClientError::Service { .. })) {
            file.retire_private(&home)?;
        }
        let reply = response.map_err(std::io::Error::other)?;
        if rollback.is_some() {
            service_confirmed(&self.request, rollback, None, &reply)?;
            Ok(())
        } else {
            service_prepared(&self.request, &reply)
        }
    }

    fn confirmation(
        &mut self,
        fallback: Option<std::num::NonZeroU64>,
    ) -> Result<zephyr_service::protocol::Response, zephyr_service::client_error::ClientError> {
        #[cfg(target_os = "macos")]
        self.witness
            .confirm(&self.kernels)
            .map_err(|_io| zephyr_service::client_error::ClientError::AccessDenied)?;
        self.connection
            .request(&zephyr_service::protocol::Request::ConfirmCore {
                start: self.request.clone(),
                fallback,
            })
    }

    fn confirm(
        &mut self,
        expected: Option<std::num::NonZeroU64>,
        fallback: Option<std::num::NonZeroU64>,
    ) -> std::io::Result<std::num::NonZeroU64> {
        let reply = self.confirmation(fallback).map_err(std::io::Error::other)?;
        service_confirmed(&self.request, expected, fallback, &reply)
    }

    #[cfg(windows)]
    fn start(mut self) -> std::io::Result<ManagedChild> {
        use zephyr_service::protocol::Request;
        let kernel = self.request.kernel;
        let instance = self.request.instance;
        let mut response = self
            .connection
            .request(&Request::StartCore(self.request.clone()))
            .map_err(std::io::Error::other)?;
        let (pid, process) = service_started(kernel, instance, &mut response, |handle| {
            use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
            // SAFETY: the authenticated service transfers one duplicated handle.
            unsafe { OwnedHandle::from_raw_handle(handle as *mut _) }
        })?;
        ManagedChild::from_service(self.connection, self.request, pid, process)
    }
}

#[cfg(any(windows, target_os = "macos"))]
enum ProcessHandle {
    Local(Child),
    Service(ServiceProcess),
}

#[cfg(not(any(windows, target_os = "macos")))]
type ProcessHandle = Child;

#[cfg(any(windows, target_os = "macos"))]
impl ProcessHandle {
    fn id(&self) -> u32 {
        match self {
            Self::Local(child) => child.id(),
            Self::Service(process) => process.pid,
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self {
            Self::Local(child) => child.try_wait(),
            #[cfg(target_os = "macos")]
            Self::Service(process) => process.try_wait(),
            #[cfg(windows)]
            Self::Service(process) => {
                use windows_sys::Win32::Foundation::STILL_ACTIVE;
                use windows_sys::Win32::System::Threading::GetExitCodeProcess;
                let mut code = 0_u32;
                // SAFETY: the duplicated handle is owned for the lifetime of this process.
                if unsafe { GetExitCodeProcess(process.process.as_raw_handle(), &mut code) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if code == STILL_ACTIVE as u32 {
                    Ok(None)
                } else {
                    Ok(Some(ExitStatus::from_raw(code)))
                }
            }
        }
    }

    fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Self::Local(child) => child.kill(),
            Self::Service(process) => {
                use zephyr_service::protocol::Request;
                let response = process
                    .connection
                    .request(&Request::StopCore {
                        instance: process.request.instance,
                    })
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                service_stopped(process.request.instance, &response)
            }
        }
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match self {
            Self::Local(child) => child.wait(),
            #[cfg(target_os = "macos")]
            Self::Service(process) => process
                .try_wait()?
                .ok_or_else(|| std::io::ErrorKind::WouldBlock.into()),
            #[cfg(windows)]
            Self::Service(process) => {
                use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
                use windows_sys::Win32::System::Threading::WaitForSingleObject;
                // SAFETY: the duplicated handle is a valid synchronization handle.
                if unsafe { WaitForSingleObject(process.process.as_raw_handle(), 5_000) }
                    != WAIT_OBJECT_0
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "service core did not stop",
                    ));
                }
                self.try_wait()?.ok_or_else(|| {
                    std::io::Error::other("service core exited without an exit status")
                })
            }
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
impl From<Child> for ProcessHandle {
    fn from(child: Child) -> Self {
        Self::Local(child)
    }
}
use zephyr_kernel_install::{BundledPool, BundledWriter, CheckedConfig, RuntimeLease};

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub mod bundled;
#[cfg(target_os = "linux")]
pub(crate) mod comparison;
#[cfg(any(test, target_os = "macos"))]
mod darwin;
#[cfg(target_os = "macos")]
mod darwin_host;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
mod delivery;
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod extension_tests;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub mod federation;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) mod foreground;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub mod idle;
#[cfg(any(windows, test))]
mod ip_helper;
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(any(windows, target_os = "macos", test))]
mod listeners;
#[cfg(target_os = "macos")]
pub mod macos_root;
#[cfg(all(test, target_os = "linux"))]
mod memory;
pub mod native;
pub(crate) mod network;
pub mod observe;
mod ordinary;
pub(crate) mod output;
pub(crate) mod pool;
#[cfg(any(windows, target_os = "macos"))]
pub(crate) mod privileged;
#[cfg(any(test, target_os = "macos"))]
pub(crate) mod receipt;
pub mod recovery;
pub mod retry;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod routed;
#[cfg(target_os = "linux")]
pub mod signal;
#[cfg(any(windows, target_os = "macos", test))]
mod tun;
#[cfg(any(windows, target_os = "macos"))]
pub(crate) use tun::changes::defer as defer_device_change;
#[cfg(unix)]
mod unix;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "macos")]
use darwin::owns_listeners;
#[cfg(target_os = "linux")]
use linux::owns_listeners;
#[cfg(windows)]
use windows::owns_listeners;

/// Native start token (Linux boot ticks, macOS microseconds, Windows FILETIME).
/// Without a token only the original handle is usable, never a numeric PID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnedPid {
    pub pid: u32,
    pub started_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessRole {
    Primary,
    Candidate,
    Probe,
    Helper,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ProcessOwner {
    pub run: RunRef,
    pub operation: u64,
    pub role: ProcessRole,
}

impl ProcessOwner {
    pub(crate) fn primary(instance: u64) -> Self {
        Self {
            run: RunRef::new(instance, 0),
            operation: instance,
            role: ProcessRole::Primary,
        }
    }
}

/// Only fields needed for diagnostics go to the `WebView`. A log tail can
/// contain credentials and stays local even after exit.
#[derive(Clone, Debug, Serialize)]
pub struct ExitReport {
    pub kind: KernelKind,
    pub owner: ProcessOwner,
    pub code: Option<i32>,
    pub class: ExitClass,
    pub requested: bool,
    #[serde(skip)]
    pub process: Option<OwnedPid>,
}

struct PendingExit {
    report: ExitReport,
    output: Option<output::Capture>,
}

impl PendingExit {
    async fn classified(mut self) -> ExitReport {
        if let Some(capture) = self.output {
            self.report.class = capture
                .report(self.report.code, self.report.requested)
                .await;
        }
        self.report
    }
}

struct Registration {
    owner: ProcessOwner,
    kind: KernelKind,
    output: Option<output::Capture>,
    exits: mpsc::UnboundedSender<PendingExit>,
}

type Extension = (Registration, CheckedConfig, RuntimeLease);

// A dropped queue entry never reached Command::spawn. Once a child exists
// the reservation follows its handle even if the reply channel is gone.
#[derive(Default)]
struct UnsentPool(Option<BundledWriter>);

impl Drop for UnsentPool {
    fn drop(&mut self) {
        if let Some(writer) = self.0.take() {
            let _ = writer.unsent();
        }
    }
}

struct Process {
    child: ProcessHandle,
    identity: Option<OwnedPid>,
    ordinary: Option<Arc<ordinary::Evidence>>,
    registration: Option<Registration>,
    // Keep the directory and full build pinned until the child has stopped,
    // even if start was cancelled while the monitor held the process lock.
    checked: Option<Arc<CheckedConfig>>,
    #[cfg(target_os = "linux")]
    probe: Option<comparison::Lease>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    routed: Option<Arc<routed::Control>>,
    writer: Option<RuntimeLease>,
    pool: Option<BundledWriter>,
    // Only the rollback launcher may replace the fixed final -f operand.
    // Keep that exact argument for later ownership checks after cleanup.
    recovery_file: Option<std::ffi::OsString>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    delivery: delivery::Delivery,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    bridge: Option<federation::LiveBridge>,
    requested: bool,
}

impl Process {
    #[cfg(any(windows, target_os = "macos", test))]
    const fn local(&self) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        {
            matches!(self.child, ProcessHandle::Local(_))
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            true
        }
    }

    fn bundled_current(&mut self, run: RunRef) -> bool {
        !self.requested
            && self.checked.is_none()
            && self.registration.as_ref().is_some_and(|r| {
                r.kind == Kernel::default().kind()
                    && r.owner.role == ProcessRole::Primary
                    && r.owner.run == run
            })
            && matches!(self.try_wait(), Ok(None))
    }

    fn publish(&mut self, status: ExitStatus) {
        // Taking the registration gives the monitor, liveness queries and
        // synchronous stop one shared delivery point, whichever reaps first.
        if let (true, Some(checked), Some(writer)) = (status.success(), &self.checked, &self.writer)
        {
            // The durable active marker blocks reuse if sealing fails. An
            // abnormal exit cannot attest that the last mappings were flushed.
            let _ = checked.finish_runtime_cache(writer);
        }
        if let Some(writer) = self.pool.take() {
            if status.success() {
                // The kernel flushes the mapping database on normal shutdown.
                // A failed seal keeps the original active receipt in place.
                let _ = writer.finish();
            }
        }
        // Release the Windows deny-delete handle and its candidate link
        // before the profile writer is available to a replacement process.
        #[cfg(windows)]
        {
            self.checked = None;
        }
        self.writer = None;
        self.ordinary = None;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.routed = None;
        }
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            self.bridge = None;
        }
        #[cfg(target_os = "linux")]
        {
            // The pidfd monitor may still hold the process Arc after wait().
            // Retire the probe home and permit before publishing this exit.
            self.probe = None;
        }
        if let Some(reg) = self.registration.take() {
            let code = status.code();
            // The Darwin host attests exit, not the child's actual wait status.
            #[cfg(target_os = "macos")]
            let code = code.filter(|_| self.local());
            let _ = reg.exits.send(PendingExit {
                report: ExitReport {
                    kind: reg.kind,
                    owner: reg.owner,
                    code,
                    class: ExitClass::Unknown,
                    requested: self.requested,
                    process: self.identity,
                },
                output: reg.output,
            });
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let result = self.child.try_wait()?;
        if let Some(status) = result {
            self.publish(status);
        }
        Ok(result)
    }

    fn stop(&mut self, graceful: bool) -> std::io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        self.requested = true;
        #[cfg(any(windows, target_os = "macos"))]
        let retired = self.delivery.tun.as_ref().and_then(tun::changes::retiring);
        #[cfg(all(unix, not(target_os = "macos")))]
        let signalled = graceful && unix::request_stop(&self.child);
        #[cfg(target_os = "macos")]
        let signalled = graceful
            && matches!(&self.child, ProcessHandle::Local(child) if unix::request_stop(child));
        #[cfg(unix)]
        if signalled {
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            #[cfg(target_os = "linux")]
            linux::wait_for_exit(
                self.child.id(),
                deadline.saturating_duration_since(std::time::Instant::now()),
            );
            let mut pause = Duration::from_millis(2);
            loop {
                if self.try_wait()?.is_some() {
                    return Ok(());
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(pause.min(remaining));
                pause = (pause * 2).min(Duration::from_millis(50));
            }
        }
        #[cfg(not(unix))]
        let _ = graceful;
        // Never signal a numeric PID after an ambiguous wait or after reaping.
        if let Err(error) = self.child.kill() {
            if self.try_wait()?.is_none() {
                return Err(error);
            }
        } else {
            let status = self.child.wait()?;
            self.publish(status);
        }
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(confirm) = retired {
            confirm();
        }
        Ok(())
    }
}

/// Dropping a cancelled start must not leave an unmanaged kernel running.
impl Drop for Process {
    fn drop(&mut self) {
        // A rejected commit can drop a running candidate before publication.
        // Give its mapping writer the same bounded flush as normal retirement;
        // only a successful exit in publish() can seal the database for reuse.
        let graceful = self.pool.is_some()
            || self
                .writer
                .as_ref()
                .is_some_and(RuntimeLease::holds_database);
        let _ = self.stop(graceful);
    }
}

pub struct ManagedChild(Arc<Mutex<Process>>);

/// A stop may block on the service pipe. Keep the published child in its
/// slot and give the worker only the ability to stop that exact process.
#[cfg(any(windows, target_os = "macos", test))]
pub(crate) struct ChildStop(Arc<Mutex<Process>>);

#[cfg(any(windows, target_os = "macos", test))]
impl ChildStop {
    pub(crate) fn owns(&self, child: &ManagedChild) -> bool {
        Arc::ptr_eq(&self.0, &child.0)
    }

    pub(crate) fn execute(&self) -> std::io::Result<()> {
        lock(&self.0).stop(true)
    }
}

impl From<Child> for ManagedChild {
    fn from(child: Child) -> Self {
        #[cfg(target_os = "linux")]
        let identity = linux::identity(child.id());
        #[cfg(target_os = "macos")]
        let identity = macos_root::identity(child.id());
        #[cfg(target_os = "windows")]
        let identity = windows::identity(&child);
        #[cfg(any(windows, target_os = "macos"))]
        let handle = ProcessHandle::from(child);
        #[cfg(not(any(windows, target_os = "macos")))]
        let handle = child;
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        let identity = None;
        Self(Arc::new(Mutex::new(Process {
            child: handle,
            identity,
            ordinary: None,
            registration: None,
            checked: None,
            #[cfg(target_os = "linux")]
            probe: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            routed: None,
            writer: None,
            pool: None,
            recovery_file: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            delivery: delivery::Delivery::default(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            bridge: None,
            requested: false,
        })))
    }
}

#[cfg(any(windows, target_os = "macos", test))]
fn service_prepared(
    expected: &zephyr_service::protocol::StartCore,
    reply: &zephyr_service::protocol::Response,
) -> std::io::Result<()> {
    if matches!(reply, zephyr_service::protocol::Response::Prepared(actual) if actual == expected) {
        Ok(())
    } else {
        Err(std::io::ErrorKind::InvalidData.into())
    }
}

#[cfg(any(windows, target_os = "macos", test))]
fn service_confirmed(
    request: &zephyr_service::protocol::StartCore,
    expected: Option<std::num::NonZeroU64>,
    fallback: Option<std::num::NonZeroU64>,
    reply: &zephyr_service::protocol::Response,
) -> std::io::Result<std::num::NonZeroU64> {
    if let zephyr_service::protocol::Response::Confirmed { start, ticket } = reply {
        if start == request
            && expected.is_none_or(|old| old == *ticket)
            && fallback != Some(*ticket)
        {
            return Ok(*ticket);
        }
    }
    Err(std::io::ErrorKind::InvalidData.into())
}

#[cfg(any(windows, target_os = "macos", test))]
fn service_rollback_budget(
    expected: &zephyr_service::protocol::StartCore,
    ticket: std::num::NonZeroU64,
    reply: Result<zephyr_service::protocol::Response, zephyr_service::client_error::ClientError>,
    restage: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    use zephyr_service::{client_error::ClientError, protocol::ErrorCode};
    match reply {
        Ok(response) => service_confirmed(expected, Some(ticket), None, &response).map(|_| ()),
        // Only the original service can distinguish a short budget from a
        // revoked admission. Never reconnect or retry a transport error.
        Err(ClientError::Service {
            code: ErrorCode::Occupied,
        }) => restage(),
        Err(error) => Err(std::io::Error::other(error)),
    }
}

#[cfg(any(windows, target_os = "macos", test))]
fn service_stopped(
    expected: std::num::NonZeroU64,
    reply: &zephyr_service::protocol::Response,
) -> std::io::Result<()> {
    use zephyr_service::protocol::Response;
    if matches!(reply, Response::Stopped { instance, .. } if *instance == expected) {
        Ok(())
    } else {
        Err(std::io::ErrorKind::InvalidData.into())
    }
}

#[cfg(any(windows, target_os = "macos", test))]
fn service_started<H>(
    expected: KernelKind,
    instance: std::num::NonZeroU64,
    reply: &mut zephyr_service::protocol::Response,
    take_handle: impl FnOnce(usize) -> H,
) -> std::io::Result<(u32, H)> {
    use std::io::ErrorKind::InvalidData;
    let zephyr_service::protocol::Response::Started {
        kernel,
        instance: started,
        pid,
        process_handle,
    } = reply
    else {
        return Err(InvalidData.into());
    };
    let raw = usize::try_from(std::mem::take(process_handle)).map_err(|_overflow| InvalidData)?;
    if raw == 0 || raw == usize::MAX {
        return Err(InvalidData.into());
    }
    // A mismatched reply still transferred a handle to this client.
    let process = take_handle(raw);
    if *kernel != expected || *started != instance || *pid == 0 {
        return Err(InvalidData.into());
    }
    Ok((*pid, process))
}

#[cfg(windows)]
impl ManagedChild {
    /// Adopt the process handle duplicated by the trusted TUN service. The
    /// connection remains owned by the child so dropping it stops the core.
    fn from_service(
        connection: zephyr_service::client::Connection,
        request: zephyr_service::protocol::StartCore,
        pid: u32,
        process: std::os::windows::io::OwnedHandle,
    ) -> std::io::Result<Self> {
        use std::os::windows::io::AsRawHandle as _;
        let identity = windows::identity_handle(process.as_raw_handle(), pid).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "service process identity could not be verified",
            )
        })?;
        Ok(Self(Arc::new(Mutex::new(Process {
            child: ProcessHandle::Service(ServiceProcess {
                process,
                connection,
                request,
                pid,
            }),
            identity: Some(identity),
            ordinary: None,
            bridge: None,
            recovery_file: None,
            delivery: delivery::Delivery::default(),
            registration: None,
            checked: None,
            writer: None,
            pool: None,
            requested: false,
        }))))
    }
}

/// An unavailable service cannot authorize a local TUN launch.
#[cfg(any(windows, test))]
fn service_attempt<C, T>(
    connection: Result<C, zephyr_service::client_error::ClientError>,
    submit: impl FnOnce(C) -> std::io::Result<T>,
) -> std::io::Result<T> {
    submit(connection.map_err(std::io::Error::other)?)
}

#[cfg(test)]
#[test]
fn service_preparation_requires_the_exact_build_and_delivery() {
    use zephyr_service::protocol::{Response, StartCore};
    let expected = StartCore {
        kernel: KernelKind::SingBox,
        instance: std::num::NonZeroU64::MIN,
        build: [1; 32],
        delivery: [2; 32],
        startup: zephyr_service::protocol::Startup::Delivered,
    };
    assert!(service_prepared(&expected, &Response::Prepared(expected.clone())).is_ok());
    let ticket = std::num::NonZeroU64::MIN;
    let other = std::num::NonZeroU64::MAX;
    let confirmed = Response::Confirmed {
        start: expected.clone(),
        ticket,
    };
    assert_eq!(
        service_confirmed(&expected, None, None, &confirmed).ok(),
        Some(ticket)
    );
    assert!(service_confirmed(&expected, Some(ticket), Some(other), &confirmed).is_ok());
    assert!(service_confirmed(&expected, Some(other), None, &confirmed).is_err());
    assert!(service_confirmed(&expected, None, Some(ticket), &confirmed).is_err());
    for changed in [
        StartCore {
            startup: zephyr_service::protocol::Startup::ControllerOnly([5; 32]),
            ..expected
        },
        StartCore {
            build: [3; 32],
            ..expected
        },
        StartCore {
            delivery: [4; 32],
            ..expected
        },
        StartCore {
            kernel: KernelKind::Mihomo,
            ..expected
        },
        StartCore {
            instance: std::num::NonZeroU64::MAX,
            ..expected
        },
    ] {
        assert!(service_confirmed(&changed, Some(ticket), None, &confirmed).is_err());
        assert!(service_prepared(&expected, &Response::Prepared(changed)).is_err());
    }
    assert!(service_prepared(&expected, &Response::Status { running: None }).is_err());
}

#[cfg(test)]
#[test]
fn service_rollback_only_restages_an_explicit_budget_refusal() {
    use std::num::NonZeroU64;
    use zephyr_service::{
        client_error::ClientError,
        protocol::{ErrorCode, Response, StartCore},
    };
    let ticket = NonZeroU64::MIN;
    let request = StartCore {
        kernel: KernelKind::SingBox,
        instance: NonZeroU64::MAX,
        build: [1; 32],
        delivery: [2; 32],
        startup: zephyr_service::protocol::Startup::Delivered,
    };
    let calls = std::cell::Cell::new(0);
    let check = |reply| {
        service_rollback_budget(&request, ticket, reply, || {
            calls.set(calls.get() + 1);
            Err(std::io::ErrorKind::PermissionDenied.into())
        })
    };
    let confirmed = |ticket| {
        Ok(Response::Confirmed {
            start: request.clone(),
            ticket,
        })
    };
    assert!(check(confirmed(ticket)).is_ok());
    assert!(check(confirmed(NonZeroU64::MAX)).is_err());
    for error in [
        ClientError::TimedOut {
            step: "confirm_core",
        },
        ClientError::Io("broken pipe".into()),
        ClientError::Service {
            code: ErrorCode::NotAuthorized,
        },
        ClientError::Service {
            code: ErrorCode::InvalidRequest,
        },
    ] {
        assert!(check(Err(error)).is_err());
    }
    assert_eq!(calls.get(), 0);
    assert!(check(Err(ClientError::Service {
        code: ErrorCode::Occupied
    }))
    .is_err());
    assert_eq!(calls.get(), 1);
}

#[cfg(test)]
#[test]
fn service_receipts_are_scoped_to_the_requested_family_and_generation() {
    use std::num::NonZeroU64;
    use zephyr_kernel::KernelKind::{Mihomo, SingBox};
    use zephyr_service::protocol::Response;
    let current = NonZeroU64::MIN;
    let other = NonZeroU64::MAX;
    let handle = Arc::new(());
    let adopted = std::cell::Cell::new(0);
    let started = |kernel, instance, pid, process_handle| Response::Started {
        kernel,
        instance,
        pid,
        process_handle,
    };
    let stopped = |instance| Response::Stopped {
        instance,
        was_running: true,
    };
    let take = |raw| {
        assert_eq!(raw, 17);
        adopted.set(adopted.get() + 1);
        Arc::clone(&handle)
    };
    for (mut reply, transferred) in [
        (started(Mihomo, current, 42, 17), 1),
        (started(SingBox, other, 42, 17), 1),
        (started(SingBox, current, 0, 17), 1),
        (started(SingBox, current, 42, 0), 0),
        (started(SingBox, current, 42, u64::MAX), 0),
        (stopped(current), 0),
    ] {
        assert!(service_attempt(Ok(()), |()| service_started(
            SingBox, current, &mut reply, take
        ))
        .is_err());
        assert_eq!(adopted.take(), transferred);
        assert_eq!(Arc::strong_count(&handle), 1);
    }
    let mut reply = started(SingBox, current, 42, 17);
    assert!(service_stopped(current, &reply).is_err());
    let owned = service_started(SingBox, current, &mut reply, take).unwrap();
    assert!(service_started(SingBox, current, &mut reply, take).is_err());
    assert_eq!(adopted.get(), 1);
    assert_eq!(owned.0, 42);
    assert_eq!(Arc::strong_count(&handle), 2);
    drop(owned);
    assert_eq!(Arc::strong_count(&handle), 1);
    assert!(service_stopped(current, &stopped(other)).is_err());
    assert!(service_stopped(current, &stopped(current)).is_ok());
}

#[cfg(test)]
#[test]
fn service_start_rejects_unavailability_and_submission_failure() {
    use std::io::{Error, ErrorKind};
    use zephyr_service::client_error::ClientError;
    let unavailable = service_attempt(Err(ClientError::NotInstalled), |(): ()| Ok(1));
    assert!(unavailable.is_err());
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::TimedOut,
        ErrorKind::BrokenPipe,
        ErrorKind::NotConnected,
        ErrorKind::Other,
    ] {
        let outcome = service_attempt(Ok(()), |()| Err::<u8, _>(Error::from(kind)));
        assert!(outcome.is_err_and(|error| error.kind() == kind));
    }
    assert!(matches!(service_attempt(Ok(42), Ok), Ok(42)));
}

impl OwnedPid {
    /// Recheck both the native launch token and root ownership. A reused
    /// numeric PID cannot continue a privileged controller challenge.
    #[cfg(target_os = "macos")]
    pub(in crate::kernel) fn current_root(self) -> bool {
        macos_root::process_info(self.pid) == Some((self, 0))
    }

    /// Open a fresh connection without sending application data until the
    /// established endpoint belongs to this exact process. Never wait on the
    /// process mutex across I/O, or extend the caller's readiness budget.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) async fn connect_loopback(
        self,
        port: u16,
        deadline: tokio::time::Instant,
    ) -> Option<tokio::net::TcpStream> {
        #[cfg(target_os = "macos")]
        use darwin::owns_peer;
        #[cfg(target_os = "linux")]
        use linux::owns_peer;
        use std::net::Ipv4Addr;
        #[cfg(windows)]
        use windows::owns_peer;
        if port == 0 {
            return None;
        }
        tokio::time::timeout_at(deadline, async {
            let stream = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .ok()?;
            let local = stream.local_addr().ok()?;
            if local.ip() != Ipv4Addr::LOCALHOST {
                return None;
            }
            // connect can complete before the peer dequeues the socket.
            for wait_ms in [0, 5, 20] {
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
                if tokio::task::spawn_blocking(move || owns_peer(self, port, local.port()))
                    .await
                    .ok()?
                {
                    return Some(stream);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
    }
}

/// Read-only weak reference to one primary generation. Never extend a child
/// lifetime across a controller request, or use a discovered PID as authority.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
#[derive(Clone)]
pub(crate) struct PrimaryPeer {
    process: Weak<Mutex<Process>>,
    run: RunRef,
    #[cfg(target_os = "macos")]
    privileged: Option<OwnedPid>,
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl PrimaryPeer {
    #[cfg(target_os = "macos")]
    pub(crate) const fn privileged(run: RunRef, owner: OwnedPid) -> Self {
        Self {
            process: Weak::new(),
            run,
            privileged: Some(owner),
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) async fn attested(&self) -> bool {
        let Some(owner) = self.privileged else {
            return true;
        };
        receipt::confirms(
            Some(owner),
            crate::core_manager::core::tun_manager::current_root().await,
        )
    }

    pub(crate) fn owns_child(&self, child: &ManagedChild) -> bool {
        self.process.ptr_eq(&Arc::downgrade(&child.0)) && child.bundled_current(self.run)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn owns_root(&self, owner: Option<OwnedPid>) -> bool {
        receipt::confirms(self.privileged, owner) && self.current()
    }

    pub(crate) fn current(&self) -> bool {
        #[cfg(target_os = "macos")]
        if let Some(owner) = self.privileged {
            // The caller checks the published RunRef and controller on each
            // send. The root receipt is checked outside the state mutex.
            return owner.current_root();
        }
        self.process.upgrade().is_some_and(|handle| {
            handle.try_lock().is_ok_and(|mut process| {
                if process.delivery.frozen() {
                    return false;
                }
                !process.requested
                    // Only the managed Clash dialect can use this transport.
                    // Native controllers and local RPCs have separate authority.
                    && process.checked.as_ref().is_none_or(|c| {
                        c.identity().kind == KernelKind::SingBox && c.native_probes().is_none()
                    })
                    && process.registration.as_ref().is_some_and(|r| {
                        r.owner.role == ProcessRole::Primary && r.owner.run == self.run
                    })
                    && matches!(process.try_wait(), Ok(None))
            })
        })
    }

    pub(crate) async fn connect(
        &self,
        port: u16,
        deadline: tokio::time::Instant,
    ) -> Option<tokio::net::TcpStream> {
        if !self.current() {
            return None;
        }
        #[cfg(target_os = "macos")]
        if let Some(owner) = self.privileged {
            return owner.connect_loopback(port, deadline).await;
        }
        ManagedChild(self.process.upgrade()?)
            .connect_loopback(port, deadline)
            .await
    }
}

impl ManagedChild {
    /// Nonblocking invalidation hint for the webview heartbeat. The monitor
    /// removes the registration on exit. Only a session read may authorize I/O.
    pub(crate) fn primary_registered(&self, run: RunRef) -> Option<bool> {
        let process = self.0.try_lock().ok()?;
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if process.delivery.frozen() {
            return Some(false);
        }
        Some(
            !process.requested
                && process.registration.as_ref().is_some_and(|registration| {
                    registration.owner.role == ProcessRole::Primary && registration.owner.run == run
                }),
        )
    }

    /// A live handle for the exact published primary. Do not infer ownership
    /// from the last port, a previous PID or an auxiliary process.
    pub(crate) fn bundled_current(&self, run: RunRef) -> bool {
        self.0
            .lock()
            .is_ok_and(|mut process| process.bundled_current(run))
    }

    #[cfg(any(windows, target_os = "macos", test))]
    pub(crate) fn is_local(&self) -> Option<bool> {
        self.0.try_lock().ok().map(|process| process.local())
    }

    /// A service launch authorizes only its sealed delivery, never a file PUT.
    #[cfg(any(windows, target_os = "macos", test))]
    pub(crate) fn local_writer(&self, run: RunRef) -> bool {
        self.0
            .try_lock()
            .is_ok_and(|mut process| process.local() && process.bundled_current(run))
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn primary_peer(&self, run: RunRef) -> PrimaryPeer {
        PrimaryPeer {
            process: Arc::downgrade(&self.0),
            run,
            #[cfg(target_os = "macos")]
            privileged: None,
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub async fn connect_loopback(
        &self,
        port: u16,
        deadline: tokio::time::Instant,
    ) -> Option<tokio::net::TcpStream> {
        let owner = self.0.try_lock().ok()?.identity?;
        let stream = owner.connect_loopback(port, deadline).await?;
        let mut process = self.0.try_lock().ok()?;
        let live = !process.requested && process.try_wait().ok()?.is_none();
        drop(process);
        live.then_some(stream)
    }

    pub fn try_wait(&self) -> std::io::Result<Option<ExitStatus>> {
        lock(&self.0).try_wait()
    }

    /// The foreground mutex may be held here. Never wait for a concurrent
    /// service stop, and never interpret contention as proof of an exit.
    pub(crate) fn poll_exit(&self) -> std::io::Result<bool> {
        let mut process = self.0.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => std::io::ErrorKind::WouldBlock,
            std::sync::TryLockError::Poisoned(_) => std::io::ErrorKind::Interrupted,
        })?;
        Ok(process.try_wait()?.is_some())
    }

    #[cfg(any(windows, target_os = "macos", test))]
    pub(crate) fn stop_request(&self) -> ChildStop {
        ChildStop(Arc::clone(&self.0))
    }
    pub fn terminate(self) -> std::io::Result<()> {
        let result = lock(&self.0).stop(true);
        drop(self);
        result
    }
    pub(crate) fn identity(&self) -> Option<OwnedPid> {
        lock(&self.0).identity
    }
    pub(crate) fn update_run(&self, run: RunRef) {
        let mut process = lock(&self.0);
        // Checked extensions advance only with a proof of the new generation.
        if process.checked.is_some() {
            return;
        }
        if let Some(reg) = &mut process.registration {
            let current = reg.owner.run;
            if current.session == run.session
                && current.instance == run.instance
                && current.apply < run.apply
            {
                reg.owner.run = run;
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                {
                    process.bridge = None;
                }
            }
        }
    }
}

fn lock<T>(state: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// The monitor briefly owns the child while polling. A panic hook, however,
// might be running on the very thread that holds this lock.
fn exit_lock<T>(
    state: &Mutex<T>,
    deadline: std::time::Instant,
) -> Option<std::sync::MutexGuard<'_, T>> {
    loop {
        match state.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(error)) => return Some(error.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
                std::thread::sleep(remaining.min(Duration::from_millis(2)));
            }
        }
    }
}

struct TrackedChild {
    process: Weak<Mutex<Process>>,
    #[cfg(windows)]
    service: Option<OwnedPid>,
}

type ChildRegistry = Mutex<Vec<TrackedChild>>;

#[derive(Clone)]
pub struct Supervisor {
    children: Arc<ChildRegistry>,
    exits: mpsc::UnboundedSender<PendingExit>,
    #[cfg(all(test, target_os = "linux"))]
    first_helper_ready: Arc<OnceLock<(tokio::time::Instant, tokio::time::Instant)>>,
    #[cfg(all(test, target_os = "linux"))]
    first_helper_spawned: Arc<OnceLock<tokio::time::Instant>>,
    #[cfg(all(test, target_os = "linux"))]
    stall_first_helper: Option<Arc<tokio::sync::Notify>>,
}

static SUPERVISOR: OnceLock<Supervisor> = OnceLock::new();

impl Supervisor {
    fn channel() -> (Self, mpsc::UnboundedReceiver<PendingExit>) {
        let (exits, rx) = mpsc::unbounded_channel();
        (
            Self {
                children: Arc::default(),
                exits,
                #[cfg(all(test, target_os = "linux"))]
                first_helper_ready: Arc::default(),
                #[cfg(all(test, target_os = "linux"))]
                first_helper_spawned: Arc::default(),
                #[cfg(all(test, target_os = "linux"))]
                stall_first_helper: None,
            },
            rx,
        )
    }

    pub(crate) fn install(app: &tauri::AppHandle) {
        let (supervisor, mut rx) = Self::channel();
        if SUPERVISOR.set(supervisor).is_err() {
            return;
        }
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(exit) = rx.recv().await {
                // Never delay recovery or a second exit on an inherited pipe writer.
                crate::kernel::prepared::native::exit::dispatch(&handle, &exit.report);
                let target = handle.clone();
                tauri::async_runtime::spawn(async move {
                    let report = exit.classified().await;
                    crate::backend_event::emit_to_main(&target, "kernel-exited", report);
                });
            }
        });
    }

    fn configure(cmd: &mut Command) {
        #[cfg(unix)]
        unix::configure(cmd);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(crate::core_manager::CREATE_NO_WINDOW);
        }
    }

    fn create_child(
        mut command: Command,
        extension: Option<Extension>,
        mut reservation: UnsentPool,
    ) -> std::io::Result<ManagedChild> {
        Self::configure(&mut command);
        let ordinary = if extension.is_none() {
            ordinary::Evidence::capture(&command)
        } else {
            None
        };
        let child = match &extension {
            Some((_, checked, _)) => checked.spawn_prepared(&mut command)?,
            None => command.spawn()?,
        };
        let pool = reservation.0.take();
        #[cfg(target_os = "windows")]
        crate::core_manager::core::core_process::assign_core_to_job(&child);
        let managed = ManagedChild::from(child);
        {
            let mut process = lock(&managed.0);
            process.pool = pool;
            process.ordinary = ordinary.map(Arc::new);
        }
        if let Some((registration, mut checked, writer)) = extension {
            checked.release_launch_files();
            let mut process = lock(&managed.0);
            process.registration = Some(registration);
            process.checked = Some(Arc::new(checked));
            process.writer = Some(writer);
        }
        Ok(managed)
    }

    fn launch(
        command: Command,
        extension: Option<Extension>,
        reservation: UnsentPool,
    ) -> std::io::Result<ManagedChild> {
        #[cfg(target_os = "linux")]
        {
            linux::launch(command, extension, reservation)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::create_child(command, extension, reservation)
        }
    }

    pub(crate) fn spawn(command: Command) -> std::io::Result<ManagedChild> {
        Self::spawn_bundled(command, None)
    }

    pub(crate) fn spawn_bundled(
        command: Command,
        pool: Option<&BundledPool>,
    ) -> std::io::Result<ManagedChild> {
        let reservation = UnsentPool(pool.map(BundledPool::reserve).transpose()?);
        let managed = Self::launch(command, None, reservation)?;
        if let Some(supervisor) = SUPERVISOR.get() {
            supervisor.track(&managed);
        }
        Ok(managed)
    }

    /// The host chooses all paths and verifies its own pins. A timeout leaves
    /// the private handoff file in place: the service may still be reading it.
    #[cfg(windows)]
    fn prepare_service_managed(
        identity: &BuildIdentity,
        config: &[u8],
        instance: std::num::NonZeroU64,
        app_data_dir: &Path,
    ) -> std::io::Result<PreparedService> {
        let request = zephyr_service::protocol::StartCore::managed(instance, identity, config)
            .map_err(|error| std::io::Error::other(error.as_str()))?;
        Self::prepare_service(request, config, app_data_dir)
    }

    #[cfg(windows)]
    fn prepare_service(
        request: zephyr_service::protocol::StartCore,
        config: &[u8],
        app_data_dir: &Path,
    ) -> std::io::Result<PreparedService> {
        use zephyr_service::client::{ClientError, Connection};
        use zephyr_service::protocol::APP_IDENTIFIER;

        let Some(roaming) = std::env::var_os("APPDATA") else {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        };
        if app_data_dir != Path::new(&roaming).join(APP_IDENTIFIER) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        if !matches!(request.kernel, KernelKind::Mihomo | KernelKind::SingBox) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "unsupported TUN service kernel",
            ));
        }
        let text = std::str::from_utf8(config).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("checked managed config is not UTF-8: {error}"),
            )
        })?;
        let connection = match Connection::open() {
            Err(ClientError::NotRunning) => {
                zephyr_service::win::start_service(Duration::from_secs(10)).map_err(|code| {
                    std::io::Error::from_raw_os_error(i32::try_from(code).unwrap_or(-1))
                })?;
                Connection::open()
            }
            other => other,
        };
        service_attempt(connection, |connection| {
            let mut prepared = PreparedService {
                connection,
                request,
                kernels: app_data_dir.join("kernels"),
            };
            prepared.stage(text, None)?;
            Ok(prepared)
        })
    }

    pub(crate) fn installed() -> std::io::Result<&'static Self> {
        SUPERVISOR
            .get()
            .ok_or_else(|| std::io::Error::other("kernel supervisor not installed"))
    }

    /// Start only an externally checked extension, never a pending reload.
    /// Run on the blocking pool: launch revalidates the build and attachments.
    /// This establishes process ownership, not readiness or active status.
    pub fn spawn_checked(
        checked: CheckedConfig,
        owner: ProcessOwner,
    ) -> std::io::Result<ManagedChild> {
        Self::installed()?.monitored(checked, owner)
    }

    fn monitored(
        &self,
        checked: CheckedConfig,
        owner: ProcessOwner,
    ) -> std::io::Result<ManagedChild> {
        let child = self.start_checked(checked, owner)?;
        tauri::async_runtime::spawn(monitor(Arc::downgrade(&child.0)));
        Ok(child)
    }

    fn start_checked(
        &self,
        mut checked: CheckedConfig,
        owner: ProcessOwner,
    ) -> std::io::Result<ManagedChild> {
        if checked.is_helper() != (owner.role == ProcessRole::Helper) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let (command, writer) = if owner.role == ProcessRole::Primary {
            checked.primary_command()?
        } else {
            checked.run_command()?
        };
        let registration = Registration {
            owner,
            kind: checked.identity().kind,
            output: None,
            exits: self.exits.clone(),
        };
        let child = Self::launch(
            command,
            Some((registration, checked, writer)),
            UnsentPool::default(),
        )?;
        self.track(&child);
        Ok(child)
    }

    pub(crate) fn publish(
        child: &ManagedChild,
        owner: ProcessOwner,
        kernel: Kernel,
        capture: output::Capture,
    ) {
        if let Some(supervisor) = SUPERVISOR.get() {
            supervisor.register(child, owner, kernel, Some(capture));
            tauri::async_runtime::spawn(monitor(Arc::downgrade(&child.0)));
        }
    }

    fn register(
        &self,
        child: &ManagedChild,
        owner: ProcessOwner,
        kernel: Kernel,
        output: Option<output::Capture>,
    ) {
        lock(&child.0).registration = Some(Registration {
            owner,
            kind: kernel.kind(),
            output,
            exits: self.exits.clone(),
        });
    }

    fn track(&self, child: &ManagedChild) {
        #[cfg(windows)]
        let service = {
            let process = lock(&child.0);
            match &process.child {
                ProcessHandle::Service(_) => process.identity,
                ProcessHandle::Local(_) => None,
            }
        };
        let mut children = lock(&self.children);
        children.retain(|entry| entry.process.strong_count() != 0);
        children.push(TrackedChild {
            process: Arc::downgrade(&child.0),
            #[cfg(windows)]
            service,
        });
    }

    /// Share a bounded lock wait across the entire panic/quit cleanup.
    pub(crate) fn terminate_owned() {
        if let Some(supervisor) = SUPERVISOR.get() {
            supervisor.terminate_registered();
        }
    }

    fn terminate_registered(&self) {
        let deadline = std::time::Instant::now() + Duration::from_millis(200);
        let Some(children) = exit_lock(&self.children, deadline) else {
            return;
        };
        let live = children
            .iter()
            .filter_map(|entry| entry.process.upgrade())
            .collect::<Vec<_>>();
        drop(children);
        for child in live {
            if let Some(mut process) = exit_lock(&child, deadline) {
                let _ = process.stop(false);
            }
        }
    }
}

async fn monitor(child: Weak<Mutex<Process>>) {
    #[cfg(target_os = "linux")]
    {
        // Open before the first wait while this handle still pins the PID.
        let fd = child.upgrade().and_then(|handle| {
            let mut process = lock(&handle);
            if !matches!(process.try_wait(), Ok(None)) {
                return None;
            }
            linux::pidfd(process.child.id())
        });
        if let Some(registered) = fd.and_then(|owned| {
            // SAFETY: AsyncFd takes sole ownership of this fresh pidfd. No
            // other code closes it or changes which file it refers to.
            unsafe {
                tokio::io::unix::AsyncFd::register_with_interest(
                    owned,
                    tokio::io::Interest::READABLE,
                )
            }
            .ok()
        }) {
            let _ = registered.readable().await;
        }
    }
    // Fallback on systems without pidfd. Only a live child has a monitor.
    loop {
        let running = child
            .upgrade()
            .is_some_and(|handle| !matches!(lock(&handle).try_wait(), Ok(Some(_))));
        if !running {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn ensure_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let metadata =
        std::fs::metadata(path).map_err(|e| format!("Failed to read core metadata: {e}"))?;
    let mode = metadata.permissions().mode();
    if mode & 0o100 != 0 {
        return Ok(());
    }
    let mut permissions = metadata.permissions();
    // Grant only owner execution, without making private files world-readable.
    permissions.set_mode((mode & 0o777) | 0o100);
    std::fs::set_permissions(path, permissions)
        .map_err(|e| format!("Failed to set executable permissions: {e}"))
}

#[cfg(target_os = "windows")]
pub const fn ensure_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// A cache-lock message can also mean that a second, untracked instance is
/// active. Even after the last writer exits, the database holds selections
/// and fake-IP mappings still in use by clients. Only probe the lock. A
/// missing, inaccessible or damaged cache cannot be repaired by deleting it.
pub(crate) fn check_cache_idle(path: &Path) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular kernel cache"));
    }
    file.try_lock()?;
    file.unlock()
}

#[cfg(all(test, unix))]
pub(crate) use tests::waiting_child;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::{ChildStdin, Stdio};

    // Release the child by closing its input. No timing dependency on the
    // scheduler, or on the number of concurrent tests in the workspace.
    pub(crate) fn waiting_child() -> (ManagedChild, ChildStdin) {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read line || exit 42"])
            .stdin(Stdio::piped());
        Supervisor::configure(&mut command);
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        (child.into(), input)
    }

    #[test]
    fn foreground_poll_cannot_reap_a_busy_child() {
        let (child, _input) = waiting_child();
        let busy = child.0.lock().unwrap();
        assert_eq!(
            child.poll_exit().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(busy);
        assert!(!child.poll_exit().unwrap());
        child.terminate().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn graceful_retirement_reaps_the_handler_exit_once() -> std::io::Result<()> {
        use std::io::Read as _;
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "trap 'exit 23' TERM; printf r; while :; do read line; done",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        Supervisor::configure(&mut command);
        let mut process = command.spawn()?;
        let _input = process.stdin.take().unwrap();
        let mut output = process.stdout.take().unwrap();
        let child = ManagedChild::from(process);
        let (supervisor, mut exits) = Supervisor::channel();
        supervisor.register(&child, ProcessOwner::primary(52), Kernel::default(), None);
        output.read_exact(&mut [0])?;
        child.terminate()?;
        let report = exits.try_recv().unwrap().report;
        assert!(report.requested);
        assert_eq!(report.code, Some(23));
        assert!(exits.try_recv().is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retiring_the_request_thread_does_not_terminate_the_child() {
        use std::io::Write as _;
        let child = std::thread::spawn(|| {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "read line && exit 24"])
                .stdin(Stdio::piped());
            Supervisor::launch(command, None, UnsentPool::default()).unwrap()
        })
        .join()
        .unwrap();
        let (supervisor, mut exits) = Supervisor::channel();
        supervisor.register(&child, ProcessOwner::primary(51), Kernel::default(), None);
        let mut input = lock(&child.0).child.stdin.take().unwrap();
        input.write_all(b"ready\n").unwrap();
        drop(input);
        let mut process = lock(&child.0);
        let status = process.child.wait().unwrap();
        process.publish(status);
        drop(process);
        assert_eq!(exits.try_recv().unwrap().report.code, Some(24));
        child.terminate().unwrap();
        assert!(exits.try_recv().is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn replacement_listener_receives_neither_credentials_nor_writes() -> std::io::Result<()> {
        use crate::kernel::control::ready::{interactive, DispatchError};
        use tokio::{io::AsyncReadExt as _, net::TcpListener, time::Instant};
        use zephyr_kernel::ClashRequest;
        let (supervisor, _rx) = Supervisor::channel();
        let (child, _input) = waiting_child();
        let owner = ProcessOwner::primary(8);
        supervisor.register(&child, owner, Kernel::default(), None);
        let peer = child.primary_peer(owner.run);
        assert!(peer.current());
        // An unrelated local process now owns the controller address.
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        for request in [
            ClashRequest::get_configs(),
            ClashRequest::patch_mode("rule"),
            ClashRequest::select("GLOBAL", "choice"),
        ] {
            let until = Instant::now() + Duration::from_secs(3);
            let receive = async {
                let (mut socket, _) = listener.accept().await?;
                socket.read_to_end(&mut Vec::new()).await
            };
            let (result, read) = tokio::join!(
                interactive(&peer, port, "sample", &request, 1024, until, || true),
                tokio::time::timeout_at(until, receive),
            );
            assert_eq!(result, Err(DispatchError::Unsent));
            assert_eq!(read??, 0);
        }
        child.terminate()?;
        let request = ClashRequest::select("group", "choice");
        let until = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            interactive(&peer, port, "sample", &request, 1024, until, || true).await,
            Err(DispatchError::Unsent)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn primary_read_permission_expires_on_apply_and_exit() {
        let (supervisor, _rx) = Supervisor::channel();
        let (child, _input) = waiting_child();
        let owner = ProcessOwner::primary(8);
        let peer = child.primary_peer(owner.run);
        assert_eq!(child.is_local(), Some(true));
        assert!(!peer.current());
        assert!(!child.local_writer(owner.run));
        assert_eq!(child.primary_registered(owner.run), Some(false));
        supervisor.register(&child, owner, Kernel::default(), None);
        assert!(peer.current());
        assert!(child.local_writer(owner.run));
        assert_eq!(child.primary_registered(owner.run), Some(true));
        {
            let _busy = lock(&child.0);
            assert_eq!(child.is_local(), None);
            assert_eq!(child.primary_registered(owner.run), None);
            assert!(!child.local_writer(owner.run));
        }
        let next = RunRef::new(8, 2);
        child.update_run(next);
        assert!(!peer.current());
        assert!(!child.local_writer(owner.run));
        assert!(child.local_writer(next));
        assert_eq!(child.primary_registered(owner.run), Some(false));
        assert_eq!(child.primary_registered(next), Some(true));
        let live = child.primary_peer(next);
        assert!(live.current());
        lock(&child.0).stop(false).unwrap();
        assert!(!child.local_writer(next));
        assert_eq!(child.primary_registered(next), Some(false));
        assert!(!live.current());
        child.terminate().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_class_belongs_to_the_child_even_when_reports_arrive_late() -> std::io::Result<()>
    {
        let (supervisor, mut events) = Supervisor::channel();
        for (instance, message) in [(1, "cache.db"), (2, "ordinary")] {
            let mut command = Command::new("/bin/echo");
            command.arg(message);
            let capture = output::Capture::attach(&mut command, None);
            let child = Supervisor::spawn(command)?;
            supervisor.register(
                &child,
                ProcessOwner::primary(instance),
                Kernel::default(),
                Some(capture),
            );
            while child.try_wait()?.is_none() {
                tokio::task::yield_now().await;
            }
        }
        let first = events.try_recv().unwrap();
        let second = events.try_recv().unwrap();
        assert_eq!(second.classified().await.class, ExitClass::Unknown);
        assert_eq!(first.classified().await.class, ExitClass::CacheLocked);
        assert!(events.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn consecutive_exits_are_reported_once_per_role_and_apply() {
        let (supervisor, mut rx) = Supervisor::channel();
        let (primary, a) = waiting_child();
        let (helper, b) = waiting_child();
        supervisor.register(&primary, ProcessOwner::primary(3), Kernel::default(), None);
        supervisor.register(
            &helper,
            ProcessOwner {
                run: RunRef::new(4, 1),
                operation: 15,
                role: ProcessRole::Helper,
            },
            Kernel::default(),
            None,
        );
        primary.update_run(RunRef::new(3, 7));
        primary.update_run(RunRef::new(3, 2));
        primary.update_run(RunRef::new(4, 8));
        primary.update_run(RunRef {
            session: "expired",
            instance: 3,
            apply: 9,
        });
        let first = tokio::spawn(monitor(Arc::downgrade(&primary.0)));
        let second = tokio::spawn(monitor(Arc::downgrade(&helper.0)));
        drop((a, b));
        // A liveness query and the monitor may race to reap the same PID.
        tokio::time::timeout(Duration::from_secs(5), async {
            while primary.try_wait().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
            first.await.unwrap();
            second.await.unwrap();
        })
        .await
        .unwrap();
        primary.terminate().unwrap();
        helper.terminate().unwrap();
        let mut reports = [rx.try_recv().unwrap().report, rx.try_recv().unwrap().report];
        reports.sort_by_key(|report| report.owner.operation);
        assert!(rx.try_recv().is_err());
        assert_eq!(reports[0].owner.run, RunRef::new(3, 7));
        assert_eq!(reports[0].owner.role, ProcessRole::Primary);
        assert_eq!(reports[1].owner.operation, 15);
        assert_eq!(reports[1].owner.role, ProcessRole::Helper);
        for report in reports {
            assert_eq!(report.code, Some(42));
            assert!(!report.requested);
            let output = serde_json::to_string(&report).unwrap();
            assert!(!output.contains("output"));
            assert!(!output.contains("started_at"));
        }
    }

    #[test]
    fn quit_retries_a_busy_monitor_but_respects_the_lock_deadline() {
        let (supervisor, _rx) = Supervisor::channel();
        let (owned, _input) = waiting_child();
        supervisor.track(&owned);
        std::thread::scope(|scope| {
            let busy = lock(&owned.0);
            assert!(exit_lock(&owned.0, std::time::Instant::now()).is_none());
            let quit = scope.spawn(|| supervisor.terminate_registered());
            std::thread::sleep(Duration::from_millis(15));
            drop(busy);
            quit.join().unwrap();
        });
        assert!(owned.try_wait().unwrap().is_some());
    }

    #[test]
    fn only_the_registered_process_is_stopped_even_with_identical_images_and_cwds() {
        let (supervisor, mut rx) = Supervisor::channel();
        let (owned, _a) = waiting_child();
        let (other, _b) = waiting_child();
        supervisor.track(&owned);
        supervisor.register(&owned, ProcessOwner::primary(1), Kernel::default(), None);
        supervisor.terminate_registered();
        assert!(owned.try_wait().unwrap().is_some());
        assert!(other.try_wait().unwrap().is_none());
        assert!(rx.try_recv().unwrap().report.requested);
        supervisor.terminate_registered();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn retry_requires_a_free_cache_and_preserves_prior_mappings() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("cache.db");
        assert!(check_cache_idle(&path).is_err());
        std::fs::write(&path, b"previous assignments").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        file.try_lock().unwrap();
        let shared_description = file.try_clone().unwrap();
        assert!(check_cache_idle(&path).is_err());
        assert!(path.exists());
        // Parallel fork/exec tests may briefly share the open file description.
        // Release the writer's lock explicitly before probing it.
        file.unlock().unwrap();
        drop(file);
        check_cache_idle(&path).unwrap();
        shared_description.try_lock().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"previous assignments");
        shared_description.unlock().unwrap();
    }

    #[test]
    fn cancelling_before_publication_reaps_the_process() {
        let (child, _input) = waiting_child();
        let pid = i32::try_from(lock(&child.0).child.id()).unwrap();
        drop(child);
        // SAFETY: query only this test's child, no pointer is dereferenced.
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
