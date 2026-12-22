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
    // Taking over a directory someone else created needs these; an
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

    let users = with_user(&authorized_users(), &sid);
    register_service(&layout.service_exe(), &users)?;
    write_authorized_users(&users)?;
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
    for dir in [layout.logs_dir(), layout.cores_dir()] {
        let _ = remove_tree(&dir);
    }
    // This binary may be the one running (the app's uninstaller starts it
    // from the service directory). Renamed out of the way, its deletion at
    // the next restart cannot hit a service installed again before then.
    let installed_exe = layout.service_exe();
    let service_exe = if std::fs::remove_file(&installed_exe).is_err() && installed_exe.exists() {
        let parked = installed_exe.with_extension(format!("{}.old", std::process::id()));
        std::fs::rename(&installed_exe, &parked).map_or(installed_exe, |()| parked)
    } else {
        installed_exe
    };
    for (path, is_dir) in [
        (service_exe, false),
        (layout.service_dir(), true),
        (layout.zephyr_dir().to_path_buf(), true),
    ] {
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

/// The accounts allowed to use the service, from its registry key.
pub fn authorized_users() -> Vec<String> {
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
    if status != 0 || size == 0 {
        return Vec::new();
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
        return Vec::new();
    }
    buffer.truncate(usize::try_from(size).unwrap_or(0) / 2);
    decode_multi_sz(&buffer)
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

/// Stop the installed service, if any, so its binary can be replaced.
fn stop_existing_service() -> Result<(), String> {
    match open_service(SERVICE_ALL_ACCESS) {
        Ok(service) => stop_and_wait(&service),
        Err(ERROR_SERVICE_DOES_NOT_EXIST) => Ok(()),
        Err(e) => Err(format!("opening the service failed: {e}")),
    }
}

fn stop_and_wait(service: &ScHandle) -> Result<(), String> {
    // SAFETY: SERVICE_STATUS is plain integers; the call fills it.
    let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: `service` has SERVICE_STOP; a stopped service just reports an error.
    unsafe { ControlService(service.raw(), SERVICE_CONTROL_STOP, &mut status) };
    let deadline = std::time::Instant::now() + SERVICE_WAIT;
    loop {
        match query_state(service) {
            Ok(ServiceState::Stopped) => return Ok(()),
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

/// Create `dir` if needed (replacing a link of that name) and give it the
/// data directory's owner and protected ACL.
fn secure_directory(dir: &Path) -> Result<(), String> {
    if std::fs::symlink_metadata(dir).is_ok_and(|meta| is_link(&meta)) {
        std::fs::remove_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let descriptor = SecurityDescriptor::from_sddl(data_dir_sddl())
        .map_err(|e| format!("directory security descriptor: {e}"))?;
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
fn is_link(meta: &std::fs::Metadata) -> bool {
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
