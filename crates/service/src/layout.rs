//! Where the service keeps its files, and the account list it keeps in the
//! registry.
//!
//! Everything lives in `%ProgramData%\Zephyr\service`, not in the app's
//! install directory, so app updates (the built-in updater or an installer
//! downloaded by hand) never touch the running service or its core:
//!
//! ```text
//! %ProgramData%\Zephyr\                    owned by Administrators, protected ACL
//!   service\
//!     zephyr-service.exe                   the installed service binary
//!     logs\service.log                     the service's own log
//!     core\<user SID>\zephyr-mihomo.exe    each user's core copy, run from here
//! ```

use std::path::{Path, PathBuf};

/// The service's executable name.
pub const SERVICE_BINARY: &str = "zephyr-service.exe";

/// Registry key (under `HKEY_LOCAL_MACHINE`) holding the accounts allowed to
/// use the service. Removed with the service.
pub const PARAMETERS_KEY: &str = r"SYSTEM\CurrentControlSet\Services\ZephyrService\Parameters";

/// The `REG_MULTI_SZ` value under [`PARAMETERS_KEY`] listing allowed SIDs.
pub const AUTHORIZED_USERS_VALUE: &str = "AuthorizedUsers";

/// The service's file layout under a `%ProgramData%` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    /// The layout under `program_data` (`%ProgramData%`).
    #[must_use]
    pub fn new(program_data: &Path) -> Self {
        Self {
            root: program_data.join("Zephyr"),
        }
    }

    /// `%ProgramData%\Zephyr`, secured together with the service directory:
    /// whoever could rename the service directory could swap the binary.
    #[must_use]
    pub fn zephyr_dir(&self) -> &Path {
        &self.root
    }

    /// `%ProgramData%\Zephyr\service`.
    #[must_use]
    pub fn service_dir(&self) -> PathBuf {
        self.root.join("service")
    }

    /// The installed service binary.
    #[must_use]
    pub fn service_exe(&self) -> PathBuf {
        self.service_dir().join(SERVICE_BINARY)
    }

    /// The service's own log directory.
    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        self.service_dir().join("logs")
    }

    /// The service's own log.
    #[must_use]
    pub fn service_log(&self) -> PathBuf {
        self.logs_dir().join("service.log")
    }

    /// Where the core copies live.
    #[must_use]
    pub fn cores_dir(&self) -> PathBuf {
        self.service_dir().join("core")
    }

    /// The core copy run for the account `sid`; `None` for a string that is
    /// not a SID, so nothing but a SID ever becomes a path component.
    #[must_use]
    pub fn core_exe(&self, sid: &str) -> Option<PathBuf> {
        is_sid_string(sid).then(|| {
            self.cores_dir()
                .join(sid)
                .join(crate::protocol::CORE_BINARY)
        })
    }
}

/// Whether `value` is a SID in string form (`S-1-5-21-…`): `S-1-`, then
/// dash-separated decimal numbers. Nothing else (no separators, no dots).
#[must_use]
pub fn is_sid_string(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("S-1-") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    (1..=16).contains(&parts.len())
        && parts.iter().all(|part| {
            !part.is_empty() && part.len() <= 10 && part.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Strings as a `REG_MULTI_SZ` value: each one NUL-terminated, then a final
/// NUL, in UTF-16.
#[must_use]
pub fn encode_multi_sz(values: &[String]) -> Vec<u16> {
    let mut wide: Vec<u16> = values
        .iter()
        .flat_map(|value| value.encode_utf16().chain(std::iter::once(0)))
        .collect();
    wide.push(0);
    wide
}

/// The strings in a `REG_MULTI_SZ` value; empty strings are skipped, and a
/// missing final terminator is tolerated.
#[must_use]
pub fn decode_multi_sz(wide: &[u16]) -> Vec<String> {
    wide.split(|&c| c == 0)
        .filter(|value| !value.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// `users` with `sid` added (once), keeping only valid SIDs.
#[must_use]
pub fn with_user(users: &[String], sid: &str) -> Vec<String> {
    let mut updated: Vec<String> = users
        .iter()
        .filter(|user| is_sid_string(user))
        .cloned()
        .collect();
    if is_sid_string(sid) && !updated.iter().any(|user| user == sid) {
        updated.push(sid.to_owned());
    }
    updated
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{decode_multi_sz, encode_multi_sz, is_sid_string, with_user, Layout};
    use std::path::Path;

    const SID: &str = "S-1-5-21-1004336348-1177238915-682003330-1001";

    #[test]
    fn files_live_under_program_data() {
        let layout = Layout::new(Path::new("PD"));
        let service = Path::new("PD").join("Zephyr").join("service");
        assert_eq!(layout.zephyr_dir(), Path::new("PD").join("Zephyr"));
        assert_eq!(layout.service_exe(), service.join("zephyr-service.exe"));
        assert_eq!(
            layout.service_log(),
            service.join("logs").join("service.log")
        );
        assert_eq!(
            layout.core_exe(SID),
            Some(service.join("core").join(SID).join("zephyr-mihomo.exe"))
        );
    }

    #[test]
    fn only_sids_become_path_components() {
        let layout = Layout::new(Path::new("PD"));
        for bad in [
            "..",
            r"S-1-5\..\..",
            "S-1-5-21-1/2",
            "S-1-",
            "S-1-5--1",
            "s-1-5-18",
            "",
        ] {
            assert!(!is_sid_string(bad), "{bad}");
            assert_eq!(layout.core_exe(bad), None);
        }
        assert!(is_sid_string("S-1-5-18"));
        assert!(is_sid_string(SID));
    }

    #[test]
    fn multi_sz_round_trips() {
        let users = vec![SID.to_owned(), "S-1-5-18".to_owned()];
        let wide = encode_multi_sz(&users);
        assert_eq!(wide.last(), Some(&0));
        assert_eq!(wide.get(wide.len() - 2), Some(&0));
        assert_eq!(decode_multi_sz(&wide), users);
        assert_eq!(decode_multi_sz(&[]), Vec::<String>::new());
        assert_eq!(encode_multi_sz(&[]), vec![0]);
        let unterminated: Vec<u16> = "S-1-5-18".encode_utf16().collect();
        assert_eq!(decode_multi_sz(&unterminated), vec!["S-1-5-18".to_owned()]);
    }

    #[test]
    fn adding_a_user_keeps_the_list_unique_and_clean() {
        let users = vec!["S-1-5-18".to_owned(), "junk".to_owned()];
        assert_eq!(
            with_user(&users, SID),
            vec!["S-1-5-18".to_owned(), SID.to_owned()]
        );
        assert_eq!(with_user(&users, "S-1-5-18"), vec!["S-1-5-18".to_owned()]);
        assert_eq!(with_user(&[], "nope"), Vec::<String>::new());
    }
}
