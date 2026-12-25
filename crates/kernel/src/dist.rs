//! Resolve official release metadata into an installable artifact, without I/O.
use crate::{
    manifest::{ManifestError, Sha256Hex},
    KernelKind, KernelVersion,
};
use serde::Deserialize;
use url::Url;

#[derive(Debug, Clone, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
    pub assets: Vec<GithubAsset>,
    pub body: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GithubAsset {
    pub name: String,
    pub digest: Option<String>,
    pub size: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub enum Channel<'a> {
    Pinned,
    Latest(&'a GithubRelease),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    Gz,
    Zip,
    TarGz,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPlan {
    pub kind: KernelKind,
    pub version: KernelVersion,
    pub url: Url,
    pub expected_sha256: Sha256Hex,
    pub size: u64,
    pub archive: ArchiveKind,
    pub member: Option<String>,
    pub extra: Vec<String>,
    /// Native libraries and other files required by this exact build.
    pub companions: Vec<String>,
    /// Pinned installed files for on-demand extensions, keyed by local basename.
    pub files: std::collections::BTreeMap<String, Sha256Hex>,
    pub install_name: &'static str,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DistError {
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error("missing or ambiguous kernel build for this platform")]
    MissingAsset,
    #[error("invalid kernel release metadata")]
    InvalidRelease,
    #[error("kernel asset is missing its SHA-256 or size")]
    MissingIntegrity,
}
