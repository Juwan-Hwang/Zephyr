//! Offline verification and same-volume staging for desktop kernel extensions.
#![cfg_attr(not(windows), forbid(unsafe_code))]
#![cfg_attr(windows, deny(unsafe_code))]

mod admission;
pub use admission::AdmissionFiles;
mod attachment;
pub use attachment::{AttachmentError, NativeAttachment, NativeImage, NativeSource};
mod lease;
pub use lease::{recover_updates, uninstall, RetiredBuild, UpdateSlot};
#[cfg(target_os = "linux")]
mod linux;
pub mod plans;
mod private;
mod provider_file;
pub mod recovery;
pub use private::{write_new_private_file, PrivateCandidate};
pub use provider_file::{read_provider_file, ProfileRevision, ProviderFile, SourceFile};
mod probe;
pub mod transfer;
#[cfg(windows)]
mod windows;
pub use probe::{
    check_native_privileges, version_output, CheckedConfig, LaunchCheck, ProbeEvidence,
    ProbedBuild, RuntimeLease,
};
#[cfg(feature = "singbox")]
pub use probe::{BundledPool, BundledWriter};
#[cfg(all(target_os = "linux", feature = "singbox"))]
pub use probe::{SignalWrite, StagedSignal};

use flate2::read::GzDecoder;
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Cursor, Read, Write as _},
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use zephyr_kernel::{
    dist::{ArchiveKind, InstallPlan},
    extension::{pinned_plan, LatestPlan},
    manifest::Sha256Hex,
    BuildIdentity, KernelKind, Platform,
};

const MAX_UNPACKED: u64 = 256 * 1024 * 1024;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "kernel build integrity check failed",
    )
}

/// Private download space on the destination volume. No archive path or URL is
/// accepted from IPC. Dropping the guard also cleans up a cancelled transfer.
pub fn download_workspace(root: &Path, kind: KernelKind) -> io::Result<TempDir> {
    pinned_plan(kind).map_err(io::Error::other)?;
    fs::create_dir_all(root)?;
    let home = child_dir(root, kind.id())?;
    private_workspace(&child_dir(&home, ".staging")?, "download-")
}

/// Private candidate. Dropping it discards every file as a unit.
pub struct StagedBuild {
    root: PathBuf,
    dir: TempDir,
    home: PathBuf,
    plan: InstallPlan,
    identity: BuildIdentity,
}

impl StagedBuild {
    /// Only embedded pins for the running target are accepted. A mirror cannot
    /// provide paths, hashes or the name of the program to execute.
    pub fn pinned(root: &Path, kind: KernelKind, bytes: &[u8]) -> io::Result<Self> {
        let plan = pinned_plan(kind).map_err(io::Error::other)?;
        Self::extract(root, plan, bytes)
    }

    /// Only integrity errors from the archive reader and file verification
    /// implicate the downloaded build. Preserve local filesystem failures.
    pub fn stage(root: &Path, kind: KernelKind, bytes: &[u8]) -> Result<Self, transfer::Failure> {
        Self::pinned(root, kind, bytes).map_err(stage_failure)
    }

    /// Latest carries only an upstream archive digest. Derive the member pins
    /// directly from its authenticated bytes before the first disk verification.
    pub fn latest(root: &Path, plan: &LatestPlan, bytes: &[u8]) -> Result<Self, transfer::Failure> {
        Self::extract_archive(root, plan.artifact().clone(), bytes, true).map_err(stage_failure)
    }

    fn extract(root: &Path, plan: InstallPlan, bytes: &[u8]) -> io::Result<Self> {
        Self::extract_archive(root, plan, bytes, false)
    }

    fn extract_archive(
        root: &Path,
        mut plan: InstallPlan,
        bytes: &[u8],
        derive_hashes: bool,
    ) -> io::Result<Self> {
        if bytes.len() as u64 != plan.size
            || hex::encode(Sha256::digest(bytes)) != plan.expected_sha256.as_str()
        {
            return Err(invalid());
        }
        fs::create_dir_all(root)?;
        let home = child_dir(root, plan.kind.id())?;
        let staging = child_dir(&home, ".staging")?;
        let dir = private_workspace(&staging, "build-")?;
        let mut files = Extraction {
            dir: dir.path(),
            members: BTreeMap::from([(
                plan.member.as_deref().ok_or_else(invalid)?,
                plan.install_name,
            )]),
            remaining: MAX_UNPACKED,
            written: 0,
            hashes: derive_hashes.then(BTreeMap::new),
        };
        for path in &plan.companions {
            // The manifest validates every component. Libraries must be adjacent
            // to the executable; never join an archive-supplied path to the root.
            let name = path.rsplit('/').next().ok_or_else(invalid)?;
            if files.members.insert(path, name).is_some() {
                return Err(invalid());
            }
        }
        match plan.archive {
            ArchiveKind::TarGz => files.tar(bytes)?,
            ArchiveKind::Zip => files.zip(bytes)?,
            ArchiveKind::Gz => return Err(invalid()),
        }
        if files.written != files.members.len() {
            return Err(invalid());
        }
        if let Some(hashes) = files.hashes {
            if hashes.len() != files.written {
                return Err(invalid());
            }
            plan.files = hashes;
        }
        let identity = pinned_identity(&plan)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(
                dir.path().join(plan.install_name),
                fs::Permissions::from_mode(0o700),
            )?;
        }
        let candidate = Self {
            root: root.to_owned(),
            dir,
            home,
            plan,
            identity,
        };
        candidate.verify()?;
        Ok(candidate)
    }

    #[must_use]
    pub const fn identity(&self) -> &BuildIdentity {
        &self.identity
    }

    #[must_use]
    pub fn executable(&self) -> PathBuf {
        self.dir.path().join(self.plan.install_name)
    }

    /// Recheck disk contents immediately before consuming the candidate.
    pub fn verify(&self) -> io::Result<()> {
        verify_files(self.dir.path(), &self.plan).map(drop)
    }

    /// Publish the complete build in an immutable, same-volume directory.
    fn publish(self) -> io::Result<PathBuf> {
        self.publish_with(lease::sync_dir)
    }

    fn publish_with(self, sync: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
        self.verify()?;
        let versions = child_dir(&self.home, "versions")?;
        // A library-only replacement must not alias an earlier build.
        let destination = versions.join(lease::slot(&self.plan));
        #[cfg(unix)]
        File::open(self.dir.path())?.sync_all()?;
        if !destination.try_exists()? {
            // Leave the guard armed until rename succeeds. A concurrent publisher
            // can win the race, in which case verify its entire build below.
            match fs::rename(self.dir.path(), &destination) {
                Ok(()) => {
                    let _published = self.dir.keep();
                    sync(&versions)?;
                    return Ok(destination);
                }
                Err(error) if !destination.try_exists()? => return Err(error),
                Err(_) => {}
            }
        }
        verify_files(&destination, &self.plan)?;
        Ok(destination)
    }
}

fn stage_failure(error: io::Error) -> transfer::Failure {
    if matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    ) {
        transfer::Failure::Integrity
    } else {
        transfer::Failure::Store
    }
}

fn private_workspace(parent: &Path, prefix: &str) -> io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.prefix(prefix).tempdir_in(parent)
}

fn child_dir(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let path = parent.join(name);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    Ok(path)
}

fn pinned_identity(plan: &InstallPlan) -> io::Result<BuildIdentity> {
    let hash = plan.files.get(plan.install_name).ok_or_else(invalid)?;
    BuildIdentity::new(
        plan.kind,
        plan.version.clone(),
        Platform::current(),
        hash.as_str(),
        plan.expected_sha256.as_str(),
    )
    .ok_or_else(invalid)
}

/// Pinned or upstream-derived file pins. Only a verified build can issue a
/// receipt. It has no public constructor or deserializer and holds no lease.
#[derive(Clone, Debug, Eq)]
pub struct BuildReceipt(InstallPlan);

impl PartialEq for BuildReceipt {
    fn eq(&self, other: &Self) -> bool {
        // Both plans are host-local. Restoration reconstructs the local pins,
        // not the upstream URL or the versioned paths inside the archive.
        let (a, b) = (&self.0, &other.0);
        a.kind == b.kind
            && a.version == b.version
            && a.expected_sha256 == b.expected_sha256
            && a.size == b.size
            && a.install_name == b.install_name
            && a.files == b.files
    }
}

impl BuildReceipt {
    /// Reacquire a lease and recheck every installed file before use.
    pub fn lookup(&self, root: &Path) -> Result<Option<VerifiedBuild>, transfer::Failure> {
        VerifiedBuild::lookup_plan(root, self.0.clone())
    }

    pub fn uninstall(&self, root: &Path) -> io::Result<RetiredBuild> {
        lease::remove(root, &self.0)
    }

    #[must_use]
    pub fn archive_sha256(&self) -> &str {
        self.0.expected_sha256.as_str()
    }
}

/// A published extension matched against trusted file pins.
/// No persisted local record or mtime can establish executable integrity.
pub struct VerifiedBuild {
    // Shared by every kernel. Never infer the installation root from the
    // depth of a version slot or a disposable candidate directory.
    root: PathBuf,
    _lease: lease::Lease,
    dir: PathBuf,
    plan: InstallPlan,
    identity: BuildIdentity,
}

// Only for immediate inspection inside the installer. A VerifiedBuild handed
// to a caller must be checked afresh when it comes back for probing.
struct OpenedBuild {
    build: VerifiedBuild,
    executable: File,
}

impl VerifiedBuild {
    #[must_use]
    pub fn receipt(&self) -> BuildReceipt {
        BuildReceipt(self.plan.clone())
    }

    /// Recovery may use an independently issued update receipt or the exact
    /// embedded pin. An image identity is comparison data only. Never try
    /// another channel if the chosen receipt is stale or its files are gone.
    pub fn reopen(
        root: &Path,
        expected: &BuildIdentity,
        receipt: Option<&BuildReceipt>,
    ) -> io::Result<Self> {
        Self::reopen_files(root, expected, receipt).map(|opened| opened.build)
    }

    fn reopen_files(
        root: &Path,
        expected: &BuildIdentity,
        receipt: Option<&BuildReceipt>,
    ) -> io::Result<OpenedBuild> {
        let plan = match receipt {
            Some(verified) => verified.0.clone(),
            None => pinned_plan(expected.kind).map_err(io::Error::other)?,
        };
        if pinned_identity(&plan)? != *expected {
            return Err(invalid());
        }
        Self::open_files(root, plan)
    }

    pub fn open(root: &Path, kind: KernelKind) -> io::Result<Self> {
        let plan = pinned_plan(kind).map_err(io::Error::other)?;
        Self::open_plan(root, plan)
    }

    /// Only an absent build directory permits a download. A missing member
    /// inside a published directory requires explicit retirement first.
    pub fn lookup(root: &Path, kind: KernelKind) -> Result<Option<Self>, transfer::Failure> {
        let plan = pinned_plan(kind).map_err(|_manifest| transfer::Failure::Store)?;
        Self::lookup_plan(root, plan)
    }

    fn open_plan(root: &Path, plan: InstallPlan) -> io::Result<Self> {
        Self::open_files(root, plan).map(|opened| opened.build)
    }

    fn open_files(root: &Path, plan: InstallPlan) -> io::Result<OpenedBuild> {
        Self::lookup_files(root, plan)
            .map_err(|failure| {
                if failure == transfer::Failure::Busy {
                    io::ErrorKind::WouldBlock.into()
                } else if failure == transfer::Failure::Corrupt {
                    invalid()
                } else {
                    io::Error::other(failure.code())
                }
            })?
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn lookup_plan(root: &Path, plan: InstallPlan) -> Result<Option<Self>, transfer::Failure> {
        Ok(Self::lookup_files(root, plan)?.map(|opened| opened.build))
    }

    fn lookup_files(
        root: &Path,
        plan: InstallPlan,
    ) -> Result<Option<OpenedBuild>, transfer::Failure> {
        use transfer::Failure;
        let mut dir = root.to_owned();
        let slot = lease::slot(&plan);
        for component in [plan.kind.id(), "versions", slot.as_str()] {
            dir.push(component);
            match dir.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Ok(_) | Err(_) => return Err(Failure::Store),
            }
        }
        let guard = lease::acquire(&root.join(plan.kind.id()), &plan).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                Failure::Busy
            } else {
                Failure::Store
            }
        })?;
        let identity = pinned_identity(&plan).map_err(|_manifest| Failure::Store)?;
        // Only the contents of a real build directory can be repaired by
        // retirement. Never offer to remove a malformed store or lease path.
        let executable = verify_files(&dir, &plan).map_err(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::NotFound
            ) {
                Failure::Corrupt
            } else {
                Failure::Store
            }
        })?;
        let build = Self {
            root: root.to_owned(),
            _lease: guard,
            dir,
            plan,
            identity,
        };
        Ok(Some(OpenedBuild { build, executable }))
    }

    #[must_use]
    pub const fn identity(&self) -> &BuildIdentity {
        &self.identity
    }

    #[must_use]
    pub fn executable(&self) -> PathBuf {
        self.dir.join(self.plan.install_name)
    }

    pub fn verify(&self) -> io::Result<()> {
        verify_files(&self.dir, &self.plan).map(drop)
    }
}

/// Return the actual executable handle only after all companion checks pass.
/// Linux authorization must inspect this same file description.
fn verify_files(dir: &Path, plan: &InstallPlan) -> io::Result<File> {
    verify_files_with(dir, plan, admission::Pass::Full)
}

fn verify_files_with(
    dir: &Path,
    plan: &InstallPlan,
    pass: admission::Pass<'_>,
) -> io::Result<File> {
    if !dir.symlink_metadata()?.is_dir() || fs::read_dir(dir)?.count() != plan.files.len() {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if dir.symlink_metadata()?.permissions().mode() & 0o7777 != 0o700 {
            return Err(invalid());
        }
    }
    let mut executable = None;
    for (name, expected) in &plan.files {
        let path = dir.join(name);
        let meta = path.symlink_metadata()?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_UNPACKED {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let mode = if name == plan.install_name {
                0o700
            } else {
                0o600
            };
            if meta.mode() & 0o7777 != mode || meta.nlink() != 1 {
                return Err(invalid());
            }
        }
        let opened = File::open(path)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt as _;
            let actual = opened.metadata()?;
            if actual.uid() != rustix::process::geteuid().as_raw()
                || actual.dev() != meta.dev()
                || actual.ino() != meta.ino()
            {
                return Err(invalid());
            }
            if linux::inspect(&opened)? == linux::FileCapabilities::Tun && name != plan.install_name
            {
                return Err(invalid());
            }
        }
        if pass.needs_digest(name, &opened)? {
            let mut digest = Sha256::new();
            let mut file = (&opened).take(MAX_UNPACKED + 1);
            let mut buffer = [0_u8; 8192];
            loop {
                let read = file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                #[cfg(test)]
                admission::HASHED.set(admission::HASHED.get() + read as u64);
                digest.update(buffer.get(..read).ok_or_else(invalid)?);
            }
            if hex::encode(digest.finalize()) != expected.as_str() {
                return Err(invalid());
            }
        }
        if name == plan.install_name {
            executable = Some(opened);
        }
    }
    executable.ok_or_else(invalid)
}

struct Extraction<'a> {
    dir: &'a Path,
    members: BTreeMap<&'a str, &'a str>,
    remaining: u64,
    written: usize,
    hashes: Option<BTreeMap<String, Sha256Hex>>,
}

impl Extraction<'_> {
    fn tar(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut archive = tar::Archive::new(GzDecoder::new(bytes).take(MAX_UNPACKED + 1));
        for entry in archive.entries()? {
            let item = entry?;
            let name = item.path_bytes().into_owned();
            self.write(
                &name,
                item.header().entry_type().is_file(),
                item.size(),
                item,
            )?;
        }
        if archive.into_inner().limit() == 0 {
            return Err(invalid());
        }
        Ok(())
    }

    fn zip(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
        archive.validate_header_consistency()?;
        for index in 0..archive.len() {
            let item = archive.by_index(index)?;
            let name = item.name_raw().to_owned();
            let regular = item.is_file()
                && item
                    .unix_mode()
                    .is_none_or(|mode| matches!(mode & 0o170000, 0 | 0o100000));
            self.write(&name, regular, item.size(), item)?;
        }
        Ok(())
    }

    fn write(
        &mut self,
        raw: &[u8],
        regular: bool,
        size: u64,
        mut input: impl Read,
    ) -> io::Result<()> {
        let key = std::str::from_utf8(raw).map_err(|_encoding| invalid())?;
        let Some(&name) = self.members.get(key) else {
            return Ok(());
        };
        // Keep the key so a duplicate is rejected by create_new, even when
        // two archive members would resolve to the same local filename.
        if !regular || size == 0 || size > self.remaining {
            return Err(invalid());
        }
        self.remaining -= size;
        let mut options = File::options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut output = options
            .create_new(true)
            .write(true)
            .open(self.dir.join(name))
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    invalid()
                } else {
                    error
                }
            })?;
        let mut buffer = [0; 16384];
        let mut written = 0;
        let mut hash = self.hashes.as_ref().map(|_| Sha256::new());
        loop {
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            written += n as u64;
            if written > size {
                return Err(invalid());
            }
            let chunk = buffer.get(..n).ok_or_else(invalid)?;
            if let Some(digest) = &mut hash {
                digest.update(chunk);
            }
            output.write_all(chunk)?;
        }
        if written != size {
            return Err(invalid());
        }
        if let (Some(digest), Some(hashes)) = (hash, &mut self.hashes) {
            let pin =
                Sha256Hex::try_from(hex::encode(digest.finalize())).map_err(|_hex| invalid())?;
            if hashes.insert(name.to_owned(), pin).is_some() {
                return Err(invalid());
            }
        }
        output.sync_all()?;
        self.written += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
