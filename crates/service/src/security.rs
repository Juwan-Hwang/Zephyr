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

/// The rights [`data_dir_sddl`] gives Users: read and execute
/// (`FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`), nothing that changes the
/// directory, what is in it, or who may change it.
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
        data_dir_sddl, grants_change, pipe_sddl, service_sddl, stop_cores_sc_args,
        PIPE_CLIENT_RIGHTS, PIPE_OPEN_RIGHTS, READ_EXECUTE_RIGHTS,
    };
    use crate::protocol::SERVICE_NAME;

    #[test]
    fn only_read_and_execute_leave_a_directory_unchanged() {
        assert!(!grants_change(READ_EXECUTE_RIGHTS));
        assert!(!grants_change(0x0012_0089)); // read only
        assert!(data_dir_sddl().contains("0x1200a9;;;BU"));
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

    /// The MSI's fragment (apps/desktop/src-tauri/windows/service.wxs), with
    /// the XML quote entity resolved.
    fn msi_fragment() -> String {
        include_str!("../../../apps/desktop/src-tauri/windows/service.wxs").replace("&quot;", "\"")
    }

    /// The element of `fragment` that opens with `start` (up to its `>`).
    fn element<'a>(fragment: &'a str, start: &str) -> &'a str {
        let from = fragment.find(start).unwrap();
        let len = fragment[from..].find('>').unwrap();
        &fragment[from..from + len]
    }

    #[test]
    fn the_msi_sends_the_same_stop_code_as_the_nsis_hook() {
        let fragment = msi_fragment();
        assert!(fragment.contains(&format!(
            "\"[System64Folder]sc.exe\" {}",
            stop_cores_sc_args().join(" ")
        )));
        // Through the 64-bit entry (redirection off), whose immediate
        // command line property is WixQuietExec64CmdLine.
        let stop_cores = element(&fragment, r#"<CustomAction Id="ZephyrStopServiceCores""#);
        assert!(
            stop_cores.contains(r#"DllEntry="WixQuietExec64""#),
            "{stop_cores}"
        );
        assert!(
            element(&fragment, r#"<SetProperty Id="WixQuietExec64CmdLine""#)
                .contains("ZephyrSetStopServiceCoresCmd")
        );
        // Before files are checked for use, on every run.
        assert!(fragment
            .contains(r#"<Custom Action="ZephyrStopServiceCores" Before="InstallValidate" />"#));
    }

    #[test]
    fn the_msi_removes_the_service_only_on_a_full_uninstall() {
        let fragment = msi_fragment();
        let command = format!(
            r#""[CommonAppDataFolder]Zephyr\service\{}" uninstall"#,
            crate::layout::SERVICE_BINARY
        );
        assert!(fragment.contains(&command), "{command}");
        assert!(fragment.contains(&format!(
            r#"Key="SYSTEM\CurrentControlSet\Services\{SERVICE_NAME}""#
        )));
        let uninstall = element(&fragment, r#"<CustomAction Id="ZephyrUninstallService""#);
        // Only once the uninstall has succeeded (a rollback keeps the
        // service), as LocalSystem.
        assert!(uninstall.contains(r#"Execute="commit""#));
        assert!(uninstall.contains(r#"Impersonate="no""#));
        // Not when an upgrade removes the old version, and only when the
        // service is registered with the very command line its install
        // gives it (the file the service manager runs as LocalSystem
        // anyway); the same for the command it runs.
        let own = r#"(REMOVE = "ALL") AND NOT UPGRADINGPRODUCTCODE AND (ZEPHYRSERVICEIMAGE ~= ZephyrServiceOwnImage OR ZEPHYRSERVICEIMAGE ~= ZephyrServiceOwnImageExpand)"#;
        assert_eq!(fragment.matches(own).count(), 2);
        let image = format!(
            r#"Value=""[CommonAppDataFolder]Zephyr\service\{}" run""#,
            crate::layout::SERVICE_BINARY
        );
        assert!(
            element(&fragment, r#"<SetProperty Id="ZephyrServiceOwnImage""#).contains(&image),
            "{image}"
        );
        // AppSearch reads a REG_EXPAND_SZ value (what CreateService writes)
        // with a "#%" prefix.
        assert!(element(
            &fragment,
            r#"<SetProperty Id="ZephyrServiceOwnImageExpand""#
        )
        .contains(r##"Value="#%[ZephyrServiceOwnImage]""##));
        // Any other registration (another ImagePath, or a binary that is
        // gone) is stopped and deleted by net.exe and sc.exe, which run none
        // of the service's files; stopping it first keeps sc delete from
        // leaving a running service marked for deletion.
        assert!(fragment.contains(&format!(r#""[System64Folder]net.exe" stop {SERVICE_NAME}"#)));
        assert!(fragment.contains(&format!(
            r#""[System64Folder]sc.exe" delete {SERVICE_NAME}"#
        )));
        let stop = element(&fragment, r#"<CustomAction Id="ZephyrStopService""#);
        // WixCA is 32-bit: only WixQuietExec64 turns WOW64 redirection off,
        // so [System64Folder] really is the native System32.
        assert!(stop.contains(r#"DllEntry="WixQuietExec64""#), "{stop}");
        assert!(stop.contains(r#"Execute="commit""#));
        assert!(stop.contains(r#"Impersonate="no""#));
        let delete = element(&fragment, r#"<CustomAction Id="ZephyrDeleteService""#);
        assert!(delete.contains(r#"DllEntry="WixQuietExec64""#), "{delete}");
        assert!(delete.contains(r#"Execute="commit""#));
        assert!(delete.contains(r#"Impersonate="no""#));
        let registered = r#"(REMOVE = "ALL") AND NOT UPGRADINGPRODUCTCODE AND ZEPHYRSERVICEIMAGE]"#;
        assert_eq!(fragment.matches(registered).count(), 4);
        // The service's own command first, then the stop, then the delete:
        // each has nothing left to do after the previous one.
        assert!(fragment
            .contains(r#"<Custom Action="ZephyrUninstallService" Before="ZephyrStopService">"#));
        assert!(fragment
            .contains(r#"<Custom Action="ZephyrStopService" Before="ZephyrDeleteService">"#));
        assert!(
            fragment.contains(r#"<Custom Action="ZephyrDeleteService" Before="InstallFinalize">"#)
        );
        // "Registered" comes from the registry search: a search property
        // must be public (WiX rejects anything else) and Secure, or a full-UI
        // uninstall, whose AppSearch runs on the client, never passes it to
        // the elevated side and leaves the service behind.
        let property = element(&fragment, r#"<Property Id="ZEPHYRSERVICEIMAGE""#);
        assert!(property.contains(r#"Secure="yes""#), "{property}");
        assert_eq!(fragment.matches("<Property ").count(), 1);
    }

    #[test]
    fn no_msi_service_action_can_fail_the_install() {
        let fragment = msi_fragment();
        let actions: Vec<&str> = fragment
            .match_indices("<CustomAction ")
            .map(|(at, _)| element(&fragment[at..], "<CustomAction "))
            .collect();
        assert_eq!(actions.len(), 4);
        for action in actions {
            assert!(action.contains(r#"Return="ignore""#), "{action}");
        }
    }

    #[test]
    fn the_msi_bundle_links_the_service_fragment() {
        let conf: serde_json::Value = serde_json::from_str(include_str!(
            "../../../apps/desktop/src-tauri/tauri.conf.json"
        ))
        .unwrap();
        let list = |key: &str| -> Vec<String> {
            conf.pointer(&format!("/bundle/windows/wix/{key}"))
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        // Relative to src-tauri, where the Tauri CLI runs the bundler.
        assert!(list("fragmentPaths").contains(&"./windows/service.wxs".to_owned()));
        // WiX links the fragment only through something it references.
        let refs = list("componentGroupRefs");
        assert!(!refs.is_empty());
        let fragment = msi_fragment();
        for id in refs {
            assert!(
                fragment.contains(&format!(r#"<ComponentGroup Id="{id}""#)),
                "{id}"
            );
        }
    }
}
