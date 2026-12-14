//! Start Zephyr when the user signs in.
//!
//! macOS and Linux keep `tauri-plugin-autostart`. On Windows that plugin
//! writes `HKCU\...\Run`, which Explorer works through one entry at a time
//! after sign-in, waiting up to about 30 seconds on each slow entry before
//! the next. With a dozen apps ahead of it Zephyr started minutes late, and
//! when Explorer hung and restarted part way the rest of the list, Zephyr
//! included, was skipped. Windows therefore registers a Task Scheduler task
//! with a logon trigger instead: the Task Scheduler service starts it on its
//! own, at once, whatever Explorer is doing. Where the task cannot be created
//! it falls back to the `Run` entry.

use tauri::AppHandle;

/// Turn on start at sign-in.
#[tauri::command]
pub async fn autostart_enable(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || imp::enable(&app))
        .await
        .map_err(|e| e.to_string())?
}

/// Turn off start at sign-in. Clears every registration Zephyr may have left.
#[tauri::command]
pub async fn autostart_disable(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || imp::disable(&app))
        .await
        .map_err(|e| e.to_string())?
}

/// Whether Zephyr starts at sign-in, read from the system rather than from
/// `settings.json`.
#[tauri::command]
pub async fn autostart_is_enabled(app: AppHandle) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || imp::is_enabled(&app))
        .await
        .map_err(|e| e.to_string())?
}

/// Move an older install's `Run` entry onto the logon task, register the task
/// again when it is missing, and point an existing task at the current
/// executable. Runs once at startup, off the main thread, only when the saved
/// settings have autostart on, and never in a development build.
#[cfg(target_os = "windows")]
pub(crate) fn migrate_at_startup(app: &AppHandle, autostart_setting: bool) {
    // A development build runs from the build folder; pointing the task
    // there would start a binary that may be gone at the next sign-in.
    if !autostart_setting || cfg!(debug_assertions) {
        return;
    }
    imp::start_migration(app.clone());
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use tauri::{AppHandle, Manager as _};
    use tauri_plugin_autostart::AutoLaunchManager;

    fn launcher(app: &AppHandle) -> Result<tauri::State<'_, AutoLaunchManager>, String> {
        app.try_state::<AutoLaunchManager>()
            .ok_or_else(|| "autostart is not available in portable mode".to_owned())
    }

    pub(super) fn enable(app: &AppHandle) -> Result<(), String> {
        launcher(app)?.enable().map_err(|e| e.to_string())
    }

    pub(super) fn disable(app: &AppHandle) -> Result<(), String> {
        launcher(app)?.disable().map_err(|e| e.to_string())
    }

    pub(super) fn is_enabled(app: &AppHandle) -> Result<bool, String> {
        launcher(app)?.is_enabled().map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::task_xml::{self, TaskState};
    use std::ffi::OsStr;
    use std::io::{Read, Write as _};
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
    use std::time::{Duration, Instant};
    use tauri::{AppHandle, Manager as _};
    use tauri_plugin_autostart::AutoLaunchManager;
    use winreg::enums::{RegType, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_SET_VALUE};
    use winreg::{RegKey, RegValue};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Task Manager's Startup tab records here whether a `Run` value is on.
    const STARTUP_APPROVED_KEY: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    /// The value Task Manager writes for an entry that is on.
    const STARTUP_APPROVED_ON: [u8; 12] = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    /// How long one schtasks call may take before it is stopped.
    const SCHTASKS_TIMEOUT: Duration = Duration::from_secs(15);
    /// How long a killed schtasks gets to exit before it is left behind.
    const KILL_GRACE: Duration = Duration::from_secs(2);
    /// How long reading the state waits, in all, for the startup migration
    /// and for the registration lock.
    const STATE_TIMEOUT: Duration = Duration::from_secs(30);

    /// Every change to the registration, and every read of it, runs one at a
    /// time, so the startup migration and the settings toggle never
    /// interleave.
    static REGISTRATION: Mutex<()> = Mutex::new(());
    /// Set once the user turns autostart on or off in this session. The
    /// startup migration then leaves the registration alone, so it can never
    /// undo the user's newer choice.
    static USER_CHANGED: AtomicBool = AtomicBool::new(false);

    /// True while the startup migration has yet to finish. Reading the
    /// state waits for it, so Settings never shows the switch as it was
    /// before the migration and then saves that stale value back.
    static MIGRATING: Mutex<Migration> = Mutex::new(Migration { running: false });
    static MIGRATED: Condvar = Condvar::new();

    /// The flag [`MIGRATED`] is waited on with, so it lives in a `Mutex`.
    struct Migration {
        running: bool,
    }

    /// Clears [`MIGRATING`] when the migration ends, even by a panic.
    struct MigrationDone;

    impl Drop for MigrationDone {
        fn drop(&mut self) {
            MIGRATING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .running = false;
            MIGRATED.notify_all();
        }
    }

    pub(super) fn start_migration(app: AppHandle) {
        MIGRATING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .running = true;
        std::thread::spawn(move || {
            let _done = MigrationDone;
            migrate(&app);
        });
    }

    fn wait_for_migration(deadline: Instant) {
        let migration = MIGRATING.lock().unwrap_or_else(PoisonError::into_inner);
        // Bounded, so a scheduler that hangs cannot hold Settings forever.
        let left = deadline.saturating_duration_since(Instant::now());
        drop(MIGRATED.wait_timeout_while(migration, left, |state| state.running));
    }

    fn serialized() -> MutexGuard<'static, ()> {
        REGISTRATION.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// [`serialized`], giving up at `deadline` so a migration still running
    /// cannot keep Settings waiting.
    fn serialized_until(deadline: Instant) -> Result<MutexGuard<'static, ()>, String> {
        loop {
            match REGISTRATION.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                    return Err("the autostart registration is still being updated".to_owned());
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn launcher(app: &AppHandle) -> Result<tauri::State<'_, AutoLaunchManager>, String> {
        app.try_state::<AutoLaunchManager>()
            .ok_or_else(|| "autostart is not available in portable mode".to_owned())
    }

    fn schtasks_exe() -> PathBuf {
        std::env::var_os("SystemRoot").map_or_else(
            || PathBuf::from("schtasks.exe"),
            |root| PathBuf::from(root).join("System32").join("schtasks.exe"),
        )
    }

    /// Runs schtasks, stopping it after [`SCHTASKS_TIMEOUT`]: every caller
    /// holds [`REGISTRATION`], so one that hangs would hold Settings too.
    fn schtasks(args: &[&OsStr]) -> std::io::Result<Output> {
        let mut child = Command::new(schtasks_exe())
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Read both pipes while waiting, so a full pipe cannot stall it.
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        let deadline = Instant::now() + SCHTASKS_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                // Termination is asynchronous: give it a moment to exit, but
                // never wait unbounded while REGISTRATION is held.
                let reaped = Instant::now() + KILL_GRACE;
                while matches!(child.try_wait(), Ok(None)) && Instant::now() < reaped {
                    std::thread::sleep(Duration::from_millis(50));
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "schtasks did not finish in time",
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Ok(Output {
            status,
            stdout: stdout.map(collect).unwrap_or_default(),
            stderr: stderr.map(collect).unwrap_or_default(),
        })
    }

    fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    }

    fn collect(reader: std::thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
        reader.join().unwrap_or_default()
    }

    fn failure(output: &Output) -> String {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let text = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        format!("schtasks exited with {}: {}", output.status, text.trim())
    }

    fn user_name() -> String {
        std::env::var("USERNAME").unwrap_or_default()
    }

    fn user_domain() -> String {
        std::env::var("USERDOMAIN").unwrap_or_default()
    }

    fn user_id() -> String {
        let user = user_name();
        let domain = user_domain();
        if domain.is_empty() || user.is_empty() {
            user
        } else {
            format!("{domain}\\{user}")
        }
    }

    fn task_name() -> String {
        task_xml::task_name(&user_name(), &user_domain())
    }

    /// The running executable. A path that is not valid Unicode is refused
    /// rather than written to the task changed.
    fn current_exe() -> Result<String, String> {
        std::env::current_exe()
            .map_err(|e| e.to_string())?
            .into_os_string()
            .into_string()
            .map_err(|path| {
                format!(
                    "the executable path is not valid Unicode: {}",
                    path.to_string_lossy()
                )
            })
    }

    /// The task as registered now: `Ok(None)` only when it is confirmed
    /// missing, an error when Task Scheduler could not be asked.
    fn query_task() -> Result<Option<TaskState>, String> {
        let name = task_name();
        let output = schtasks(&[
            OsStr::new("/Query"),
            OsStr::new("/TN"),
            OsStr::new(&name),
            OsStr::new("/XML"),
        ])
        .map_err(|e| e.to_string())?;
        if output.status.success() {
            return Ok(Some(task_xml::parse_state(&decode(&output.stdout))));
        }
        // schtasks exits the same way for a missing task, for a task it may
        // not read and for a scheduler it could not reach. Only a listing
        // that answered and does not name the task proves it missing.
        let probe = schtasks(&[
            OsStr::new("/Query"),
            OsStr::new("/FO"),
            OsStr::new("CSV"),
            OsStr::new("/NH"),
        ])
        .map_err(|e| e.to_string())?;
        if probe.status.success() && !task_xml::listed(&decode(&probe.stdout), &name) {
            Ok(None)
        } else {
            Err(failure(&output))
        }
    }

    /// `schtasks /XML` prints UTF-16 when its output is redirected on some
    /// systems and the console code page on others.
    fn decode(bytes: &[u8]) -> String {
        if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            let (pairs, _) = rest.as_chunks::<2>();
            let units: Vec<u16> = pairs.iter().copied().map(u16::from_le_bytes).collect();
            return String::from_utf16_lossy(&units);
        }
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn create_task() -> Result<(), String> {
        // Without a user the trigger would fire at every account's sign-in.
        if user_name().is_empty() {
            return Err("the signed-in user name is unknown".to_owned());
        }
        let xml = task_xml::build(&current_exe()?, &user_id());
        // Task Scheduler reads the file as UTF-16 with a byte order mark.
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos());
        let path = std::env::temp_dir().join(format!(
            "zephyr-autostart-{}-{nonce}.xml",
            std::process::id()
        ));
        // A file of that name made by someone else is left alone; one made
        // here goes again even when writing it failed.
        write_new(&path, &bytes)?;
        let result = register_from(&path, &bytes);
        let _ = std::fs::remove_file(&path);
        result
    }

    fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        if let Err(error) = file.write_all(bytes) {
            drop(file);
            let _ = std::fs::remove_file(path);
            return Err(error.to_string());
        }
        Ok(())
    }

    /// Registers the task from the file at `path`. The file stays open
    /// read-only, shared for reading alone, until schtasks has read it, and
    /// must still hold exactly what was written: when Zephyr runs elevated,
    /// another process of the same user could otherwise swap the definition
    /// in between and have it registered as its own.
    fn register_from(path: &Path, expected: &[u8]) -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .map_err(|e| e.to_string())?;
        let mut written = Vec::with_capacity(expected.len() + 1);
        // One byte past the expected length already proves a change.
        let limit = u64::try_from(expected.len()).map_or(u64::MAX, |len| len.saturating_add(1));
        (&mut file)
            .take(limit)
            .read_to_end(&mut written)
            .map_err(|e| e.to_string())?;
        if written != expected {
            return Err("the task definition changed before it was registered".to_owned());
        }
        let name = task_name();
        let result = schtasks(&[
            OsStr::new("/Create"),
            OsStr::new("/TN"),
            OsStr::new(&name),
            OsStr::new("/XML"),
            path.as_os_str(),
            OsStr::new("/F"),
        ]);
        drop(file);
        let output = result.map_err(|e| e.to_string())?;
        if output.status.success() {
            Ok(())
        } else {
            Err(failure(&output))
        }
    }

    fn delete_task() -> Result<(), String> {
        let name = task_name();
        let output = schtasks(&[
            OsStr::new("/Delete"),
            OsStr::new("/TN"),
            OsStr::new(&name),
            OsStr::new("/F"),
        ])
        .map_err(|e| e.to_string())?;
        // A task that is not there needs no deleting; a scheduler that did
        // not answer is an error.
        if output.status.success() || query_task()?.is_none() {
            Ok(())
        } else {
            Err(failure(&output))
        }
    }

    /// Whether a `Run` value for Zephyr exists at all, including one turned
    /// off in Task Manager's Startup tab, which the plugin reports as off.
    /// A registry that could not be read is an error, not an absence.
    fn run_value_present(name: &str) -> Result<bool, String> {
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            match RegKey::predef(root)
                .open_subkey(RUN_KEY)
                .and_then(|key| key.get_raw_value(name))
            {
                Ok(_) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(false)
    }

    fn clear_run_entry(manager: &AutoLaunchManager, context: &str) {
        if let Err(e) = manager.disable() {
            crate::emit_warn!(System, SYS_AUTOSTART_TASK_FAILED, "{context}: {e}");
        }
    }

    /// Registers the logon task, or the `Run` entry when the task cannot be
    /// created. The caller holds [`REGISTRATION`].
    fn register(app: &AppHandle) -> Result<(), String> {
        let manager = launcher(app)?;
        // The task replaces the Run entry; keeping both would start Zephyr
        // twice. A machine-wide entry written by an elevated launch cannot be
        // removed without elevation, and the plugin skips it silently: it
        // keeps starting Zephyr, so it stays the registration and any task
        // beside it goes.
        clear_run_entry(&manager, "Could not remove the old Run entry");
        // An entry that cannot be read may still be there; adding the task
        // beside it could start Zephyr twice.
        if manager.is_enabled().map_err(|e| e.to_string())? {
            crate::emit_warn!(
                System,
                SYS_AUTOSTART_TASK_FAILED,
                "The machine-wide Run entry needs administrator rights to remove; keeping it instead of the logon task"
            );
            return delete_task();
        }
        let Err(task_error) = create_task() else {
            return Ok(());
        };
        // A task that failed to be replaced may still be there, pointing at
        // an older executable; with the Run entry beside it both would start,
        // and a scheduler that cannot be reached now still runs it once it
        // recovers. A disabled one left beside the Run entry would read as
        // the user's choice at the next startup, and the migration would
        // remove the Run entry. Only a task confirmed gone lets the Run entry
        // take over.
        if let Err(delete_error) = delete_task() {
            if !matches!(query_task(), Ok(None)) {
                return Err(format!(
                    "{task_error}; the existing logon task could not be removed either: {delete_error}"
                ));
            }
        }
        crate::emit_warn!(
            System,
            SYS_AUTOSTART_TASK_FAILED,
            "Could not create the logon task, using the Run entry instead: {task_error}"
        );
        enable_run_entry(&app.package_info().name)
    }

    /// Writes the `Run` fallback for this account only. The plugin writes the
    /// machine-wide key whenever it may, as in an elevated launch, which would
    /// start Zephyr at every account's sign-in.
    fn enable_run_entry(name: &str) -> Result<(), String> {
        let exe = current_exe()?;
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let (run, _) = user
            .create_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .map_err(|e| e.to_string())?;
        run.set_value(name, &format!("\"{exe}\""))
            .map_err(|e| e.to_string())?;
        // Marked on in Task Manager's Startup tab, as the plugin does, so an
        // entry the user once turned off there does not stay off.
        let approved = match user.open_subkey_with_flags(STARTUP_APPROVED_KEY, KEY_SET_VALUE) {
            Ok(approved) => approved
                .set_raw_value(
                    name,
                    &RegValue {
                        bytes: STARTUP_APPROVED_ON.as_slice().into(),
                        vtype: RegType::REG_BINARY,
                    },
                )
                .map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        };
        // A failed enable reads as off in Settings: the entry must not be
        // left behind to start Zephyr anyway.
        if approved.is_err() {
            let _ = run.delete_value(name);
        }
        approved
    }

    pub(super) fn enable(app: &AppHandle) -> Result<(), String> {
        USER_CHANGED.store(true, Ordering::SeqCst);
        let _registration = serialized();
        register(app)
    }

    pub(super) fn disable(app: &AppHandle) -> Result<(), String> {
        USER_CHANGED.store(true, Ordering::SeqCst);
        let _registration = serialized();
        let manager = launcher(app)?;
        let task = delete_task();
        let run = manager.disable().map_err(|e| e.to_string()).and_then(|()| {
            // The plugin skips a machine-wide entry it may not delete, even
            // one turned off in Task Manager that could be turned on again.
            if run_value_present(&app.package_info().name)? {
                Err("the machine-wide Run entry needs administrator rights to remove".to_owned())
            } else {
                Ok(())
            }
        });
        task.and(run)
    }

    pub(super) fn is_enabled(app: &AppHandle) -> Result<bool, String> {
        let deadline = Instant::now() + STATE_TIMEOUT;
        wait_for_migration(deadline);
        let _registration = serialized_until(deadline)?;
        let manager = launcher(app)?;
        match query_task() {
            Ok(Some(task)) if task.enabled => Ok(true),
            Ok(_) => manager.is_enabled().map_err(|e| e.to_string()),
            // Registration falls back to the Run entry when Task Scheduler
            // fails, so a working Run entry still reads as on.
            Err(task_error) => match manager.is_enabled() {
                Ok(true) => Ok(true),
                _ => Err(task_error),
            },
        }
    }

    pub(super) fn migrate(app: &AppHandle) {
        let _registration = serialized();
        if USER_CHANGED.load(Ordering::SeqCst) {
            return;
        }
        let Ok(manager) = launcher(app) else {
            return;
        };
        // Registered, and not turned off in Task Manager.
        let has_run_entry = manager.is_enabled().unwrap_or(false);
        // When Task Scheduler cannot be asked, change nothing.
        let registered = match query_task() {
            Ok(registered) => registered,
            Err(e) => {
                crate::emit_warn!(
                    System,
                    SYS_AUTOSTART_TASK_FAILED,
                    "Could not check the logon task at startup: {e}"
                );
                return;
            }
        };
        let needs_task = match registered {
            // An older install registered only the Run entry, or the task is
            // gone (an uninstall before reinstalling) while the setting is
            // on. A Run entry the user turned off in Task Manager stays off.
            // A registry that cannot be read changes nothing.
            None => {
                has_run_entry || matches!(run_value_present(&app.package_info().name), Ok(false))
            }
            // A task the user disabled stays off, and a Run entry left beside
            // it must not start Zephyr instead.
            Some(task) if !task.enabled => {
                if has_run_entry {
                    clear_run_entry(&manager, "Could not remove the old Run entry");
                    // The plugin skips a machine-wide entry it cannot remove
                    // without elevation; it keeps starting Zephyr.
                    if manager.is_enabled().unwrap_or(true) {
                        crate::emit_warn!(
                            System,
                            SYS_AUTOSTART_TASK_FAILED,
                            "The Run entry beside the disabled logon task could not be removed; it still starts Zephyr at sign-in"
                        );
                    }
                }
                false
            }
            // The task still points at an executable that moved, or a Run
            // entry is left beside it.
            Some(task) => {
                has_run_entry
                    || current_exe()
                        .is_ok_and(|exe| task_xml::points_elsewhere(&task.command, &exe))
            }
        };
        if !needs_task {
            return;
        }
        if let Err(e) = register(app) {
            crate::emit_warn!(
                System,
                SYS_AUTOSTART_TASK_FAILED,
                "Could not move autostart onto the logon task: {e}"
            );
        }
    }
}

/// Builds and reads the Task Scheduler XML. Plain string work, kept apart so
/// it is tested on every platform.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod task_xml {
    /// The task's name: per account, since tasks share one folder
    /// machine-wide and a local and a domain account can share a user name.
    /// The uninstaller builds the same name.
    pub(super) fn task_name(user: &str, domain: &str) -> String {
        if user.is_empty() {
            "Zephyr Autostart".to_owned()
        } else if domain.is_empty() {
            format!("Zephyr Autostart ({user})")
        } else {
            format!("Zephyr Autostart ({user}@{domain})")
        }
    }

    pub(super) fn escape(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&apos;"),
                _ => out.push(c),
            }
        }
        out
    }

    fn unescape(text: &str) -> String {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }

    /// The task definition. Every setting below differs from the Task
    /// Scheduler default on purpose:
    /// - the trigger and principal are this user only, signed in, with no
    ///   elevation, so it never asks for UAC and never runs in another
    ///   user's session;
    /// - `ExecutionTimeLimit` `PT0S`: the default stops the task, and with it
    ///   Zephyr, after 72 hours;
    /// - `Priority` 4: the default 7 runs the process at below-normal CPU and
    ///   low I/O priority, which slows the proxy;
    /// - battery and idle conditions off, so it starts on a laptop unplugged;
    /// - `IgnoreNew` on top of Zephyr's own single-instance guard.
    pub(super) fn build(command: &str, user_id: &str) -> String {
        let user = if user_id.is_empty() {
            String::new()
        } else {
            format!("<UserId>{}</UserId>", escape(user_id))
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Author>Zephyr</Author>
    <Description>Starts Zephyr when you sign in. Turn it on or off in Zephyr's settings.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      {user}
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      {user}
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>false</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{command}"</Command>
    </Exec>
  </Actions>
</Task>
"#,
            command = escape(command),
        )
    }

    /// What a registered task says about itself.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct TaskState {
        /// The task as a whole is enabled (its `Settings`, not a trigger).
        pub(super) enabled: bool,
        /// The executable it starts, unquoted.
        pub(super) command: String,
    }

    /// The content of the first `tag` element, which may carry attributes.
    fn element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
        next_element(xml, tag).map(|(content, _)| content)
    }

    /// The content of every `tag` element, in order.
    fn elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
        let mut found = Vec::new();
        let mut rest = xml;
        while let Some((content, end)) = next_element(rest, tag) {
            found.push(content);
            let Some(after) = rest.get(end..) else { break };
            rest = after;
        }
        found
    }

    /// The first `tag` element's content and the offset just past it.
    fn next_element<'a>(xml: &'a str, tag: &str) -> Option<(&'a str, usize)> {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut from = 0;
        loop {
            let at = from + xml.get(from..)?.find(&open)? + open.len();
            let rest = xml.get(at..)?;
            match rest.chars().next()? {
                '>' => {
                    let len = rest.get(1..)?.find(&close)?;
                    return Some((rest.get(1..=len)?, at + 1 + len + close.len()));
                }
                c if c.is_whitespace() => {
                    let head = rest.find('>')?;
                    if rest.get(..head)?.ends_with('/') {
                        return Some(("", at + head + 1));
                    }
                    let body = rest.get(head + 1..)?;
                    let len = body.find(&close)?;
                    return Some((body.get(..len)?, at + head + 1 + len + close.len()));
                }
                // A longer tag name that starts with this one.
                _ => from = at,
            }
        }
    }

    fn not_false(value: &str) -> bool {
        !value.trim().eq_ignore_ascii_case("false")
    }

    pub(super) fn parse_state(xml: &str) -> TaskState {
        // Off when the task as a whole or every logon trigger is disabled.
        let task_enabled = element(xml, "Settings")
            .and_then(|settings| element(settings, "Enabled"))
            .is_none_or(not_false);
        // A task with no logon trigger never starts at sign-in; a trigger
        // without its own Enabled is on, and any one enabled trigger starts it.
        let trigger_enabled = elements(xml, "LogonTrigger")
            .into_iter()
            .any(|trigger| element(trigger, "Enabled").is_none_or(not_false));
        let enabled = task_enabled && trigger_enabled;
        let command = element(xml, "Command")
            .map(|value| unescape(value.trim()).trim_matches('"').to_owned())
            .unwrap_or_default();
        TaskState { enabled, command }
    }

    /// Whether `schtasks /Query /FO CSV /NH` output lists the task `name`
    /// (in the root folder, as Zephyr registers it).
    pub(super) fn listed(csv: &str, name: &str) -> bool {
        let wanted = format!("\"\\{name}\"");
        csv.lines().any(|line| {
            line.trim_start()
                .split(',')
                .next()
                .is_some_and(|first| first.eq_ignore_ascii_case(&wanted))
        })
    }

    /// Windows paths compare without regard to case.
    pub(super) fn same_command(registered: &str, exe: &str) -> bool {
        registered.trim_matches('"').to_lowercase() == exe.to_lowercase()
    }

    /// Whether the task starts another executable than `exe`. A path that
    /// came back through a code page that could not hold it is no proof of
    /// a move, so it does not count.
    pub(super) fn points_elsewhere(registered: &str, exe: &str) -> bool {
        !registered.contains(char::REPLACEMENT_CHARACTER) && !same_command(registered, exe)
    }

    #[cfg(test)]
    mod tests {
        use super::{build, listed, parse_state, points_elsewhere, same_command, task_name};

        const EXE: &str = r"C:\Users\A&B\AppData\Local\Zephyr\Zephyr.exe";

        #[test]
        fn task_runs_as_the_user_without_the_scheduler_defaults_that_hurt() {
            let xml = build(EXE, r"PC\A&B");
            // Trigger and principal both name this user, escaped.
            assert_eq!(xml.matches("<UserId>PC\\A&amp;B</UserId>").count(), 2);
            assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
            assert!(xml.contains("<RunLevel>LeastPrivilege</RunLevel>"));
            assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
            assert!(xml.contains("<Priority>4</Priority>"));
            assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
            assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
            assert!(xml.contains("<StopOnIdleEnd>false</StopOnIdleEnd>"));
            assert!(xml.contains("<RunOnlyIfIdle>false</RunOnlyIfIdle>"));
            assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>"));
            assert!(!xml.contains("HighestAvailable"));
        }

        #[test]
        fn reads_back_the_task_it_builds() {
            let state = parse_state(&build(EXE, "PC\\user"));
            assert!(state.enabled);
            assert_eq!(state.command, EXE);
            assert!(same_command(&state.command, &EXE.to_uppercase()));
        }

        #[test]
        fn a_task_disabled_in_task_scheduler_reads_as_off() {
            let xml = build(EXE, "PC\\user").replace(
                "<AllowStartOnDemand>true</AllowStartOnDemand>\n    <Enabled>true</Enabled>",
                "<AllowStartOnDemand>true</AllowStartOnDemand>\n    <Enabled>false</Enabled>",
            );
            // The trigger's own Enabled stays true; only the task's counts.
            assert!(!parse_state(&xml).enabled);
        }

        #[test]
        fn a_disabled_logon_trigger_reads_as_off() {
            let xml = build(EXE, "PC\\user").replacen(
                "<Enabled>true</Enabled>",
                "<Enabled>false</Enabled>",
                1,
            );
            assert!(xml.contains("<LogonTrigger>\n      <Enabled>false</Enabled>"));
            assert!(!parse_state(&xml).enabled);
        }

        #[test]
        fn a_task_without_a_logon_trigger_reads_as_off() {
            let xml = build(EXE, "PC\\user");
            let (head, rest) = xml.split_once("<Triggers>").unwrap_or_default();
            let (_, tail) = rest.split_once("</Triggers>").unwrap_or_default();
            assert!(!tail.is_empty());
            let without = format!("{head}<Triggers />{tail}");
            assert!(!without.contains("LogonTrigger"));
            assert!(!parse_state(&without).enabled);
        }

        #[test]
        fn reads_a_logon_trigger_with_an_id() {
            let on =
                build(EXE, "PC\\user").replace("<LogonTrigger>", "<LogonTrigger id=\"Logon\">");
            assert!(parse_state(&on).enabled);
            let off = on.replacen("<Enabled>true</Enabled>", "<Enabled>false</Enabled>", 1);
            assert!(!parse_state(&off).enabled);
        }

        #[test]
        fn any_enabled_logon_trigger_reads_as_on() {
            let one = build(EXE, "PC\\user");
            let (head, rest) = one.split_once("<LogonTrigger>").unwrap_or_default();
            let (trigger, tail) = rest.split_once("</LogonTrigger>").unwrap_or_default();
            assert!(trigger.contains("<Enabled>true</Enabled>"));
            let off = trigger.replace("<Enabled>true</Enabled>", "<Enabled>false</Enabled>");
            let both = |first: &str, second: &str| {
                format!(
                    "{head}<LogonTrigger>{first}</LogonTrigger><LogonTrigger id=\"Second\">{second}</LogonTrigger>{tail}"
                )
            };
            assert!(parse_state(&both(&off, trigger)).enabled);
            assert!(parse_state(&both(trigger, &off)).enabled);
            assert!(!parse_state(&both(&off, &off)).enabled);
            // A self-closing trigger has no Enabled of its own, so it is on.
            let closed = format!("{head}<LogonTrigger>{off}</LogonTrigger><LogonTrigger />{tail}");
            assert!(parse_state(&closed).enabled);
        }

        #[test]
        fn finds_the_task_in_the_listing() {
            let csv = "\r\nFolder: \\\r\n\"\\Other\",\"N/A\",\"Ready\"\r\n\"\\Zephyr Autostart (Juwan@PC)\",\"N/A\",\"Ready\"\r\n";
            assert!(listed(csv, "Zephyr Autostart (Juwan@PC)"));
            assert!(listed(csv, "zephyr autostart (juwan@pc)"));
            assert!(!listed(csv, "Zephyr Autostart (Juwan)"));
            assert!(!listed("", "Zephyr Autostart (Juwan@PC)"));
        }

        #[test]
        fn a_mangled_path_is_not_taken_for_a_move() {
            assert!(points_elsewhere(EXE, r"D:\Zephyr\Zephyr.exe"));
            assert!(!points_elsewhere(&EXE.to_uppercase(), EXE));
            assert!(!points_elsewhere("C:\\Users\\\u{FFFD}\\Zephyr.exe", EXE));
        }

        #[test]
        fn names_the_task_per_account() {
            assert_eq!(task_name("Juwan", "PC"), "Zephyr Autostart (Juwan@PC)");
            assert_eq!(task_name("Juwan", ""), "Zephyr Autostart (Juwan)");
            assert_eq!(task_name("", "PC"), "Zephyr Autostart");
        }
    }
}
