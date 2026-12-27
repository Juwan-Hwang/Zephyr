//! The adapter trait every kernel implements, and run-time dispatch.

use crate::caps::{ControlDialect, KernelCaps};
use crate::descriptor::KernelDescriptor;
use crate::error::{KernelError, VersionError};
use crate::exit::ExitClass;
use crate::kind::{KernelKind, KernelSelection};
use crate::mihomo::Mihomo;
use crate::platform::Platform;
use crate::reload::ReloadPlan;
use crate::render::{RenderInput, Rendered};
use crate::version::KernelVersion;
use crate::{KernelPaths, LaunchError, LaunchMode, LaunchSpec};
use std::path::Path;

/// The methods each kernel adapter provides. All of them are synchronous and
/// pure; the desktop crate performs the I/O they describe.
///
/// The trait makes every adapter implement the same surface (and lets tests
/// run one contract over each); [`Kernel`] does the run-time dispatch, so no
/// trait objects are involved.
pub trait KernelAdapter: Sized + 'static {
    const KIND: KernelKind;
    const DESCRIPTOR: &'static KernelDescriptor;

    /// What this kernel build supports on `platform`.
    fn caps(&self, version: &KernelVersion, platform: Platform) -> KernelCaps;
    /// Read the output of the kernel's version command.
    fn parse_version(&self, stdout: &str) -> Result<KernelVersion, VersionError>;
    /// Classify an exit from the tail of the kernel's log.
    fn classify_exit(&self, log_tail: &str) -> ExitClass;
    /// The control API the kernel speaks.
    fn dialect(&self) -> ControlDialect;
    /// Turn the canonical config into what the kernel reads.
    fn render(&self, input: &RenderInput<'_>) -> Rendered;
    fn paths(&self, exe: &Path, home: &Path) -> KernelPaths;
    fn launch(
        &self,
        paths: &KernelPaths,
        mode: LaunchMode<'_>,
        custom: &[String],
    ) -> Result<LaunchSpec, LaunchError>;
    /// How to make the running kernel load a new config on `platform`.
    fn reload_plan(&self, platform: Platform) -> ReloadPlan;
}

/// A kernel Zephyr can run, dispatched at run time.
///
/// Adding a variant makes the `dispatch!` match below, and every other match
/// on it, fail to compile until the new kernel is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kernel {
    Mihomo(Mihomo),
}

macro_rules! dispatch {
    ($self:expr, $k:ident => $body:expr) => {
        match $self {
            Kernel::Mihomo($k) => $body,
        }
    };
}

macro_rules! dispatch_type {
    ($self:expr, $t:ident => $body:expr) => {
        match $self {
            Kernel::Mihomo(_) => {
                type $t = Mihomo;
                $body
            }
        }
    };
}

impl Kernel {
    /// The adapter for a selection, or [`KernelError::Unsupported`] for a
    /// kernel this build cannot run yet.
    pub const fn from_selection(selection: KernelSelection) -> Result<Self, KernelError> {
        match selection.kind {
            KernelKind::Mihomo => Ok(Self::Mihomo(Mihomo {
                flavor: selection.flavor,
            })),
            KernelKind::SingBox | KernelKind::Xray => Err(KernelError::Unsupported {
                kind: selection.kind,
                capability: "run",
            }),
        }
    }

    #[must_use]
    pub const fn kind(&self) -> KernelKind {
        dispatch_type!(self, K => K::KIND)
    }

    #[must_use]
    pub const fn descriptor(&self) -> &'static KernelDescriptor {
        dispatch_type!(self, K => K::DESCRIPTOR)
    }

    #[must_use]
    pub fn caps(&self, version: &KernelVersion, platform: Platform) -> KernelCaps {
        dispatch!(self, k => k.caps(version, platform))
    }

    pub fn parse_version(&self, stdout: &str) -> Result<KernelVersion, VersionError> {
        dispatch!(self, k => k.parse_version(stdout))
    }

    #[must_use]
    pub fn classify_exit(&self, log_tail: &str) -> ExitClass {
        dispatch!(self, k => k.classify_exit(log_tail))
    }

    #[must_use]
    pub fn dialect(&self) -> ControlDialect {
        dispatch!(self, k => k.dialect())
    }

    #[must_use]
    pub fn render(&self, input: &RenderInput<'_>) -> Rendered {
        dispatch!(self, k => k.render(input))
    }

    #[must_use]
    pub fn paths(&self, exe: &Path, home: &Path) -> KernelPaths {
        dispatch!(self, k => k.paths(exe, home))
    }

    pub fn launch(
        &self,
        paths: &KernelPaths,
        mode: LaunchMode<'_>,
        custom: &[String],
    ) -> Result<LaunchSpec, LaunchError> {
        dispatch!(self, k => k.launch(paths, mode, custom))
    }

    #[must_use]
    pub fn reload_plan(&self, platform: Platform) -> ReloadPlan {
        dispatch!(self, k => k.reload_plan(platform))
    }

    /// The Clash dialect to build control requests in, for kernels that
    /// speak one.
    #[must_use]
    pub const fn clash_dialect(&self) -> Option<crate::control::ClashDialect> {
        match self {
            Self::Mihomo(_) => Some(crate::control::ClashDialect::Mihomo),
        }
    }
}

impl Default for Kernel {
    fn default() -> Self {
        Self::Mihomo(Mihomo::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kind::Flavor;

    #[test]
    fn selection_maps_to_adapter() {
        let alpha = KernelSelection {
            kind: KernelKind::Mihomo,
            flavor: Flavor::Alpha,
        };
        assert_eq!(
            Kernel::from_selection(alpha).ok(),
            Some(Kernel::Mihomo(Mihomo {
                flavor: Flavor::Alpha
            }))
        );
        let sing_box = KernelSelection {
            kind: KernelKind::SingBox,
            flavor: Flavor::Release,
        };
        assert!(matches!(
            Kernel::from_selection(sing_box),
            Err(KernelError::Unsupported {
                kind: KernelKind::SingBox,
                ..
            })
        ));
    }

    #[test]
    fn default_kernel_is_mihomo() {
        let kernel = Kernel::default();
        assert_eq!(kernel.kind(), KernelKind::Mihomo);
        assert_eq!(kernel.descriptor().source_repo, "MetaCubeX/mihomo");
        assert_eq!(kernel.dialect(), ControlDialect::ClashMihomo);
    }
}
