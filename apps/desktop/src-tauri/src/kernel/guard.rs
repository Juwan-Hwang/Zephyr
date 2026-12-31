//! An intent survives a crash between arming the OS and publishing the TUN
//! preference. The marker is never evidence: only a fresh host reply is.
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicU8, Ordering},
        Mutex,
    },
};
use tauri::{AppHandle, Manager as _};
use zephyr_service::protocol::GuardAction;

const OFF: u8 = 0;
const PENDING: u8 = 1;
const ACTIVE: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(OFF);
static SERIAL: Mutex<()> = Mutex::new(());
pub(crate) const UNAVAILABLE: &str = "KERNEL_PROTECTION_UNAVAILABLE";

pub(crate) fn pending() -> bool {
    STATE.load(Ordering::Acquire) != OFF
}
pub(crate) fn armed() -> bool {
    STATE.load(Ordering::Acquire) == ACTIVE
}

fn marker(app: &AppHandle) -> Result<PathBuf, &'static str> {
    crate::core_manager::resolve_app_paths(app)
        .map(|paths| paths.app_data_dir.join("disconnect.required"))
        .map_err(|_path| UNAVAILABLE)
}

fn wanted(app: &AppHandle, enabling: bool) -> Result<bool, &'static str> {
    let state = app.state::<crate::SettingsState>();
    // Handoff and reload can own the run-config lock here.
    let settings = state.0.try_lock().map_err(|_lock| UNAVAILABLE)?;
    start_policy(&settings, enabling, pending())
}

fn start_policy(
    settings: &crate::Settings,
    enabling: bool,
    outstanding: bool,
) -> Result<bool, &'static str> {
    // An opt-out is persisted before releasing the host and removing the
    // marker. Only release/reconciliation may finish that interrupted work.
    if outstanding && settings.protect_during_disconnect == Some(false) {
        return Err(UNAVAILABLE);
    }
    Ok(outstanding
        || settings.requires_system_guard()
        || (enabling && settings.protect_during_disconnect.is_none()))
}

pub(crate) fn restore_intent(app: &AppHandle) {
    if marker(app).map_or(true, |path| path.try_exists().unwrap_or(true)) {
        STATE.store(PENDING, Ordering::Release);
    }
}

pub(crate) fn reconcile(app: &AppHandle, retry: Option<u64>) -> Result<(), &'static str> {
    let _lock = SERIAL.lock().map_err(|_lock| UNAVAILABLE)?;
    let policy = || {
        let state = app.state::<crate::SettingsState>();
        let current = state.0.try_lock().map_err(|_lock| UNAVAILABLE)?;
        Ok::<_, &'static str>((current.protect_during_disconnect, current.tun_enabled))
    };
    let expected = policy()?;
    let current = || {
        !retry.is_some_and(crate::core_manager::core::core_process::user_stopped_since)
            && policy() == Ok(expected)
    };
    if !pending() && !wanted(app, false)? {
        #[cfg(target_os = "linux")]
        if retry.is_some() {
            let path = crate::core_manager::core::core_process::get_core_exe_path(app)
                .map_err(|_path| UNAVAILABLE)?;
            if needs_inspector(&path) {
                checked_host(true, current, platform::ready)?;
            }
        }
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if retry.is_some() && expected.0 != Some(false) && expected.1 == Some(true) {
        use crate::core_manager::core::core_process;
        // Restore a durable block even if the user declines offline recovery.
        if marker(app)?.try_exists().map_err(|_io| UNAVAILABLE)? && !(armed() && verify().is_ok()) {
            checked_host(true, current, platform::ready)?;
            arm_locked(app)?;
        }
        let root = super::install::root(app).map_err(|_io| UNAVAILABLE)?;
        if !handoff_active(&root).map_err(|_io| UNAVAILABLE)?
            && core_process::check_protected_core(app).is_err()
        {
            checked_host(true, current, platform::ready)?;
            core_process::restore_protected_core(app, current).map_err(|_io| UNAVAILABLE)?;
        }
    }
    if expected.0 != Some(false) && armed() && verify().is_ok() {
        return Ok(());
    }
    STATE.store(PENDING, Ordering::Release);
    checked_host(retry.is_some(), current, |interactive| {
        platform::ready(interactive)?;
        #[cfg(target_os = "linux")]
        if expected.0 != Some(false) && expected.1 == Some(true) {
            preflight_startup(
                &marker(app).map_err(io::Error::other)?,
                &super::install::root(app).map_err(io::Error::other)?,
                || crate::core_manager::core::core_process::check_protected_core(app),
            )?;
        }
        Ok(())
    })?;
    if expected.0 == Some(false) {
        return release_locked(app, false);
    }
    arm_locked(app)
}

// PENDING also covers an unsuccessful unattended attempt. Only a durable
// intent predating this launch must be restored regardless of the local pin.
#[cfg(target_os = "linux")]
fn preflight_startup(
    intent: &std::path::Path,
    home: &std::path::Path,
    check: impl FnOnce() -> Result<(), &'static str>,
) -> io::Result<()> {
    if intent.try_exists()? {
        return Ok(());
    }
    // An active handoff recovers its own verified snapshot, not the
    // ordinary installation. Leave the journal untouched for startup.
    if handoff_active(home)? {
        return Ok(());
    }
    check().map_err(io::Error::other)
}

#[cfg(target_os = "linux")]
fn handoff_active(home: &std::path::Path) -> io::Result<bool> {
    match zephyr_kernel_install::recovery::Store::existing(home)? {
        Some(store) => Ok(store.read()?.active().is_some()),
        None => Ok(false),
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn new_startup_block_requires_a_pin_but_previous_intent_survives() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let intent = home.path().join("disconnect.required");
    for _ in 0..2 {
        assert!(preflight_startup(&intent, home.path(), || Err(UNAVAILABLE)).is_err());
        assert!(!intent.try_exists()?);
    }
    preflight_startup(&intent, home.path(), || Ok(()))?;
    std::fs::write(&intent, "required\n")?;
    preflight_startup(&intent, home.path(), || panic!("existing protection"))?;
    assert!(intent.try_exists()?);
    Ok(())
}

fn checked_host(
    interactive: bool,
    current: impl Fn() -> bool,
    ready: impl FnOnce(bool) -> io::Result<()>,
) -> Result<(), &'static str> {
    if !current() || ready(interactive).is_err() || !current() {
        return Err(UNAVAILABLE);
    }
    Ok(())
}

pub(crate) fn ensure(app: &AppHandle, enabling: bool) -> Result<(), &'static str> {
    ensure_with(app, enabling, true)
}

pub(crate) fn ensure_with(
    app: &AppHandle,
    enabling: bool,
    interactive: bool,
) -> Result<(), &'static str> {
    let _lock = SERIAL.lock().map_err(|_lock| UNAVAILABLE)?;
    if !wanted(app, enabling)? {
        return Ok(());
    }
    // An ordinary update can predate the user's first protected TUN launch.
    // Reject an incompatible installation before arming a new system block.
    #[cfg(target_os = "linux")]
    if enabling {
        crate::core_manager::core::core_process::check_protected_core(app)?;
    }
    if armed() && verify().is_ok() {
        return Ok(());
    }
    STATE.store(PENDING, Ordering::Release);
    platform::ready(interactive).map_err(|_host| UNAVAILABLE)?;
    arm_locked(app)
}

fn arm_locked(app: &AppHandle) -> Result<(), &'static str> {
    install_block(app)?;
    STATE.store(ACTIVE, Ordering::Release);
    Ok(())
}

fn install_block(app: &AppHandle) -> Result<(), &'static str> {
    let path = marker(app)?;
    crate::core_manager::core::secure_io::write_file_secure_atomic(&path, "required\n")
        .map_err(|_io| UNAVAILABLE)?;
    platform::request(GuardAction::Arm).map_err(|_host| UNAVAILABLE)?;
    platform::request(GuardAction::Verify).map_err(|_host| UNAVAILABLE)
}

// Start from an explicit opt-out only. Until commit the marker belongs to
// this operation, and the previous durable policy permits its removal.
pub(crate) fn restore_automatic(
    app: &AppHandle,
    device: Option<super::supervisor::OwnedPid>,
    current: impl Fn() -> bool,
    confirm: impl FnOnce() -> bool,
    commit: impl FnOnce() -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let _lock = SERIAL.lock().map_err(|_lock| UNAVAILABLE)?;
    if pending() || marker(app)?.try_exists().map_err(|_io| UNAVAILABLE)? {
        return Err(UNAVAILABLE);
    }
    let mut started = false;
    let protect = || {
        checked_host(true, &current, platform::ready)?;
        started = true;
        STATE.store(PENDING, Ordering::Release);
        install_block(app)?;
        #[cfg(target_os = "linux")]
        platform::attach(device)?;
        // On hosted platforms the pinned tunnel observation also attaches it.
        if !confirm() || platform::request(GuardAction::Verify).is_err() {
            return Err(UNAVAILABLE);
        }
        Ok(())
    };
    let result = restore_checked(device.is_some(), &current, protect, commit);
    if started {
        if result.is_ok() {
            STATE.store(ACTIVE, Ordering::Release);
        } else {
            release_locked(app, false)?;
        }
    }
    result
}

pub(super) fn restore_checked(
    has_device: bool,
    current: impl Fn() -> bool,
    protect: impl FnOnce() -> Result<(), &'static str>,
    commit: impl FnOnce() -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    if !current() {
        return Err(UNAVAILABLE);
    }
    if has_device {
        protect()?;
        if !current() {
            return Err(UNAVAILABLE);
        }
    }
    commit()
}

pub(crate) fn verify() -> Result<(), &'static str> {
    if armed() && platform::request(GuardAction::Verify).is_ok() {
        return Ok(());
    }
    Err(UNAVAILABLE)
}

#[cfg(test)]
#[test]
fn interrupted_release_never_rearms_during_an_ordinary_or_tun_start() {
    let mut settings = crate::Settings {
        protect_during_disconnect: Some(false),
        ..crate::Settings::default()
    };
    for enabling in [true, false] {
        assert_eq!(start_policy(&settings, enabling, true), Err(UNAVAILABLE));
        assert_eq!(start_policy(&settings, enabling, false), Ok(false));
    }
    settings.protect_during_disconnect = None;
    assert_eq!(start_policy(&settings, false, true), Ok(true));
    assert_eq!(start_policy(&settings, true, false), Ok(true));
}

#[cfg(test)]
#[test]
fn checked_host_reuses_without_prompt_and_rechecks_after_interactive_retry() {
    let valid = std::cell::Cell::new(true);
    assert!(checked_host(
        false,
        || valid.get(),
        |prompt| {
            assert!(!prompt);
            Ok(())
        }
    )
    .is_ok());
    assert!(checked_host(
        true,
        || valid.get(),
        |_| Err(io::ErrorKind::PermissionDenied.into())
    )
    .is_err());
    assert!(checked_host(
        true,
        || valid.get(),
        |prompt| {
            assert!(prompt);
            valid.set(false);
            Ok(())
        }
    )
    .is_err());
    assert!(checked_host(true, || valid.get(), |_| panic!("stopped")).is_err());
    valid.set(true);
    assert!(checked_host(true, || valid.get(), |_| Ok(())).is_ok());
}

pub(crate) fn release(app: &AppHandle) -> Result<(), &'static str> {
    let _lock = SERIAL.lock().map_err(|_lock| UNAVAILABLE)?;
    release_locked(app, true)
}

fn release_locked(app: &AppHandle, interactive: bool) -> Result<(), &'static str> {
    let path = marker(app)?;
    if armed() || path.try_exists().map_err(|_io| UNAVAILABLE)? {
        if interactive {
            platform::ready(true).map_err(|_host| UNAVAILABLE)?;
        }
        platform::request(GuardAction::Release).map_err(|_host| UNAVAILABLE)?;
        STATE.store(PENDING, Ordering::Release);
        match std::fs::remove_file(path) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(_) => return Err(UNAVAILABLE),
        }
    }
    STATE.store(OFF, Ordering::Release);
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn attach(index: u32) -> Option<()> {
    if pending() {
        platform::request(GuardAction::Attach { index }).ok()?;
    }
    Some(())
}

#[cfg(any(windows, target_os = "macos"))]
mod platform {
    use super::{io, GuardAction};
    use zephyr_service::protocol::{Request, Response};
    #[cfg(windows)]
    fn connect(action: GuardAction) -> io::Result<zephyr_service::client::Connection> {
        use zephyr_service::client::{ClientError, Connection};
        match Connection::open() {
            Err(ClientError::NotRunning)
                if matches!(action, GuardAction::Arm | GuardAction::Release) =>
            {
                zephyr_service::win::start_service(std::time::Duration::from_secs(10))
                    .map_err(|_code| io::ErrorKind::PermissionDenied)?;
                Connection::open()
            }
            result => result,
        }
        .map_err(io::Error::other)
    }
    #[cfg(target_os = "macos")]
    fn connect(_: GuardAction) -> io::Result<zephyr_service::darwin::Connection> {
        let caller = zephyr_service::darwin::peer::Desktop::caller().map_err(io::Error::other)?;
        caller.connect().map_err(io::Error::other)
    }
    pub(super) fn ready(interactive: bool) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        if interactive {
            return zephyr_service::darwin::peer::Desktop::caller()
                .and_then(zephyr_service::darwin::peer::Desktop::authorize)
                .map(drop)
                .map_err(io::Error::other);
        }
        connect(if interactive {
            GuardAction::Arm
        } else {
            GuardAction::Verify
        })
        .map(drop)
    }
    pub(super) fn request(action: GuardAction) -> io::Result<()> {
        let mut connection = connect(action)?;
        let reply = connection
            .request(&Request::Guard { action })
            .map_err(io::Error::other)?;
        if reply
            != (Response::Guard {
                action,
                armed: action != GuardAction::Release,
            })
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn sync_device(
    enabled: bool,
    owner: Option<super::supervisor::OwnedPid>,
) -> Result<(), &'static str> {
    let _lock = SERIAL.lock().map_err(|_lock| UNAVAILABLE)?;
    if !armed() {
        return Err(UNAVAILABLE);
    }
    // Never reuse a cached interface index. Even a same-name TUN may have
    // been replaced by the PUT. Arm removes the exception but keeps the block.
    if enabled {
        platform::attach(owner)?;
    } else {
        platform::request(GuardAction::Arm).map_err(|_host| UNAVAILABLE)?;
    }
    verify()
}

#[cfg(target_os = "linux")]
pub(crate) fn opens_device(text: &str) -> Result<bool, &'static str> {
    let yaml = serde_yaml::from_str(text).map_err(|_parse| UNAVAILABLE)?;
    Ok(super::reload::require_closed_device(&yaml).is_err())
}

// A script cannot grant itself a new device exception or prompt for root.
#[cfg(target_os = "linux")]
pub(super) fn check_reload(app: &AppHandle, opens: bool) -> Result<(), &'static str> {
    if pending() || wanted(app, opens)? {
        verify()?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) use platform::inspect;

#[cfg(target_os = "linux")]
pub(crate) fn inspector_ready(interactive: bool) -> Result<(), &'static str> {
    platform::ready(interactive).map_err(|_host| UNAVAILABLE)
}

#[cfg(target_os = "linux")]
pub(crate) fn needs_inspector(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: both strings are NUL-terminated; size zero queries length only.
    unsafe {
        libc::getxattr(
            name.as_ptr(),
            c"security.capability".as_ptr(),
            std::ptr::null_mut(),
            0,
        ) > 0
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{io, GuardAction, Mutex, UNAVAILABLE};
    use std::{
        io::{BufReader, Write as _},
        os::unix::fs::MetadataExt as _,
        process::{ChildStdin, Command, Stdio},
        sync::mpsc::{self, Receiver},
        time::Duration,
    };
    use zephyr_service::protocol::{
        self, LinuxCheck, LinuxGuard, LinuxProof, LINUX_PROTOCOL_VERSION,
    };
    static HOST: Mutex<Option<Pipe>> = Mutex::new(None);

    struct Pipe {
        writer: ChildStdin,
        replies: Receiver<Vec<u8>>,
    }
    impl Pipe {
        fn start() -> io::Result<Self> {
            const HOST_PATH: &str = "/usr/libexec/zephyr-service";
            let info = std::fs::symlink_metadata(HOST_PATH)?;
            if !info.is_file() || info.uid() != 0 || info.mode() & 0o022 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let mut child = Command::new("/usr/bin/pkexec")
                .args([HOST_PATH, "guard", &LINUX_PROTOCOL_VERSION.to_string()])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let writer = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
            let mut reader = BufReader::new(child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?);
            let (tx, replies) = mpsc::sync_channel(1);
            std::thread::Builder::new().spawn(move || {
                while let Ok(Some(frame)) = protocol::read_frame(&mut reader) {
                    if tx.send(frame).is_err() {
                        break;
                    }
                }
                drop(tx);
                let _status = child.wait();
            })?;
            let hello = replies
                .recv_timeout(Duration::from_secs(90))
                .map_err(io::Error::other)?;
            if serde_json::from_slice::<u32>(&hello)? != LINUX_PROTOCOL_VERSION {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Self { writer, replies })
        }
        fn send<T: serde::de::DeserializeOwned>(&mut self, action: &LinuxGuard) -> io::Result<T> {
            let line = protocol::encode(action)?;
            if line.len() > protocol::MAX_FRAME_BYTES + 1 {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            self.writer.write_all(&line)?;
            let frame = self
                .replies
                .recv_timeout(Duration::from_secs(15))
                .map_err(io::Error::other)?;
            Ok(serde_json::from_slice(&frame)?)
        }
    }
    pub(super) fn ready(interactive: bool) -> io::Result<()> {
        let mut host = HOST.lock().map_err(|_lock| io::ErrorKind::Interrupted)?;
        if host.is_none() {
            if !interactive {
                return Err(io::ErrorKind::NotConnected.into());
            }
            *host = Some(Pipe::start()?);
        }
        drop(host);
        Ok(())
    }

    #[cfg(test)]
    #[test]
    fn unattended_reconciliation_does_not_launch_pkexec() {
        assert_eq!(
            ready(false).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        for action in [GuardAction::Arm, GuardAction::Release] {
            assert_eq!(
                request(action).unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
        }
    }

    pub(crate) fn inspect(
        owner: crate::kernel::supervisor::OwnedPid,
        query: LinuxCheck,
    ) -> Option<LinuxProof> {
        roundtrip(&LinuxGuard::Inspect {
            pid: owner.pid,
            started_at: owner.started_at,
            query,
        })
        .ok()
    }

    fn roundtrip<T: serde::de::DeserializeOwned>(action: &LinuxGuard) -> io::Result<T> {
        let mut host = HOST.lock().map_err(|_lock| io::ErrorKind::Interrupted)?;
        let result = host
            .as_mut()
            .ok_or(io::ErrorKind::NotConnected)?
            .send(action);
        if result.is_err() {
            *host = None;
        }
        drop(host);
        result
    }

    fn exchange(action: &LinuxGuard) -> io::Result<()> {
        if roundtrip::<LinuxGuard>(action)? != *action {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    pub(super) fn request(action: GuardAction) -> io::Result<()> {
        exchange(&match action {
            GuardAction::Arm => LinuxGuard::Arm {},
            GuardAction::Release => LinuxGuard::Release {},
            GuardAction::Verify => LinuxGuard::Verify {},
            GuardAction::Attach { .. } => return Err(io::ErrorKind::InvalidInput.into()),
        })
    }
    pub(crate) fn attach(
        owner: Option<crate::kernel::supervisor::OwnedPid>,
    ) -> Result<(), &'static str> {
        let process = owner.ok_or(UNAVAILABLE)?;
        exchange(&LinuxGuard::Attach {
            pid: process.pid,
            started_at: process.started_at,
        })
        .map_err(|_io| UNAVAILABLE)
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod platform {
    pub(super) fn ready(_: bool) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    pub(super) fn request(_: super::GuardAction) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
