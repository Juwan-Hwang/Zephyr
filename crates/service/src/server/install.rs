//! Installing, upgrading and removing the service (run elevated, through the
//! app's UAC prompt).

use std::path::Path;
use windows_sys::Win32::Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS};
use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, ACL, DACL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID,
};
use windows_sys::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_LOCAL_MACHINE, REG_MULTI_SZ, RRF_RT_REG_MULTI_SZ,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, SetServiceObjectSecurity, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_STATUS, SERVICE_WIN32_OWN_PROCESS,
};
use zephyr_service::layout::{
    decode_multi_sz, encode_multi_sz, with_user, AUTHORIZED_USERS_VALUE, PARAMETERS_KEY,
};
use zephyr_service::protocol::{SERVICE_DISPLAY_NAME, SERVICE_NAME};
use zephyr_service::security::{data_dir_sddl, service_sddl};
use zephyr_service::win::{
    last_error, open_service, query_state, wide, ScHandle, SecurityDescriptor, ServiceState,
};

/// How long to wait for the service to stop or start.
const SERVICE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

const SERVICE_DESCRIPTION: &str =
    "Runs the Zephyr core with administrator rights for TUN mode, for the accounts that installed it.";

/// Install the service, or upgrade it in place, and allow the calling
/// account to use it.
pub fn install() -> Result<(), String> {
    let sid = super::token::process_user_sid()?;
    // Removing a directory someone else created may need these; an
    // administrator holds both, and a failure shows up below anyway.
    for privilege in ["SeTakeOwnershipPrivilege", "SeRestorePrivilege"] {
        if let Err(e) = super::token::enable_privilege(privilege) {
            eprintln!("{e}");
        }
    }
    stop_existing_service()?;

    let layout = super::layout();
    secure_directory(layout.zephyr_dir())?;
    // Recreated from scratch inside the secured directory: anything already
    // there (left by an earlier version or planted by someone else) goes,
    // links included, so everything inside inherits the protected ACL.
    let service_dir = layout.service_dir();
    remove_tree_when_released(&service_dir)?;
    for dir in [layout.logs_dir(), layout.cores_dir()] {
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    std::fs::copy(&exe, layout.service_exe())
        .map_err(|e| format!("copying the service binary: {e}"))?;

    // An unreadable list fails the install rather than being replaced by
    // this account alone, which would lock out the others.
    let users = with_user(&read_authorized_users()?, &sid);
    register_service(&layout.service_exe(), &users)?;
    write_authorized_users(&users)?;
    stop_if_started_early()?;
    zephyr_service::win::start_service(SERVICE_WAIT)
        .map_err(|e| format!("starting the service failed: {e}"))?;
    super::log::write(&format!(
        "installed version {} for {sid} ({} account(s) allowed)",
        env!("CARGO_PKG_VERSION"),
        users.len()
    ));
    Ok(())
}

/// Stop and remove the service and its files. Files in use (this binary,
/// when it runs from the service directory) are removed at the next restart.
pub fn uninstall() -> Result<(), String> {
    match open_service(SERVICE_ALL_ACCESS) {
        Ok(service) => {
            stop_and_wait(&service)?;
            // SAFETY: `service` was opened with SERVICE_ALL_ACCESS (DELETE).
            if unsafe { DeleteService(service.raw()) } == 0 {
                return Err(format!("DeleteService failed: {}", last_error()));
            }
        }
        Err(ERROR_SERVICE_DOES_NOT_EXIST) => {}
        Err(e) => return Err(format!("opening the service failed: {e}")),
    }
    let layout = super::layout();
    // Files only in the directory an install made: never through a link,
    // nor in a directory another account made before any install.
    if !is_trusted_dir(&layout.service_dir()) {
        return Ok(());
    }
    for dir in [layout.logs_dir(), layout.cores_dir()] {
        let _ = remove_tree(&dir);
    }
    // This binary may be the one running (the app's uninstaller starts it
    // from the service directory). Renamed out of the way, its deletion at
    // the next restart cannot hit a service installed again before then.
    // Left in place when it can be neither removed nor renamed: a deletion
    // queued under its own name would hit a service installed again before
    // the restart.
    let installed_exe = layout.service_exe();
    let mut leftovers = Vec::new();
    if std::fs::remove_file(&installed_exe).is_err() && installed_exe.exists() {
        let parked = installed_exe.with_extension(format!("{}.old", std::process::id()));
        if std::fs::rename(&installed_exe, &parked).is_ok() {
            leftovers.push((parked, false));
        } else {
            super::log::write("the service binary is in use and stays until removed again");
        }
    }
    leftovers.extend([
        (layout.service_dir(), true),
        (layout.zephyr_dir().to_path_buf(), true),
    ]);
    for (path, is_dir) in leftovers {
        let removed = if is_dir {
            std::fs::remove_dir(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if removed.is_err() && path.exists() {
            delete_at_reboot(&path);
        }
    }
    Ok(())
}

/// The accounts allowed to use the service, from its registry key; none
/// when it cannot be read (the pipe then admits no one).
pub fn authorized_users() -> Vec<String> {
    read_authorized_users().unwrap_or_else(|e| {
        super::log::write(&e);
        Vec::new()
    })
}

/// The accounts allowed to use the service; none when the value is not set
/// yet, an error when it exists but cannot be read.
fn read_authorized_users() -> Result<Vec<String>, String> {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    let key = wide(PARAMETERS_KEY);
    let value = wide(AUTHORIZED_USERS_VALUE);
    let mut size = 0_u32;
    // SAFETY: both names are NUL-terminated; a null buffer asks for the size.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(Vec::new());
    }
    if status != 0 {
        return Err(format!("reading the allowed accounts failed: {status}"));
    }
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut buffer = vec![0_u16; usize::try_from(size).unwrap_or(0).div_ceil(2)];
    // SAFETY: `buffer` holds at least `size` bytes; the names are NUL-terminated.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != 0 {
        return Err(format!("reading the allowed accounts failed: {status}"));
    }
    buffer.truncate(usize::try_from(size).unwrap_or(0) / 2);
    Ok(decode_multi_sz(&buffer))
}

fn write_authorized_users(users: &[String]) -> Result<(), String> {
    let key = wide(PARAMETERS_KEY);
    let value = wide(AUTHORIZED_USERS_VALUE);
    let data = encode_multi_sz(users);
    let bytes = u32::try_from(data.len() * 2).map_err(|e| e.to_string())?;
    // Setting the value replaces it whole: the old list stays until the new
    // one is written.
    // SAFETY: the names are NUL-terminated and `data` holds `bytes` bytes.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            REG_MULTI_SZ,
            data.as_ptr().cast(),
            bytes,
        )
    };
    if status != 0 {
        return Err(format!("saving the allowed accounts failed: {status}"));
    }
    Ok(())
}

/// A user may start the service (a status check starts a stopped one)
/// between its registration and the new list of accounts being written; it
/// read the old list then. Stopped again here, the start that follows reads
/// the new one.
fn stop_if_started_early() -> Result<(), String> {
    let service =
        open_service(SERVICE_ALL_ACCESS).map_err(|e| format!("opening the service failed: {e}"))?;
    let deadline = std::time::Instant::now() + SERVICE_WAIT;
    loop {
        match query_state(&service) {
            Ok(ServiceState::Stopped | ServiceState::NotInstalled) => return Ok(()),
            Ok(ServiceState::Running { .. }) => return stop_and_wait(&service),
            Ok(ServiceState::Pending) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Ok(ServiceState::Pending) => return Err("the service did not settle".to_owned()),
            Err(e) => return Err(format!("querying the service failed: {e}")),
        }
    }
}

/// Stop the installed service, if any, so its binary can be replaced.
fn stop_existing_service() -> Result<(), String> {
    match open_service(SERVICE_ALL_ACCESS) {
        Ok(service) => stop_and_wait(&service),
        Err(ERROR_SERVICE_DOES_NOT_EXIST) => Ok(()),
        Err(e) => Err(format!("opening the service failed: {e}")),
    }
}

fn stop_and_wait(service: &ScHandle) -> Result<(), String> {
    let send_stop = || {
        // SAFETY: SERVICE_STATUS is plain integers; the call fills it.
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: `service` has SERVICE_STOP; a stopped or still starting
        // service just reports an error.
        unsafe { ControlService(service.raw(), SERVICE_CONTROL_STOP, &mut status) };
    };
    send_stop();
    let deadline = std::time::Instant::now() + SERVICE_WAIT;
    loop {
        match query_state(service) {
            Ok(ServiceState::Stopped) => return Ok(()),
            // A service still starting refused the stop: ask again once it runs.
            Ok(ServiceState::Running { .. }) if std::time::Instant::now() < deadline => {
                send_stop();
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Ok(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Ok(_) => return Err("the service did not stop".to_owned()),
            Err(e) => return Err(format!("querying the service failed: {e}")),
        }
    }
}

/// Create the service, or point the existing one at `exe`, and give it its
/// description and security descriptor (which lets `users` signal it).
fn register_service(exe: &Path, users: &[String]) -> Result<(), String> {
    // SAFETY: null names select the local, active database.
    let manager = ScHandle::new(unsafe {
        OpenSCManagerW(
            std::ptr::null(),
            std::ptr::null(),
            SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
        )
    })
    .ok_or_else(|| format!("OpenSCManagerW failed: {}", last_error()))?;
    let name = wide(SERVICE_NAME);
    let display = wide(SERVICE_DISPLAY_NAME);
    let command = wide(format!("\"{}\" run", exe.display()));
    // SAFETY: every string is NUL-terminated and outlives the call; a null
    // account means LocalSystem.
    let created = ScHandle::new(unsafe {
        CreateServiceW(
            manager.raw(),
            name.as_ptr(),
            display.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            command.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    });
    let service = match created {
        Some(service) => service,
        None if last_error() == ERROR_SERVICE_EXISTS => {
            let service = open_service(SERVICE_ALL_ACCESS)
                .map_err(|e| format!("opening the service failed: {e}"))?;
            let local_system = wide("LocalSystem");
            // SAFETY: `service` has SERVICE_CHANGE_CONFIG; the strings are
            // NUL-terminated; null pointers keep those settings unchanged.
            let ok = unsafe {
                ChangeServiceConfigW(
                    service.raw(),
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    command.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    local_system.as_ptr(),
                    std::ptr::null(),
                    display.as_ptr(),
                )
            };
            if ok == 0 {
                return Err(format!("ChangeServiceConfigW failed: {}", last_error()));
            }
            service
        }
        None => return Err(format!("CreateServiceW failed: {}", last_error())),
    };
    let mut description = wide(SERVICE_DESCRIPTION);
    let info = SERVICE_DESCRIPTIONW {
        lpDescription: description.as_mut_ptr(),
    };
    // SAFETY: `info` points at a NUL-terminated string alive for the call.
    unsafe {
        ChangeServiceConfig2W(
            service.raw(),
            SERVICE_CONFIG_DESCRIPTION,
            std::ptr::from_ref(&info).cast(),
        )
    };
    let descriptor = SecurityDescriptor::from_sddl(&service_sddl(users))
        .map_err(|e| format!("service security descriptor: {e}"))?;
    // SAFETY: `service` has WRITE_DAC and the descriptor is valid.
    if unsafe {
        SetServiceObjectSecurity(
            service.raw(),
            DACL_SECURITY_INFORMATION,
            descriptor.as_ptr(),
        )
    } == 0
    {
        return Err(format!("SetServiceObjectSecurity failed: {}", last_error()));
    }
    Ok(())
}

/// Create `dir` if needed and give it the data directory's owner and
/// protected ACL. An existing `dir` is kept only when it is a plain directory
/// the administrators or SYSTEM own and only they may change (one an earlier
/// install made); anything else (a link, a directory another account made,
/// or one whose ACL let other accounts change it, any of whom may still hold
/// it open with those rights) is moved out of the way (see `move_aside`) and
/// made again, with the protected ACL from the moment it exists.
fn secure_directory(dir: &Path) -> Result<(), String> {
    let reusable =
        is_plain_dir(dir) && owned_by_administrators(dir) && only_administrators_change(dir);
    let descriptor = SecurityDescriptor::from_sddl(data_dir_sddl())
        .map_err(|e| format!("directory security descriptor: {e}"))?;
    if !reusable {
        move_aside(dir)?;
        create_protected_dir(dir, &descriptor)?;
    }
    let mut owner: PSID = std::ptr::null_mut();
    let mut owner_defaulted = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut dacl_present = 0;
    let mut dacl_defaulted = 0;
    // SAFETY: the descriptor is valid; the owner pointer points into it and
    // stays valid while `descriptor` lives.
    let has_owner = unsafe {
        GetSecurityDescriptorOwner(descriptor.as_ptr(), &mut owner, &mut owner_defaulted)
    } != 0;
    // SAFETY: as above, for the DACL.
    let has_dacl = unsafe {
        GetSecurityDescriptorDacl(
            descriptor.as_ptr(),
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )
    } != 0;
    let ok = has_owner && has_dacl;
    if !ok || owner.is_null() || dacl.is_null() {
        return Err(format!(
            "reading the directory descriptor failed: {}",
            last_error()
        ));
    }
    let path = wide(dir.as_os_str());
    // SAFETY: `path` is NUL-terminated; owner and DACL point into `descriptor`.
    let status = unsafe {
        SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner,
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    if status != 0 {
        return Err(format!("securing {} failed: {status}", dir.display()));
    }
    Ok(())
}

/// Get `dir` out of the way without losing what is in it: a link is removed
/// (never followed), a directory another account made is renamed beside it,
/// and its files stay theirs.
fn move_aside(dir: &Path) -> Result<(), String> {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if is_link(&meta) || !meta.is_dir() {
        return remove_tree(dir);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut aside = dir.as_os_str().to_owned();
    aside.push(format!(".moved-{stamp}"));
    std::fs::rename(dir, &aside).map_err(|e| format!("moving {} aside failed: {e}", dir.display()))
}

/// Create the directory `dir` with `descriptor` as its security, in one step;
/// an existing one (made by someone else in the meantime) is an error.
fn create_protected_dir(dir: &Path, descriptor: &SecurityDescriptor) -> Result<(), String> {
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    let path = wide(dir.as_os_str());
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
            .map_err(|e| e.to_string())?,
        lpSecurityDescriptor: descriptor.as_ptr(),
        bInheritHandle: 0,
    };
    // SAFETY: `path` is NUL-terminated; `attributes` points to a valid
    // descriptor that outlives the call.
    if unsafe { CreateDirectoryW(path.as_ptr(), &attributes) } == 0 {
        return Err(format!(
            "creating {} failed: {}",
            dir.display(),
            last_error()
        ));
    }
    Ok(())
}

/// Whether `path` is owned by the administrators or SYSTEM.
fn owned_by_administrators(path: &Path) -> bool {
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL};
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
    use windows_sys::Win32::Security::{
        IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid, PSECURITY_DESCRIPTOR,
    };
    let wide_path = wide(path.as_os_str());
    let mut owner: PSID = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `wide_path` is NUL-terminated; the out-pointers are valid, and
    // `owner` points into `descriptor`, freed below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    // SAFETY: `owner`, when set, is a valid SID inside `descriptor`.
    let is = |kind| unsafe { IsWellKnownSid(owner, kind) } != 0;
    let trusted = status == 0
        && !owner.is_null()
        && (is(WinBuiltinAdministratorsSid) || is(WinLocalSystemSid));
    if !descriptor.is_null() {
        // SAFETY: allocated by GetNamedSecurityInfoW with LocalAlloc.
        unsafe { LocalFree(descriptor as HLOCAL) };
    }
    trusted
}

/// Whether the ACL of `path` lets only the administrators and SYSTEM change
/// it (see `grants_change`); entries that only children inherit, and deny
/// entries, change nothing here. A missing ACL (everyone may do anything), an
/// unreadable one or an entry of another kind counts as no.
fn only_administrators_change(path: &Path) -> bool {
    use windows_sys::Win32::Foundation::{LocalFree, HLOCAL};
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
    use windows_sys::Win32::Security::{
        GetAce, IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE,
        ACE_HEADER, INHERIT_ONLY_ACE, PSECURITY_DESCRIPTOR,
    };
    use zephyr_service::security::grants_change;
    // ACCESS_ALLOWED_ACE_TYPE and ACCESS_DENIED_ACE_TYPE (winnt.h).
    const ALLOWED: u8 = 0;
    const DENIED: u8 = 1;
    let wide_path = wide(path.as_os_str());
    // The out-values start zeroed (null) and are only used once the call
    // succeeded and filled them in.
    let mut dacl_out = std::mem::MaybeUninit::<*mut ACL>::zeroed();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `wide_path` is NUL-terminated; the out-pointers are valid, and
    // the ACL points into `descriptor`, freed below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl_out.as_mut_ptr(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    // SAFETY: zero-initialised, so always a valid (possibly null) pointer.
    let dacl = unsafe { dacl_out.assume_init() };
    let mut only = status == 0 && !dacl.is_null();
    if only {
        // SAFETY: `dacl` is a valid ACL inside `descriptor`.
        let count = unsafe { (*dacl).AceCount };
        for index in 0..u32::from(count) {
            let mut ace_out = std::mem::MaybeUninit::<*mut core::ffi::c_void>::zeroed();
            // SAFETY: `index` is below the ACL's entry count.
            let got = unsafe { GetAce(dacl, index, ace_out.as_mut_ptr()) } != 0;
            // SAFETY: zero-initialised, so always a valid (possibly null) pointer.
            let ace = unsafe { ace_out.assume_init() };
            if !got || ace.is_null() {
                only = false;
                break;
            }
            // SAFETY: every entry starts with an ACE_HEADER.
            let header = unsafe { *ace.cast::<ACE_HEADER>() };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 || header.AceType == DENIED {
                continue;
            }
            if header.AceType != ALLOWED {
                only = false;
                break;
            }
            let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: an allow entry is an ACCESS_ALLOWED_ACE.
            let mask = unsafe { (*allowed).Mask };
            // SAFETY: as above; its SID starts at SidStart.
            let sid =
                unsafe { std::ptr::addr_of_mut!((*allowed).SidStart) }.cast::<core::ffi::c_void>();
            // SAFETY: `sid` points at the entry's SID.
            let is = |kind| unsafe { IsWellKnownSid(sid, kind) } != 0;
            if grants_change(mask) && !is(WinBuiltinAdministratorsSid) && !is(WinLocalSystemSid) {
                only = false;
                break;
            }
        }
    }
    if !descriptor.is_null() {
        // SAFETY: allocated by GetNamedSecurityInfoW with LocalAlloc.
        unsafe { LocalFree(descriptor as HLOCAL) };
    }
    only
}

/// Whether `path` is a directory and not a link.
fn is_plain_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
}

/// Whether `dir` lies in the protected data directory the installer made:
/// that directory is owned by the administrators or SYSTEM, only they may
/// change it (see `only_administrators_change`), and it and every
/// directory down to `dir` is a plain directory, never a link. Writing or
/// removing there as SYSTEM cannot be redirected elsewhere. Before an install
/// `%ProgramData%\Zephyr` may be anything another account made.
pub fn is_trusted_dir(dir: &Path) -> bool {
    let layout = super::layout();
    let root = layout.zephyr_dir();
    let Ok(rest) = dir.strip_prefix(root) else {
        return false;
    };
    if !is_plain_dir(root) || !owned_by_administrators(root) || !only_administrators_change(root) {
        return false;
    }
    let mut current = root.to_path_buf();
    rest.components().all(|part| {
        current.push(part);
        is_plain_dir(&current)
    })
}

/// Remove `path` and everything below it; a link is removed itself, never
/// followed. A missing path is fine.
fn remove_tree(path: &Path) -> Result<(), String> {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    let removed = if is_link(&meta) || !meta.is_dir() {
        std::fs::remove_dir(path).or_else(|_| std::fs::remove_file(path))
    } else {
        std::fs::remove_dir_all(path)
    };
    removed.map_err(|e| format!("removing {} failed: {e}", path.display()))
}

/// Whether `meta` is a link of any kind: a symbolic link, a junction or any
/// other reparse point, which is never followed.
pub fn is_link(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// `remove_tree`, retried for a few seconds: a service that reported
/// stopped may not have exited yet, and its running binary cannot be removed.
fn remove_tree_when_released(path: &Path) -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match remove_tree(path) {
            Ok(()) => return Ok(()),
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Have Windows delete `path` at the next restart.
fn delete_at_reboot(path: &Path) {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
    let wide_path = wide(path.as_os_str());
    // SAFETY: `wide_path` is NUL-terminated; a null target means delete.
    unsafe {
        MoveFileExW(
            wide_path.as_ptr(),
            std::ptr::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    };
}
