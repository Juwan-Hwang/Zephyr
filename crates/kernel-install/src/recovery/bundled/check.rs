//! Linux rollback checks use the pinned static executable, an empty root
//! and a private network namespace. No mutable state from the live home is
//! mounted. Never retry without isolation when user namespaces are disabled.
use super::{missing::Missing, BundledLaunch, BundledReplay, BundledSource};
use crate::{
    invalid, private_workspace,
    probe::{isolated_check, MAX_DEPENDENCIES, MAX_TOTAL},
    read_provider_file,
    recovery::codec::DOCUMENT,
    write_new_private_file, ProviderFile,
};
use sha2::Digest as _;
use std::{
    collections::BTreeMap, fs, io, os::unix::fs::MetadataExt as _, path::Path, process::Command,
    sync::Arc,
};
use zephyr_kernel::{Kernel, LaunchMode};

/// Non-serializable. Only this delivery and the files checked with it may
/// take part in the handoff. Staging disappears before returning the receipt.
pub struct BundledCheck {
    launch: Arc<BundledLaunch>,
    delivered: Box<[u8]>,
    report: zephyr_kernel::RenderReport,
    files: Vec<ProviderFile>,
    copies: BTreeMap<String, Vec<u8>>,
    missing: BTreeMap<String, Missing>,
}

fn isolated(launch: &BundledLaunch, work: &Path, active: &dyn Fn() -> bool) -> io::Result<()> {
    let wrapper = Path::new("/usr/bin/bwrap");
    let meta = wrapper.symlink_metadata()?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o6022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let spec = Kernel::default()
        .launch(launch.paths(), LaunchMode::Check, &[])
        .map_err(|_args| invalid())?;
    // Bind the checked handle via the inherited descriptor. Keep all
    // profile text, dependency names and credentials off the command line.
    let mut child = Command::new(wrapper);
    child
        .env_clear()
        .current_dir(work)
        .stdin(launch.executable.try_clone()?)
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/proc/self/fd/0",
            "/kernel",
            "--ro-bind",
        ])
        .arg(work)
        .args(["/work", "--chdir", "/work", "--", "/kernel"])
        .args(spec.args);
    launch.confirm()?;
    isolated_check(&mut child, active)
}

impl BundledLaunch {
    /// Establish the initial content manifest from the actual delivered
    /// document. Use the same aggregate limits as the isolated staging pass.
    pub fn manifest(
        &self,
        delivered: &[u8],
        active: &dyn Fn() -> bool,
    ) -> io::Result<BTreeMap<String, [u8; 32]>> {
        self.confirm()?;
        let required = zephyr_kernel::mihomo::rollback_files(delivered)
            .filter(|files| files.len() <= MAX_DEPENDENCIES)
            .ok_or_else(invalid)?;
        let mut budget = MAX_TOTAL;
        let mut manifest = BTreeMap::new();
        for name in required {
            let bytes = read_provider_file(&self.paths().home, &name, budget, active)?;
            budget = budget.checked_sub(bytes.len() as u64).ok_or_else(invalid)?;
            manifest.insert(name, sha2::Sha256::digest(&bytes).into());
        }
        self.confirm()?;
        Ok(manifest)
    }
}

struct Staging {
    live: Vec<ProviderFile>,
    staged: Vec<ProviderFile>,
    copies: BTreeMap<String, Vec<u8>>,
    missing: BTreeMap<String, Missing>,
}

fn stage(
    launch: &BundledLaunch,
    work: &Path,
    dependencies: &BTreeMap<String, [u8; 32]>,
    archived: Option<&BTreeMap<String, &[u8]>>,
    active: &dyn Fn() -> bool,
) -> io::Result<Staging> {
    let mut copies = BTreeMap::new();
    let mut missing = BTreeMap::new();
    let mut live = Vec::new();
    let mut staged = Vec::new();
    let mut budget = MAX_TOTAL;
    for (relative, digest) in dependencies {
        // read_provider_file checks every component before we may use it
        // below the private staging directory, including nested paths.
        let home = &launch.paths().home;
        let bytes = match read_provider_file(home, relative, budget, active) {
            Ok(bytes) => {
                live.push(ProviderFile::verify(home, relative, *digest, active)?);
                bytes
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let copy = archived
                    .and_then(|files| files.get(relative))
                    .ok_or(error)?;
                missing.insert(relative.clone(), Missing::pin(home, relative, *digest)?);
                copy.to_vec()
            }
            Err(error) => return Err(error),
        };
        budget = budget.checked_sub(bytes.len() as u64).ok_or_else(invalid)?;
        let path = work.join(relative);
        fs::create_dir_all(path.parent().ok_or_else(invalid)?)?;
        write_new_private_file(&path, &bytes)?;
        staged.push(ProviderFile::verify(work, relative, *digest, active)?);
        copies.insert(relative.clone(), bytes);
    }
    Ok(Staging {
        live,
        staged,
        copies,
        missing,
    })
}

impl BundledCheck {
    /// The host supplies the exact scoped dependency manifest from the
    /// authenticated context. Missing, changed and unapproved paths fail
    /// closed. Custom switches that could skip the check are not accepted.
    pub fn prepare(
        root: &Path,
        launch: Arc<BundledLaunch>,
        source: &BundledSource<'_>,
        dependencies: &BTreeMap<String, [u8; 32]>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        Self::check(root, launch, source, dependencies, None, active)
    }

    /// Only the authenticated recovery path may supply absent local files.
    /// Existing files always have to match. No writes reach the live home
    /// until the recovery owner installs the checked delivery.
    pub fn replay(
        root: &Path,
        launch: Arc<BundledLaunch>,
        replay: &BundledReplay<'_>,
        dependencies: &BTreeMap<String, [u8; 32]>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        let checked = Self::check(
            root,
            launch,
            &replay.source,
            dependencies,
            Some(&replay.copies),
            active,
        )?;
        checked.confirm_copies(&replay.copies)?;
        Ok(checked)
    }

    fn check(
        root: &Path,
        launch: Arc<BundledLaunch>,
        source: &BundledSource<'_>,
        dependencies: &BTreeMap<String, [u8; 32]>,
        archived: Option<&BTreeMap<String, &[u8]>>,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Self> {
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let standard = Kernel::default()
            .launch(launch.paths(), LaunchMode::Run, &[])
            .map_err(|_args| invalid())?;
        if standard != *launch.run()
            || dependencies.len() > MAX_DEPENDENCIES
            || !(1..=DOCUMENT).contains(&source.delivered.len())
            || root.canonicalize()? == launch.paths().home.canonicalize()?
        {
            return Err(invalid());
        }
        let report = source.verify_projection()?;
        let required =
            zephyr_kernel::mihomo::rollback_files(source.delivered).ok_or_else(invalid)?;
        if !required.iter().eq(dependencies.keys()) {
            return Err(invalid());
        }
        launch.confirm()?;
        let directory = private_workspace(root, ".rollback-")?;
        let work = directory.path();
        let filename = super::name(&launch.paths().rendered)?;
        write_new_private_file(&work.join(filename), source.delivered)?;
        let Staging {
            live: files,
            mut staged,
            copies,
            missing,
        } = stage(&launch, work, dependencies, archived, active)?;
        if !zephyr_kernel::mihomo::rollback_rule_files_valid(source.delivered, &copies) {
            return Err(invalid());
        }
        staged.push(ProviderFile::verify(
            work,
            filename,
            sha2::Sha256::digest(source.delivered).into(),
            active,
        )?);
        isolated(&launch, work, active)?;
        ProviderFile::confirm_batch(&staged, work)?;
        drop(staged);
        directory.close()?;
        let receipt = Self {
            launch,
            files,
            copies,
            missing,
            delivered: source.delivered.into(),
            report,
        };
        receipt.confirm()?;
        Ok(receipt)
    }

    /// Seal the exact copies used in the isolated check. Never reopen a
    /// mutable source path to obtain the bytes for the rollback image.
    pub fn seal(
        &self,
        source: &BundledSource<'_>,
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<crate::recovery::SealedSnapshot> {
        self.confirm()?;
        if source.delivered != self.delivered() {
            return Err(invalid());
        }
        source.seal(&self.launch, key, id, &self.copies)
    }

    pub fn confirm_copies(&self, copies: &BTreeMap<String, &[u8]>) -> io::Result<()> {
        if copies.len() != self.copies.len()
            || self
                .copies
                .iter()
                .any(|(name, content)| copies.get(name).copied() != Some(content.as_slice()))
        {
            return Err(invalid());
        }
        self.confirm()
    }

    /// Short admission check. The caller separately revalidates profile,
    /// host policy, choices and ownership of the retiring run.
    pub fn confirm(&self) -> io::Result<()> {
        self.launch.confirm()?;
        let home = &self.launch.paths().home;
        for (name, pin) in &self.missing {
            pin.confirm(home, name)?;
        }
        ProviderFile::confirm_batch(&self.files, home)
    }

    #[must_use]
    pub fn launch(&self) -> &BundledLaunch {
        &self.launch
    }

    #[must_use]
    pub fn delivered(&self) -> &[u8] {
        &self.delivered
    }
}

/// The ordinary run file may contain an unapplied draft. A handoff may reuse
/// an exact private copy or recreate a missing one, never displace a draft.
pub struct BundledDelivery {
    check: BundledCheck,
    file: Option<ProviderFile>,
}

impl BundledCheck {
    fn pin(&self, active: &dyn Fn() -> bool) -> io::Result<ProviderFile> {
        let paths = self.launch.paths();
        let file = ProviderFile::verify(
            &paths.home,
            super::name(&paths.rendered)?,
            sha2::Sha256::digest(&self.delivered).into(),
            active,
        )?;
        file.require_private()?;
        Ok(file)
    }

    /// Before retirement, bind the current file version or prove absence.
    /// A different draft blocks the operation while the old process is live.
    pub fn bind(self, active: &dyn Fn() -> bool) -> io::Result<BundledDelivery> {
        self.confirm()?;
        let file = match self.pin(active) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let delivery = BundledDelivery { check: self, file };
        delivery.confirm()?;
        Ok(delivery)
    }
}

impl BundledDelivery {
    #[must_use]
    pub const fn report(&self) -> &zephyr_kernel::RenderReport {
        &self.check.report
    }

    pub fn confirm(&self) -> io::Result<()> {
        self.check.confirm()?;
        let paths = self.check.launch.paths();
        if let Some(file) = &self.file {
            file.require_private()?;
            ProviderFile::confirm_batch(std::slice::from_ref(file), &paths.home)
        } else {
            match paths.rendered.symlink_metadata() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                _ => Err(invalid()),
            }
        }
    }

    /// Only after the recovery owner has proved retirement. A concurrent
    /// creator wins, even if it creates a file with the intended contents.
    pub fn install(&mut self, active: &dyn Fn() -> bool) -> io::Result<()> {
        use std::io::Write as _;
        self.confirm()?;
        if !active() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        while let Some((name, pin)) = self.check.missing.first_key_value() {
            let copy = self.check.copies.get(name).ok_or_else(invalid)?;
            let file = pin.install(&self.check.launch.paths().home, name, copy, active)?;
            self.check.files.push(file);
            self.check.missing.pop_first();
        }
        self.confirm()?;
        if self.file.is_none() {
            let paths = self.check.launch.paths();
            let mut temp = tempfile::NamedTempFile::new_in(&paths.home)?;
            temp.write_all(&self.check.delivered)?;
            temp.as_file().sync_all()?;
            let staged = ProviderFile::verify(
                &paths.home,
                super::name(temp.path())?,
                sha2::Sha256::digest(&self.check.delivered).into(),
                active,
            )?;
            self.confirm()?;
            staged.require_private()?;
            ProviderFile::confirm_batch(std::slice::from_ref(&staged), &paths.home)?;
            if !active() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let installed = temp
                .persist_noclobber(&paths.rendered)
                .map_err(|e| e.error)?;
            self.check.launch.home.sync_all()?;
            let pinned = self.check.pin(active)?;
            if !pinned.same_file(&installed)? {
                return Err(invalid());
            }
            self.file = Some(pinned);
        }
        self.confirm()
    }

    /// An absent path can pass preflight but cannot authorize a launch.
    pub fn installed(&self) -> io::Result<&Arc<BundledLaunch>> {
        if !self.check.missing.is_empty() {
            return Err(invalid());
        }
        self.file.as_ref().ok_or_else(invalid)?;
        self.confirm()?;
        Ok(&self.check.launch)
    }
}
