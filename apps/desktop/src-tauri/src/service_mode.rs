//! Windows privileged TUN service status and bounded control-plane access.
//!
//! Process ownership is kept in the core supervisor. This module owns only
//! service discovery and user-facing lifecycle commands; Windows-specific
//! launch integration is added at the supervisor boundary.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TunServiceStatus {
    pub state: &'static str,
    pub version: Option<String>,
    pub detail: Option<String>,
}

#[cfg(any(test, target_os = "windows"))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Probe {
    Ready { version: String },
    NotInstalled,
    NotAuthorized,
    Outdated,
    Unavailable(String),
}

#[cfg(any(test, target_os = "windows"))]
impl Probe {
    fn status(self) -> TunServiceStatus {
        let (state, version, detail) = match self {
            Self::Ready { version } => ("ready", Some(version), None),
            Self::NotInstalled => ("not_installed", None, None),
            Self::NotAuthorized => ("not_authorized", None, None),
            Self::Outdated => ("outdated", None, None),
            Self::Unavailable(detail) => ("unavailable", None, Some(detail)),
        };
        TunServiceStatus {
            state,
            version,
            detail,
        }
    }
}

#[cfg(any(test, target_os = "windows"))]
fn probe_error(error: &zephyr_service::client_error::ClientError) -> Probe {
    use zephyr_service::client_error::ClientError;
    use zephyr_service::protocol::ErrorCode;
    match error {
        ClientError::NotInstalled => Probe::NotInstalled,
        ClientError::AccessDenied
        | ClientError::Service {
            code: ErrorCode::NotAuthorized,
        } => Probe::NotAuthorized,
        ClientError::Outdated { .. }
        | ClientError::Service {
            code: ErrorCode::ProtocolMismatch,
        } => Probe::Outdated,
        ClientError::NotRunning
        | ClientError::UntrustedServer
        | ClientError::TimedOut { .. }
        | ClientError::Io(_)
        | ClientError::Service { .. } => Probe::Unavailable(error.to_string()),
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::{probe_error, Probe, TunServiceStatus};
    use std::time::Duration;
    use zephyr_service::client::Connection;

    const SERVICE_START_TIMEOUT: Duration = Duration::from_secs(10);

    pub fn status(passive: bool) -> TunServiceStatus {
        match Connection::open() {
            Ok(connection) => Probe::Ready {
                version: connection.version().to_owned(),
            }
            .status(),
            Err(zephyr_service::client_error::ClientError::NotRunning) if !passive => {
                match zephyr_service::win::start_service(SERVICE_START_TIMEOUT) {
                    Ok(_) => Connection::open().map_or_else(
                        |error| probe_error(&error).status(),
                        |connection| {
                            Probe::Ready {
                                version: connection.version().to_owned(),
                            }
                            .status()
                        },
                    ),
                    Err(code) => {
                        Probe::Unavailable(format!("service start failed: {code}")).status()
                    }
                }
            }
            Err(error) => probe_error(&error).status(),
        }
    }
}

#[tauri::command]
pub async fn get_tun_service_status(passive: Option<bool>) -> TunServiceStatus {
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || windows::status(passive.unwrap_or(false)))
            .await
            .unwrap_or(TunServiceStatus {
                state: "unavailable",
                version: None,
                detail: Some("service status worker failed".to_owned()),
            })
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = passive;
        TunServiceStatus {
            state: "unsupported",
            version: None,
            detail: None,
        }
    }
}

#[cfg(target_os = "windows")]
fn bundled_service_exe(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager as _;
    let name = zephyr_service::layout::SERVICE_BINARY;
    let bundled = app
        .path()
        .resource_dir()
        .ok()
        .map(|directory| directory.join("service").join(name));
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|directory| directory.join(name)));
    bundled
        .into_iter()
        .chain(beside)
        .find(|path| path.is_file())
}

#[cfg(target_os = "windows")]
async fn run_service_command(app: tauri::AppHandle, command: &'static str) -> Result<(), String> {
    use tauri::Manager as _;
    let _start = crate::core_manager::core::CORE_START_LOCK
        .try_lock()
        .map_err(|_| "TUN_SERVICE_ACTIVE")?;
    // Pending recovery can require an upgrade, but not silent removal of protection.
    if crate::kernel::guard::armed() || (command == "uninstall" && crate::kernel::guard::pending())
    {
        return Err("TUN_SERVICE_ACTIVE".to_owned());
    }
    let state = app.state::<crate::CoreState>();
    let hosted = state
        .0
        .try_lock()
        .map_err(|_| "TUN_SERVICE_ACTIVE")?
        .process()
        .is_some_and(|child| child.is_local() != Some(true));
    if hosted {
        return Err("TUN_SERVICE_ACTIVE".to_owned());
    }
    let exe = bundled_service_exe(&app).ok_or_else(|| "service_missing".to_owned())?;
    let code = tokio::task::spawn_blocking(move || {
        crate::elevation::run_elevated_and_wait(&exe, command, std::time::Duration::from_secs(120))
    })
    .await
    .map_err(|error| format!("{command}_failed: {error}"))??;
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{command}_failed: exit code {code}"))
    }
}

#[cfg(target_os = "windows")]
#[tauri::command]
pub async fn install_tun_service(app: tauri::AppHandle) -> Result<TunServiceStatus, String> {
    run_service_command(app, "install").await?;
    Ok(get_tun_service_status(None).await)
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
pub async fn install_tun_service() -> Result<TunServiceStatus, String> {
    Err("unsupported".to_owned())
}

#[cfg(target_os = "windows")]
#[tauri::command]
pub async fn uninstall_tun_service(app: tauri::AppHandle) -> Result<bool, String> {
    run_service_command(app, "uninstall").await?;
    Ok(true)
}

#[cfg(not(target_os = "windows"))]
#[tauri::command]
pub async fn uninstall_tun_service() -> Result<bool, String> {
    Err("unsupported".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{probe_error, Probe};
    use zephyr_service::client_error::ClientError;
    use zephyr_service::protocol::ErrorCode;

    #[test]
    fn service_errors_have_stable_user_facing_states() {
        assert_eq!(probe_error(&ClientError::NotInstalled), Probe::NotInstalled);
        assert_eq!(
            probe_error(&ClientError::Service {
                code: ErrorCode::NotAuthorized,
            }),
            Probe::NotAuthorized
        );
        assert_eq!(
            probe_error(&ClientError::Outdated { protocol: 2 }),
            Probe::Outdated
        );
        assert!(matches!(
            probe_error(&ClientError::TimedOut { step: "hello" }),
            Probe::Unavailable(_)
        ));
    }

    #[test]
    fn probe_status_redacts_transport_details_from_ready_state() {
        let status = Probe::Ready {
            version: "0.1.0".to_owned(),
        }
        .status();
        assert_eq!(status.state, "ready");
        assert_eq!(status.version.as_deref(), Some("0.1.0"));
        assert_eq!(status.detail, None);
    }
}
