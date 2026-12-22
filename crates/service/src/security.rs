//! Security descriptors (in SDDL) for the service, its pipe and its files.

use crate::layout::is_sid_string;
use crate::protocol::{CONTROL_STOP_CORES, SERVICE_NAME};

/// Pipe rights for an allowed account: read and write, but not
/// `FILE_CREATE_PIPE_INSTANCE` (0x4), so it cannot open a server end of the
/// pipe and pose as the service. `FILE_GENERIC_READ | FILE_GENERIC_WRITE`
/// without that bit.
const PIPE_CLIENT_RIGHTS: &str = "0x12019b";

/// The rights the app opens the pipe with: read, write data and write
/// attributes (setting the pipe's mode). Within [`PIPE_CLIENT_RIGHTS`].
pub const PIPE_OPEN_RIGHTS: u32 = 0x0012_0089 | 0x0002 | 0x0100;

/// The pipe's security descriptor: full control for `SYSTEM` and (elevated)
/// Administrators, read/write for each account in `users`. Strings that are
/// not SIDs are left out. Protected, so nothing is inherited.
#[must_use]
pub fn pipe_sddl(users: &[String]) -> String {
    let mut sddl = String::from("D:P(A;;GA;;;SY)(A;;GA;;;BA)");
    for user in users.iter().filter(|user| is_sid_string(user)) {
        sddl.push_str("(A;;");
        sddl.push_str(PIPE_CLIENT_RIGHTS);
        sddl.push_str(";;;");
        sddl.push_str(user);
        sddl.push(')');
    }
    sddl
}

/// The service object's security descriptor.
///
/// `SYSTEM` and Administrators get everything (`DC` included, which
/// upgrading and removing the service need). Interactive users (`IU`) may
/// query it (`CC LC SW LO RC`) and start it (`RP`) when it stopped. Only the
/// accounts in `users` (those that installed it) may also send it
/// user-defined control codes (`CR`): their installer stops the cores with
/// `sc control ZephyrService 128` without elevation. Nobody else can stop
/// another account's core, and no user can stop, reconfigure or delete the
/// service. Service logons (`SU`) may query it. Strings that are not SIDs
/// are left out.
#[must_use]
pub fn service_sddl(users: &[String]) -> String {
    let mut sddl = String::from(
        "D:(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPLORC;;;IU)(A;;CCLCSWLORC;;;SU)",
    );
    for user in users.iter().filter(|user| is_sid_string(user)) {
        sddl.push_str("(A;;CCLCSWRPLOCRRC;;;");
        sddl.push_str(user);
        sddl.push(')');
    }
    sddl
}

/// The data directory's security descriptor: owned by Administrators, full
/// control for `SYSTEM` and Administrators, read and execute for Users (each
/// user's core copy runs as that user, and the app reads nothing else).
/// Protected (`P`) so `%ProgramData%`'s "users may create" entry is not
/// inherited, and inherited by everything inside (`OICI`).
#[must_use]
pub const fn data_dir_sddl() -> &'static str {
    "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)"
}

/// The `sc.exe` arguments that stop every core the service runs.
#[must_use]
pub fn stop_cores_sc_args() -> [String; 3] {
    [
        "control".to_owned(),
        SERVICE_NAME.to_owned(),
        CONTROL_STOP_CORES.to_string(),
    ]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{
        data_dir_sddl, pipe_sddl, service_sddl, stop_cores_sc_args, PIPE_CLIENT_RIGHTS,
        PIPE_OPEN_RIGHTS,
    };

    #[test]
    fn the_pipe_admits_only_listed_accounts_without_instance_creation() {
        let sddl = pipe_sddl(&[
            "S-1-5-21-1-2-3-1001".to_owned(),
            "S-1-5-21-1-2-3-1001)(A;;GA;;;WD".to_owned(),
            "WD".to_owned(),
        ]);
        assert_eq!(
            sddl,
            "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12019b;;;S-1-5-21-1-2-3-1001)"
        );
        // FILE_GENERIC_READ | FILE_GENERIC_WRITE minus FILE_CREATE_PIPE_INSTANCE.
        let rights = 0x0012_0089_u32 | 0x0012_0116;
        assert_eq!(format!("0x{:x}", rights & !0x4), "0x12019b");
        assert_eq!(pipe_sddl(&[]), "D:P(A;;GA;;;SY)(A;;GA;;;BA)");
        // The app asks for nothing the pipe does not grant it.
        let granted = u32::from_str_radix(PIPE_CLIENT_RIGHTS.trim_start_matches("0x"), 16).unwrap();
        assert_eq!(PIPE_OPEN_RIGHTS & !granted, 0);
        assert_eq!(PIPE_OPEN_RIGHTS & 0x4, 0);
    }

    #[test]
    fn only_installing_accounts_may_signal_the_service_and_nobody_may_stop_it() {
        let user = "S-1-5-21-1-2-3-1001";
        let sddl = service_sddl(&[user.to_owned(), "WD".to_owned()]);
        let ace = |who: &str| {
            sddl.split(')')
                .find(|ace| ace.ends_with(&format!(";;;{who}")))
                .unwrap_or_default()
                .to_owned()
        };
        let iu = ace("IU");
        assert!(iu.contains("LC") && iu.contains("RP"));
        for right in ["CR", "WP", "SD", "WD", "WO", "DC"] {
            assert!(!iu.contains(right), "{right}");
        }
        let allowed = ace(user);
        assert!(allowed.contains("CR") && allowed.contains("RP"));
        for right in ["WP", "SD", "WD", "WO", "DC"] {
            assert!(!allowed.contains(right), "{right}");
        }
        assert!(!sddl.contains(";;;WD)"));
        // Upgrading and removing open the service with SERVICE_ALL_ACCESS.
        for admin in ["SY", "BA"] {
            assert!(ace(admin).contains("DC"), "{admin}");
        }
    }

    #[test]
    fn the_data_directory_is_protected_and_admin_owned() {
        let sddl = data_dir_sddl();
        assert!(sddl.starts_with("O:BA"));
        assert!(sddl.contains("D:PAI"));
        assert!(!sddl.contains(";;;WD"));
        // Users: read, execute, synchronize; no write bits.
        assert!(sddl.ends_with("(A;OICI;0x1200a9;;;BU)"));
    }

    #[test]
    fn the_installer_hook_sends_the_stop_code() {
        assert_eq!(
            stop_cores_sc_args(),
            [
                "control".to_owned(),
                "ZephyrService".to_owned(),
                "128".to_owned()
            ]
        );
        let hooks = include_str!("../../../apps/desktop/src-tauri/windows/hooks.nsh");
        assert!(hooks.contains(&format!("sc.exe\" {}", stop_cores_sc_args().join(" "))));
    }
}
