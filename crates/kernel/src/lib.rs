//! Kernel adapters for Zephyr.
//!
//! Zephyr runs its proxy kernel as a child process. Everything that differs
//! between kernels and can be expressed without I/O lives here: who a kernel
//! is ([`KernelDescriptor`]), what it can do ([`KernelCaps`]), how to read its
//! version ([`KernelVersion`]) and how to classify why it exited
//! ([`ExitClass`]). Each kernel implements [`KernelAdapter`]; [`Kernel`]
//! dispatches between them at run time.
//!
//! The crate is synchronous and free of Tauri, reqwest and tokio, so its tests
//! run in seconds and the desktop crate stays the only place that does I/O.
#![forbid(unsafe_code)]

pub mod adapter;
pub mod bridge;
pub mod canonical;
pub mod caps;
pub mod comparison;
pub mod compat;
pub mod control;
pub mod descriptor;
pub mod dist;
pub mod error;
pub mod evidence;
pub mod exit;
pub mod extension;
pub mod kind;
pub mod launch;
mod launch_policy;
#[cfg(feature = "singbox")]
pub mod managed;
pub mod manifest;
pub mod mihomo;
pub mod platform;
mod probe;
pub mod recovery;
pub mod reload;
pub mod render;
pub mod selection;
pub mod singbox;
#[cfg(feature = "singbox")]
pub mod subscription;
#[cfg(test)]
mod test_fixtures;
pub mod version;
pub mod xray;

pub use adapter::{Kernel, KernelAdapter};
pub use caps::{
    ConfigFormat, ControlDialect, GeoData, GroupKind, KernelCaps, LogFormat, ReloadKind, RulesView,
};
pub use control::{ClashDialect, ClashRequest, HttpMethod};
pub use descriptor::{KernelDescriptor, License};
pub use error::{KernelError, LaunchError, VersionError};
pub use evidence::{
    AuthorizationEvidence, BuildIdentity, CompanionFile, InstalledBuild, ProfileValidation,
};
pub use exit::ExitClass;
pub use kind::{Flavor, KernelKind, KernelSelection};
pub use launch::{KernelPaths, LaunchMode, LaunchSpec};
pub use mihomo::Mihomo;
pub use platform::Platform;
pub use probe::{BuildFeatures, Feature, ProbeSpec};
pub use reload::{ReloadCause, ReloadOutcome, ReloadPlan, ReloadSource, ReloadUrgency};
pub use render::{Canonical, Impact, ImpactCode, RenderInput, RenderReport, Rendered, SourceRef};
pub use singbox::{NativeConfig, NativeEffects, NativeIssue, NativeTransport};
pub use version::KernelVersion;
