//! A command is data. Only the host opens files, installs platform process
//! attributes and starts the program. A privileged host builds its own spec.
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelPaths {
    pub exe: PathBuf,
    pub home: PathBuf,
    pub canonical: PathBuf,
    pub rendered: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchMode<'a> {
    Run,
    Check,
    /// Check a staged file in the original home with the actual launch flags.
    CheckCandidate(&'a Path),
    /// Check a temporary config with the caller's working directory.
    ValidateFile(&'a Path),
    /// Fixed host-owned arguments only. No user flags cross this boundary.
    Privileged,
}

#[derive(Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(OsString, OsString)>,
}
