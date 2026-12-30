//! Read only as the unelevated caller. After inspection, stage the retained
//! bytes in a fresh private directory under the service's trusted root.
use super::{install, token};
use std::{
    fs::{self, File},
    io::{Read as _, Write as _},
    os::windows::{fs::OpenOptionsExt as _, io::OwnedHandle},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
use zephyr_kernel::{KernelKind, LaunchSpec};
use zephyr_service::{
    build::{VerifiedInputs, MAX_CONFIG_BYTES},
    protocol::{ErrorCode, StartCore, APP_IDENTIFIER},
};

mod primary;

fn read(path: &Path, limit: usize) -> Result<Vec<u8>, ErrorCode> {
    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_io| ErrorCode::CoreMissing)?;
    let meta = file.metadata().map_err(|_io| ErrorCode::CoreMissing)?;
    let size = usize::try_from(meta.len()).map_err(|_size| ErrorCode::InvalidRequest)?;
    if !meta.is_file() || install::is_link(&meta) || !(1..=limit).contains(&size) {
        return Err(ErrorCode::InvalidRequest);
    }
    let mut bytes = Vec::with_capacity(size);
    file.take(meta.len() + 1)
        .read_to_end(&mut bytes)
        .map_err(|_io| ErrorCode::CoreMissing)?;
    if bytes.len() != size {
        return Err(ErrorCode::CoreMissing);
    }
    Ok(bytes)
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), ErrorCode> {
    let mut output = File::create_new(path).map_err(|_io| ErrorCode::Internal)?;
    output
        .write_all(bytes)
        .and_then(|()| output.sync_all())
        .map_err(|_io| ErrorCode::Internal)
}

struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        if install::is_trusted_dir(&self.0) {
            let _cleanup = fs::remove_dir_all(&self.0);
        }
    }
}

impl Directory {
    fn new(sid: &str) -> Result<Self, ErrorCode> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let layout = super::layout().map_err(|_error| ErrorCode::Internal)?;
        if !install::is_trusted_dir(&layout.cores_dir()) {
            return Err(ErrorCode::Internal);
        }
        let account = layout.account_dir(sid).ok_or(ErrorCode::NotAuthorized)?;
        if let Err(err) = fs::create_dir(&account) {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(ErrorCode::Internal);
            }
        }
        if !install::is_trusted_dir(&account) {
            return Err(ErrorCode::Internal);
        }
        let path = account.join(format!(
            "run-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).map_err(|_io| ErrorCode::Internal)?;
        if !install::is_trusted_dir(&path) {
            return Err(ErrorCode::Internal);
        }
        Ok(Self(path))
    }
}

pub struct Snapshot {
    _directory: Directory,
    primary: Option<primary::Witness>,
    launch: LaunchSpec,
    kernel: KernelKind,
    delivered: Vec<u8>,
}

impl Snapshot {
    pub fn claim_primary(&self, caller: &OwnedHandle) -> Result<Option<OwnedHandle>, ErrorCode> {
        self.primary
            .as_ref()
            .map(|slot| {
                let _user = token::Impersonation::begin(caller)
                    .map_err(|_error| ErrorCode::NotAuthorized)?;
                slot.claim().map(OwnedHandle::from)
            })
            .transpose()
    }

    pub const fn launch(&self) -> &LaunchSpec {
        &self.launch
    }

    /// Called under the account admission lock immediately before process creation.
    pub fn validate_policy(&self) -> Result<(), ErrorCode> {
        self.kernel
            .permits_private_tun(&self.delivered)
            .then_some(())
            .ok_or(ErrorCode::PolicyDenied)
    }

    pub fn prepare(caller: &OwnedHandle, sid: &str, start: &StartCore) -> Result<Self, ErrorCode> {
        let (inputs, primary) = {
            let _user =
                token::Impersonation::begin(caller).map_err(|_error| ErrorCode::NotAuthorized)?;
            let roaming =
                token::roaming_app_data(caller).map_err(|_error| ErrorCode::NotAuthorized)?;
            let root = Path::new(&roaming).join(APP_IDENTIFIER);
            if !root.is_absolute() || roaming.starts_with(r"\\") {
                return Err(ErrorCode::InvalidRequest);
            }
            let kernels = root.join("kernels");
            let primary = (start.kernel == KernelKind::SingBox)
                .then(|| primary::Witness::prepare(&kernels))
                .transpose()?;
            let document = kernels
                .join(start.kernel.id())
                .join("host")
                .join(start.instance.to_string());
            let delivered = read(&document, MAX_CONFIG_BYTES)?;
            let inputs = VerifiedInputs::read(start, delivered, |plan, name, limit| {
                let source = match plan.kind {
                    KernelKind::Xray => return Err(ErrorCode::PolicyDenied),
                    KernelKind::Mihomo => root.join("core"),
                    KernelKind::SingBox => {
                        kernels.join(plan.kind.id()).join("versions").join(format!(
                            "v{}_{}",
                            plan.version.version,
                            plan.expected_sha256.as_str()
                        ))
                    }
                };
                read(&source.join(name), limit)
            })?;
            (inputs, primary)
        };
        let directory = Directory::new(sid)?;
        let bin = directory.0.join("bin");
        let home = directory.0.join("home");
        for folder in [&bin, &home] {
            fs::create_dir(folder).map_err(|_io| ErrorCode::Internal)?;
            if !install::is_trusted_dir(folder) {
                return Err(ErrorCode::Internal);
            }
        }
        for (name, contents) in inputs.members() {
            write(&bin.join(name), contents)?;
        }
        let command = inputs.command(&bin, &home)?;
        write(&command.config, inputs.delivered())?;
        Ok(Self {
            _directory: directory,
            primary,
            launch: command.launch,
            kernel: start.kernel,
            delivered: inputs.delivered().to_vec(),
        })
    }
}
