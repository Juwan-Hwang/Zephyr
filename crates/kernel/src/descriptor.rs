//! Static facts about a kernel.

use serde::Serialize;

use crate::error::LaunchError;
use crate::kind::KernelKind;
use crate::platform::Platform;

/// Facts about a kernel that never change at run time.
#[derive(Debug)]
pub struct KernelDescriptor {
    pub kind: KernelKind,
    /// For UI copy only (interpolated into translations), never a product name.
    pub display_name: &'static str,
    /// Executable file names without extension: the current name first, then
    /// legacy names still found on disk or running.
    pub binary_names: &'static [&'static str],
    /// The same names with the Windows `.exe` extension, in the same order.
    pub windows_binary_names: &'static [&'static str],
    /// File name prefix of the per-run log files.
    pub log_prefix: &'static str,
    /// Flags user-supplied arguments may not contain (exactly, or as
    /// `flag=value`), compared case-insensitively.
    pub blocked_args: &'static [&'static str],
    /// Arguments that make the kernel print its version.
    pub version_args: &'static [&'static str],
    /// Files in the kernel's home directory that the kernel itself maintains
    /// as a cache and that may be deleted to recover from a lock.
    pub cache_files: &'static [&'static str],
    pub license: License,
    /// The GitHub `owner/repo` the kernel is released from.
    pub source_repo: &'static str,
}

/// A kernel's license, shown next to it in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum License {
    Gpl3,
    Gpl3OrLaterWithNameClause,
    Mpl2,
}

impl KernelKind {
    /// Distribution terms are available even when the renderer is not built.
    #[must_use]
    pub const fn license(self) -> License {
        match self {
            Self::Mihomo => crate::mihomo::DESCRIPTOR.license,
            Self::SingBox => License::Gpl3OrLaterWithNameClause,
            Self::Xray => License::Mpl2,
        }
    }
}

impl KernelDescriptor {
    /// Executable names on `platform`, current name first.
    #[must_use]
    pub const fn binary_names_for(&self, platform: Platform) -> &'static [&'static str] {
        if platform.uses_exe_suffix() {
            self.windows_binary_names
        } else {
            self.binary_names
        }
    }

    /// The executable name Zephyr installs and runs on `platform`.
    #[must_use]
    pub const fn primary_binary_name(&self, platform: Platform) -> &'static str {
        match self.binary_names_for(platform).first() {
            Some(name) => name,
            None => "",
        }
    }

    /// Whether `file` (an executable's file name) is one of this kernel's
    /// current or legacy names on `platform`. Windows compares
    /// case-insensitively, like its file system.
    #[must_use]
    pub fn is_binary_file(&self, file: &str, platform: Platform) -> bool {
        let names = self.binary_names_for(platform);
        if platform.uses_exe_suffix() {
            names.iter().any(|name| file.eq_ignore_ascii_case(name))
        } else {
            names.contains(&file)
        }
    }

    fn blocked_flag<'a>(&self, arg: &'a str) -> Option<&'a str> {
        let flag = arg.split_once('=').map_or(arg, |(key, _)| key);
        self.blocked_args
            .iter()
            .any(|blocked| flag.eq_ignore_ascii_case(blocked))
            .then_some(flag)
    }

    /// For legacy settings only. Go flags consume the next nonblank argument
    /// even when it starts with a dash. New settings must reject these flags.
    pub fn remove_legacy_blocked_args(&self, args: &mut Vec<String>) {
        let mut skip_value = false;
        args.retain(|arg| {
            let trimmed = arg.trim();
            if skip_value {
                skip_value = trimmed.is_empty();
                return false;
            }
            if self.blocked_flag(trimmed).is_some() {
                skip_value = !trimmed.contains('=');
                return false;
            }
            true
        });
    }

    /// Trim user-supplied arguments, drop empty ones and refuse any that
    /// would override a setting Zephyr controls.
    pub fn filter_custom_args(&self, custom_args: &[String]) -> Result<Vec<String>, LaunchError> {
        let mut safe_args = Vec::with_capacity(custom_args.len());
        for arg in custom_args {
            let trimmed = arg.trim();
            if trimmed.is_empty() {
                continue;
            }
            // Never include the value of an inline secret in an error.
            if let Some(flag) = self.blocked_flag(trimmed) {
                return Err(LaunchError::BlockedArgument(flag.to_owned()));
            }
            safe_args.push(trimmed.to_owned());
        }
        Ok(safe_args)
    }
}
