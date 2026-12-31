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
    Ok(settings.requires_system_guard()
        || (enabling && settings.protect_during_disconnect.is_none()))
}

pub(crate) fn restore_intent(app: &AppHandle) {
    if marker(app).map_or(true, |path| path.try_exists().unwrap_or(true)) {
        STATE.store(PENDING, Ordering::Release);
    }
}

pub(crate) fn reconcile(app: &AppHandle) -> Result<(), &'static str> {
    if pending()
        && app
            .state::<crate::SettingsState>()
            .0
            .lock()
            .map_err(|_lock| UNAVAILABLE)?
            .protect_during_disconnect
            == Some(false)
    {
        return release(app);
    }
    ensure(app, false)
}

pub(crate) fn ensure(app: &AppHandle, enabling: bool) -> Result<(), &'static str> {
    let _lock = SERIAL.lock().map_err(|_lock| UNAVAILABLE)?;
    if !pending() && !wanted(app, enabling)? {
        return Ok(());
    }
    if armed() && verify().is_ok() {
        return Ok(());
    }
    STATE.store(PENDING, Ordering::Release);
    let path = marker(app)?;
    platform::ready().map_err(|_host| UNAVAILABLE)?;
    crate::core_manager::core::secure_io::write_file_secure_atomic(&path, "required\n")
        .map_err(|_io| UNAVAILABLE)?;
    platform::request(GuardAction::Arm).map_err(|_host| UNAVAILABLE)?;
    platform::request(GuardAction::Verify).map_err(|_host| UNAVAILABLE)?;
    STATE.store(ACTIVE, Ordering::Release);
    Ok(())
}

pub(crate) fn verify() -> Result<(), &'static str> {
    if armed() && platform::request(GuardAction::Verify).is_ok() {
        return Ok(());
    }
    Err(UNAVAILABLE)
}

pub(crate) fn release(app: &AppHandle) -> Result<(), &'static str> {
    let _lock = SERIAL.lock().map_err(|_lock| UNAVAILABLE)?;
    let path = marker(app)?;
    if armed() || path.try_exists().map_err(|_io| UNAVAILABLE)? {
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
    fn connect(action: GuardAction) -> io::Result<zephyr_service::darwin::Connection> {
        let caller = zephyr_service::darwin::peer::Desktop::caller().map_err(io::Error::other)?;
        if matches!(action, GuardAction::Arm | GuardAction::Release) {
            caller.authorize()
        } else {
            caller.connect()
        }
        .map_err(io::Error::other)
    }
    pub(super) fn ready() -> io::Result<()> {
        connect(GuardAction::Arm).map(drop)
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
mod platform {
    use super::{io, GuardAction, Mutex, UNAVAILABLE};
    use std::{
        io::{BufReader, Write as _},
        os::unix::fs::MetadataExt as _,
        process::{ChildStdin, Command, Stdio},
        sync::mpsc::{self, Receiver},
        time::Duration,
    };
    use zephyr_service::protocol::{self, LinuxGuard, PROTOCOL_VERSION};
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
                .args([HOST_PATH, "guard", &PROTOCOL_VERSION.to_string()])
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
            if serde_json::from_slice::<u32>(&hello)? != PROTOCOL_VERSION {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Self { writer, replies })
        }
        fn send(&mut self, action: LinuxGuard) -> io::Result<()> {
            self.writer.write_all(&protocol::encode(&action)?)?;
            let frame = self
                .replies
                .recv_timeout(Duration::from_secs(15))
                .map_err(io::Error::other)?;
            if serde_json::from_slice::<LinuxGuard>(&frame)? != action {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        }
    }
    pub(super) fn ready() -> io::Result<()> {
        let mut host = HOST.lock().map_err(|_lock| io::ErrorKind::Interrupted)?;
        if host.is_none() {
            *host = Some(Pipe::start()?);
        }
        drop(host);
        Ok(())
    }

    fn exchange(action: LinuxGuard) -> io::Result<()> {
        let mut host = HOST.lock().map_err(|_lock| io::ErrorKind::Interrupted)?;
        if host.is_none() && matches!(action, LinuxGuard::Arm {} | LinuxGuard::Release {}) {
            *host = Some(Pipe::start()?);
        }
        let result = host
            .as_mut()
            .ok_or(io::ErrorKind::NotConnected)?
            .send(action);
        if result.is_err() || action == (LinuxGuard::Release {}) {
            *host = None;
        }
        drop(host);
        result
    }

    pub(super) fn request(action: GuardAction) -> io::Result<()> {
        exchange(match action {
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
        exchange(LinuxGuard::Attach {
            pid: process.pid,
            started_at: process.started_at,
        })
        .map_err(|_io| UNAVAILABLE)
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod platform {
    pub(super) fn ready() -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    pub(super) fn request(_: super::GuardAction) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
