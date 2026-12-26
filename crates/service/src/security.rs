//! Security descriptors (in SDDL) for the service, its pipe and its files.

use crate::layout::is_sid_string;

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

/// Only elevated service management may stop all users' cores. An authorized
/// pipe client can stop just its own instance. Interactive users may query
/// and start the service.
#[must_use]
pub const fn service_sddl() -> &'static str {
    "D:(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWRPLORC;;;IU)(A;;CCLCSWLORC;;;SU)"
}

/// Host copies include sensitive configuration. No read or execution rights
/// for ordinary accounts. The kernel uses the caller's elevated primary token.
#[must_use]
pub const fn data_dir_sddl() -> &'static str {
    "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
}

/// Maximum read-only mask accepted on an old installation root. New
/// installations remove this legacy grant before creating any snapshots.
pub const READ_EXECUTE_RIGHTS: u32 = 0x0012_00a9;

/// Whether an access mask an entry grants to an account other than the
/// administrators or `SYSTEM` lets it change anything: write, append,
/// delete, change the ACL or the owner, or a generic right. An existing data
/// directory with such an entry was not made by the installer (or was
/// changed since), and is not reused: someone may hold a handle opened with
/// those rights, which outlives the installer's new ACL.
#[must_use]
pub const fn grants_change(mask: u32) -> bool {
    mask & !READ_EXECUTE_RIGHTS != 0
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{
        data_dir_sddl, grants_change, pipe_sddl, service_sddl, PIPE_CLIENT_RIGHTS,
        PIPE_OPEN_RIGHTS, READ_EXECUTE_RIGHTS,
    };

    #[test]
    fn only_read_and_execute_leave_a_directory_unchanged() {
        assert!(!grants_change(READ_EXECUTE_RIGHTS));
        assert!(!grants_change(0x0012_0089)); // read only
        assert!(!data_dir_sddl().contains(";;;BU"));
        assert!(grants_change(0x0004_0000)); // WRITE_DAC
        assert!(grants_change(0x0008_0000)); // WRITE_OWNER
        assert!(grants_change(0x0001_0000)); // DELETE
        assert!(grants_change(0x0000_0002)); // FILE_ADD_FILE
        assert!(grants_change(0x0000_0004)); // FILE_ADD_SUBDIRECTORY
        assert!(grants_change(0x001f_01ff)); // FILE_ALL_ACCESS
        assert!(grants_change(0x1000_0000)); // GENERIC_ALL
        assert!(grants_change(0x4000_0000)); // GENERIC_WRITE
    }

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
    fn only_administrators_can_stop_other_accounts_or_read_snapshots() {
        let scm = service_sddl();
        for grant in scm
            .split(')')
            .filter(|entry| entry.ends_with(";;;IU") || entry.ends_with(";;;SU"))
        {
            for right in ["CR", "WP", "SD", "WD", "WO", "DC"] {
                assert!(!grant.contains(right));
            }
        }
        assert_eq!(
            data_dir_sddl(),
            "O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
        );
    }
}
