//! Host-owned build pins. Only the buffers that pass verification are exposed
//! for staging. Reopening a caller-writable path after verification is unsafe.
use crate::protocol::{ErrorCode, StartCore, Startup};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, num::NonZeroU64, path::Path};
use zephyr_kernel::{
    dist::{Channel, InstallPlan},
    extension,
    launch::PrivilegedCommand,
    BuildIdentity, KernelKind, Mihomo, Platform,
};

#[cfg(any(target_os = "macos", all(test, unix)))]
mod transfer;

pub const MAX_BUILD_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_CONFIG_BYTES: usize = 32 * 1024 * 1024;

impl StartCore {
    /// The build guard covers the whole archive, including companion libraries.
    pub fn managed(
        instance: NonZeroU64,
        build: &BuildIdentity,
        delivered: &[u8],
    ) -> Result<Self, ErrorCode> {
        if build.platform != Platform::current()
            || !(1..=MAX_CONFIG_BYTES).contains(&delivered.len())
        {
            return Err(ErrorCode::InvalidRequest);
        }
        let mut digest = [0; 32];
        hex::decode_to_slice(&build.archive_sha256, &mut digest)
            .map_err(|_invalid| ErrorCode::InvalidRequest)?;
        Ok(Self {
            kernel: build.kind,
            instance,
            build: digest,
            delivery: Sha256::digest(delivered).into(),
            startup: Startup::Delivered,
        })
    }

    /// Bind the desktop's independently self-checked controller-only input.
    /// Only the original document is ever sent for staging.
    pub fn bundled_rollback(
        instance: NonZeroU64,
        build: &BuildIdentity,
        delivered: &[u8],
        closed: &[u8],
    ) -> Result<Self, ErrorCode> {
        if build.kind != KernelKind::Mihomo || !(1..=MAX_CONFIG_BYTES).contains(&closed.len()) {
            return Err(ErrorCode::InvalidRequest);
        }
        let mut request = Self::managed(instance, build, delivered)?;
        request.startup = Startup::ControllerOnly(Sha256::digest(closed).into());
        Ok(request)
    }

    fn verify_startup(&self, delivered: &[u8]) -> Result<Option<Vec<u8>>, ErrorCode> {
        match self.startup {
            Startup::Delivered => Ok(None),
            Startup::ControllerOnly(expected) => {
                if self.kernel != KernelKind::Mihomo {
                    return Err(ErrorCode::PolicyDenied);
                }
                let closed = zephyr_kernel::mihomo::RollbackPorts::private_startup(delivered)
                    .ok_or(ErrorCode::PolicyDenied)?;
                if !(1..=MAX_CONFIG_BYTES).contains(&closed.len())
                    || <[u8; 32]>::from(Sha256::digest(&closed)) != expected
                {
                    return Err(ErrorCode::InvalidRequest);
                }
                Ok(Some(closed))
            }
        }
    }
}

/// Holds bytes only. Account authentication, policy verification, protected
/// directories and the final platform token are independent launch conditions.
pub struct VerifiedInputs {
    plan: InstallPlan,
    members: BTreeMap<String, Vec<u8>>,
    delivered: Vec<u8>,
    closed: Option<Vec<u8>>,
}

impl VerifiedInputs {
    /// The host opens each file *as the caller*. Never trust a pin supplied
    /// by the desktop. A different installed version needs new host pins.
    pub fn read(
        request: &StartCore,
        delivered: Vec<u8>,
        mut read_member: impl FnMut(&InstallPlan, &str, usize) -> Result<Vec<u8>, ErrorCode>,
    ) -> Result<Self, ErrorCode> {
        if !(1..=MAX_CONFIG_BYTES).contains(&delivered.len())
            || <[u8; 32]>::from(Sha256::digest(&delivered)) != request.delivery
        {
            return Err(ErrorCode::InvalidRequest);
        }
        if !request.kernel.permits_private_tun(&delivered) {
            return Err(ErrorCode::PolicyDenied);
        }
        let closed = request.verify_startup(&delivered)?;
        let preliminary = match request.kernel {
            KernelKind::Xray => return Err(ErrorCode::PolicyDenied),
            KernelKind::Mihomo => Mihomo::plan_install(Channel::Pinned),
            KernelKind::SingBox => extension::pinned_plan(request.kernel),
        }
        .map_err(|_platform| ErrorCode::CoreMissing)?;
        let executable = read_member(&preliminary, preliminary.install_name, MAX_BUILD_BYTES)?;
        if !(1..=MAX_BUILD_BYTES).contains(&executable.len()) {
            return Err(ErrorCode::CoreMissing);
        }
        let digest = hex::encode(Sha256::digest(&executable));
        let plan = match request.kernel {
            // A baseline bundle remains valid on a v3-capable CPU.
            KernelKind::Mihomo => {
                Mihomo::installed_plan(&digest).map_err(|_pin| ErrorCode::CoreMissing)?
            }
            KernelKind::SingBox => preliminary,
            KernelKind::Xray => return Err(ErrorCode::PolicyDenied),
        };
        if plan.expected_sha256.as_str() != hex::encode(request.build)
            || plan
                .files
                .get(plan.install_name)
                .is_none_or(|pin| pin.as_str() != digest)
        {
            return Err(ErrorCode::CoreMissing);
        }
        let mut remaining = MAX_BUILD_BYTES - executable.len();
        let mut members = BTreeMap::from([(plan.install_name.to_owned(), executable)]);
        for (name, pin) in &plan.files {
            if name == plan.install_name {
                continue;
            }
            let bytes = read_member(&plan, name, remaining)?;
            if !(1..=remaining).contains(&bytes.len())
                || pin.as_str() != hex::encode(Sha256::digest(&bytes))
            {
                return Err(ErrorCode::CoreMissing);
            }
            remaining -= bytes.len();
            members.insert(name.clone(), bytes);
        }
        Ok(Self {
            plan,
            members,
            delivered,
            closed,
        })
    }

    /// Materialize only these members in a fresh administrator-owned directory.
    pub fn members(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.members
            .iter()
            .map(|(name, data)| (name.as_str(), data.as_slice()))
    }

    #[must_use]
    pub fn delivered(&self) -> &[u8] {
        &self.delivered
    }

    #[must_use]
    pub fn startup(&self) -> &[u8] {
        self.closed.as_deref().unwrap_or(&self.delivered)
    }

    pub fn command(&self, bin: &Path, home: &Path) -> Result<PrivilegedCommand, ErrorCode> {
        self.plan
            .kind
            .privileged_command(&bin.join(self.plan.install_name), home)
            .map_err(|_path| ErrorCode::InvalidRequest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delivery(kernel: KernelKind) -> &'static [u8] {
        match kernel {
            KernelKind::Xray => b"{}",
            KernelKind::Mihomo => {
                b"external-controller: 127.0.0.1:9090\nsecret: abcdefghijklmnopqrstuvwxyz012345\ntun: {enable: true}\n"
            }
            KernelKind::SingBox => br#"{"experimental":{"clash_api":{"external_controller":"127.0.0.1:9090","secret":"abcdefghijklmnopqrstuvwxyz012345"}},"inbounds":[{"type":"tun","auto_route":true}]}"#,
        }
    }

    #[test]
    fn changed_delivery_aborts_before_open_and_forged_pin_cannot_authorize_a_binary() {
        for kernel in KernelKind::ALL {
            let bytes = b"untrusted";
            let config = delivery(kernel);
            let request = StartCore {
                kernel,
                instance: NonZeroU64::MIN,
                build: Sha256::digest(bytes).into(),
                delivery: Sha256::digest(config).into(),
                startup: Startup::Delivered,
            };
            let mut opened = 0;
            let mut read = |_: &InstallPlan, _: &str, _: usize| {
                opened += 1;
                Ok(bytes.to_vec())
            };
            let mut changed_config = config.to_vec();
            changed_config.push(b' ');
            let changed = VerifiedInputs::read(&request, changed_config, &mut read);
            assert!(matches!(changed, Err(ErrorCode::InvalidRequest)));
            let forged = VerifiedInputs::read(&request, config.to_vec(), read);
            if kernel == KernelKind::Xray {
                assert!(matches!(forged, Err(ErrorCode::PolicyDenied)));
                assert_eq!(opened, 0);
                continue;
            }
            assert!(matches!(forged, Err(ErrorCode::CoreMissing)));
            assert_eq!(opened, 1);
        }
    }

    #[test]
    fn privileged_policy_rejects_malicious_delivery_before_opening_kernel_assets() {
        let cases = [
            (
                KernelKind::Mihomo,
                b"external-controller: 0.0.0.0:9090\nsecret: abcdefghijklmnopqrstuvwxyz012345\ntun: {enable: true}\n".as_slice(),
            ),
            (
                KernelKind::SingBox,
                br#"{"experimental":{"clash_api":{"external_controller":"0.0.0.0:9090","secret":"abcdefghijklmnopqrstuvwxyz012345"}},"inbounds":[{"type":"tun","auto_route":true}]}"#.as_slice(),
            ),
        ];

        for (kernel, delivered) in cases {
            let request = StartCore {
                kernel,
                instance: NonZeroU64::MIN,
                build: [0; 32],
                delivery: Sha256::digest(delivered).into(),
                startup: Startup::Delivered,
            };
            let mut opened = false;
            let result = VerifiedInputs::read(&request, delivered.to_vec(), |_, _, _| {
                opened = true;
                Err(ErrorCode::CoreMissing)
            });
            assert!(matches!(result, Err(ErrorCode::PolicyDenied)));
            assert!(!opened);
        }
    }

    #[test]
    fn controller_only_requires_the_exact_host_derivation_before_build_io() -> Result<(), ErrorCode>
    {
        let config = delivery(KernelKind::Mihomo);
        let plan = zephyr_kernel::mihomo::RollbackPorts::for_private_tun(config, None)
            .ok_or(ErrorCode::PolicyDenied)?;
        let mut request = StartCore {
            kernel: KernelKind::Mihomo,
            instance: NonZeroU64::MIN,
            build: [1; 32],
            delivery: Sha256::digest(config).into(),
            startup: Startup::ControllerOnly(Sha256::digest(plan.closed()).into()),
        };
        assert_eq!(
            request.verify_startup(config)?.as_deref(),
            Some(plan.closed())
        );
        for (kernel, bytes, expected) in [
            (KernelKind::Mihomo, config, ErrorCode::InvalidRequest),
            (KernelKind::Mihomo, plan.closed(), ErrorCode::PolicyDenied),
            (
                KernelKind::SingBox,
                delivery(KernelKind::SingBox),
                ErrorCode::PolicyDenied,
            ),
        ] {
            request.kernel = kernel;
            request.delivery = Sha256::digest(bytes).into();
            request.startup = Startup::ControllerOnly(request.delivery);
            let result = VerifiedInputs::read(&request, bytes.to_vec(), |_, _, _| {
                Err(ErrorCode::CoreMissing)
            });
            assert_eq!(result.err(), Some(expected));
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires both unpacked pinned builds on the host target"]
    fn host_verifies_the_complete_official_build_and_rejects_a_changed_companion(
    ) -> Result<(), ErrorCode> {
        for (kernel, variable) in [
            (KernelKind::Mihomo, "ZEPHYR_BUNDLED_EXE"),
            (KernelKind::SingBox, "ZEPHYR_EXTENSION_EXE"),
        ] {
            let path = std::env::var_os(variable)
                .map(std::path::PathBuf::from)
                .ok_or(ErrorCode::CoreMissing)?;
            let parent = path.parent().ok_or(ErrorCode::CoreMissing)?;
            let exe = std::fs::read(&path).map_err(|_io| ErrorCode::CoreMissing)?;
            let digest = hex::encode(Sha256::digest(&exe));
            let plan = match kernel {
                KernelKind::Mihomo => Mihomo::installed_plan(&digest),
                KernelKind::SingBox => extension::pinned_plan(kernel),
                KernelKind::Xray => return Err(ErrorCode::PolicyDenied),
            }
            .map_err(|_pin| ErrorCode::CoreMissing)?;
            let identity = BuildIdentity::new(
                kernel,
                plan.version.clone(),
                Platform::current(),
                digest,
                plan.expected_sha256.as_str(),
            )
            .ok_or(ErrorCode::CoreMissing)?;
            let config = delivery(kernel);
            let request = StartCore::managed(NonZeroU64::MIN, &identity, config)?;
            let read = |_: &InstallPlan, name: &str, _: usize| {
                if name == plan.install_name {
                    return Ok(exe.clone());
                }
                std::fs::read(parent.join(name)).map_err(|_error| ErrorCode::CoreMissing)
            };
            #[cfg(unix)]
            let inputs = VerifiedInputs::installed(&request, config, &path)?;
            #[cfg(not(unix))]
            let inputs = VerifiedInputs::read(&request, config.to_vec(), read)?;
            #[cfg(unix)]
            crate::darwin::tests::round_trip(&request, &inputs)?;
            assert_eq!(inputs.members().count(), plan.files.len());
            assert_eq!(inputs.delivered(), config);
            assert_eq!(inputs.startup(), config);
            let command = inputs.command(parent, &parent.join("private"))?;
            assert_eq!(command.launch.program, parent.join(plan.install_name));
            assert_eq!(command.launch.cwd, Some(parent.join("private")));
            if kernel == KernelKind::Mihomo {
                let ports = zephyr_kernel::mihomo::RollbackPorts::for_private_tun(config, None)
                    .ok_or(ErrorCode::PolicyDenied)?;
                let restore = StartCore::bundled_rollback(
                    NonZeroU64::MIN,
                    &identity,
                    config,
                    ports.closed(),
                )?;
                assert_ne!(request, restore);
                let rollback = VerifiedInputs::read(&restore, config.to_vec(), read)?;
                #[cfg(unix)]
                crate::darwin::tests::round_trip(&restore, &rollback)?;
                assert_eq!(rollback.delivered(), config);
                assert_eq!(rollback.startup(), ports.closed());
                assert_ne!(rollback.startup(), config);
            } else {
                assert!(
                    StartCore::bundled_rollback(NonZeroU64::MIN, &identity, config, config)
                        .is_err()
                );
            }
            if !plan.companions.is_empty() {
                let wrong = VerifiedInputs::read(&request, config.to_vec(), |p, name, limit| {
                    if name == p.install_name {
                        read(p, name, limit)
                    } else {
                        Ok(vec![1])
                    }
                });
                assert!(matches!(wrong, Err(ErrorCode::CoreMissing)));
            }
        }
        Ok(())
    }
}
