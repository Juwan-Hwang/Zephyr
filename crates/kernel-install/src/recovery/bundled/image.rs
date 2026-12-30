//! A sealed rollback image is not an executable command. Require a second,
//! independently verified launch and current host intent before replay.
use super::BundledLaunch;
use crate::probe::{MAX_DEPENDENCIES, MAX_TOTAL};
use crate::{
    invalid,
    recovery::{
        codec::{put, take, CONTEXT, DOCUMENT},
        SealedSnapshot, Store,
    },
};
use std::{collections::BTreeMap, io};
use zephyr_kernel::{Canonical, Kernel, Platform, RenderInput, Rendered};

const MAGIC: &[u8] = b"zephyr/bundled/v2";

/// Keep the subscription, accepted base and final input separate. In
/// particular a DNS overlay may only exist in the final input. The delivered
/// bytes are what the primary consumed, including any adapter projection.
/// Context binds the host's settings, selection, protection and intent.
pub struct BundledSource<'a> {
    pub profile: &'a str,
    pub context: &'a [u8],
    pub original: &'a [u8],
    pub base: &'a str,
    pub effective: &'a str,
    pub delivered: &'a [u8],
}

impl BundledSource<'_> {
    pub(super) fn verify_projection(&self) -> io::Result<zephyr_kernel::RenderReport> {
        let rendered = Kernel::default().render(&RenderInput {
            canonical: Canonical::Text(self.effective),
            platform: Platform::current(),
        });
        let expected = match &rendered {
            Rendered::Identity { .. } => self.effective.as_bytes(),
            Rendered::Derived { bytes, .. } => bytes,
            Rendered::Blocked { .. } => return Err(invalid()),
        };
        if expected != self.delivered {
            return Err(invalid());
        }
        Ok(rendered.report().clone())
    }

    fn encode(&self, command: &[u8], copies: &BTreeMap<String, Vec<u8>>) -> io::Result<Vec<u8>> {
        let fields = [
            (command, CONTEXT),
            (self.profile.as_bytes(), CONTEXT),
            (self.context, CONTEXT),
            (self.original, DOCUMENT),
            (self.base.as_bytes(), DOCUMENT),
            (self.effective.as_bytes(), DOCUMENT),
            (self.delivered, DOCUMENT),
        ];
        if fields
            .iter()
            .any(|(data, max)| data.is_empty() || data.len() > *max)
        {
            return Err(invalid());
        }
        self.verify_projection()?;
        let mut bytes = MAGIC.to_vec();
        for (field, _) in fields {
            put(&mut bytes, field)?;
        }
        let names = required(self.delivered)?;
        if !names.iter().eq(copies.keys()) {
            return Err(invalid());
        }
        // Names are derived from the authenticated delivery, in sorted
        // order. No path from an attachment record is ever trusted.
        let mut remaining = MAX_TOTAL;
        for content in copies.values() {
            remaining = remaining
                .checked_sub(content.len() as u64)
                .ok_or_else(invalid)?;
            if content.is_empty() {
                return Err(invalid());
            }
            put(&mut bytes, content)?;
        }
        Ok(bytes)
    }

    pub(super) fn seal(
        &self,
        launch: &BundledLaunch,
        key: &[u8; 32],
        id: [u8; 16],
        copies: &BTreeMap<String, Vec<u8>>,
    ) -> io::Result<SealedSnapshot> {
        launch.confirm()?;
        SealedSnapshot::seal(key, id, self.encode(&launch.evidence()?, copies)?)
    }
}

fn required(delivered: &[u8]) -> io::Result<std::collections::BTreeSet<String>> {
    zephyr_kernel::mihomo::rollback_files(delivered)
        .filter(|names| names.len() <= MAX_DEPENDENCIES)
        .ok_or_else(invalid)
}

pub struct BundledReplay<'a> {
    pub(super) source: BundledSource<'a>,
    pub(super) copies: BTreeMap<String, &'a [u8]>,
}

impl<'a> BundledReplay<'a> {
    #[must_use]
    pub const fn source(&self) -> &BundledSource<'a> {
        &self.source
    }

    #[must_use]
    pub const fn copies(&self) -> &BTreeMap<String, &'a [u8]> {
        &self.copies
    }
}

/// Hold the authenticated plaintext without duplicating full YAML documents.
/// Release the store writer before doing projection or self-check work.
pub struct BundledImage(Vec<u8>);

fn text(field: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(field).map_err(|_utf8| invalid())
}

impl BundledImage {
    /// Dispatch only after authenticating the referenced snapshot. A failed
    /// read is never permission to try a different recovery protocol.
    pub fn identifies(store: &Store, key: &[u8; 32], id: [u8; 16]) -> io::Result<bool> {
        Ok(store.read_snapshot(key, id)?.starts_with(MAGIC))
    }

    pub fn open(store: &Store, key: &[u8; 32], id: [u8; 16]) -> io::Result<Self> {
        let bytes = store.read_snapshot(key, id)?;
        if !bytes.starts_with(MAGIC) {
            return Err(invalid());
        }
        Ok(Self(bytes))
    }

    /// Read only the authenticated intent after independently resolving the
    /// local launch and profile. This alone does not authorize replay.
    pub fn context(&self, launch: &BundledLaunch, profile: &str) -> io::Result<&[u8]> {
        launch.confirm()?;
        self.bound_context(&launch.evidence()?, profile)
    }

    fn bound_context(&self, command: &[u8], profile: &str) -> io::Result<&[u8]> {
        let mut input = self.0.strip_prefix(MAGIC).ok_or_else(invalid)?;
        if take(&mut input, CONTEXT)? != command || text(take(&mut input, CONTEXT)?)? != profile {
            return Err(invalid());
        }
        take(&mut input, CONTEXT)
    }

    /// Return the reproducible delivery for a fresh native self-check. No
    /// settings, credentials or process registration are published here.
    pub fn replay(
        &self,
        launch: &BundledLaunch,
        profile: &str,
        context: &[u8],
    ) -> io::Result<BundledReplay<'_>> {
        launch.confirm()?;
        self.decode(&launch.evidence()?, profile, context)
    }

    fn decode(
        &self,
        command: &[u8],
        profile: &str,
        context: &[u8],
    ) -> io::Result<BundledReplay<'_>> {
        let mut input = self.0.strip_prefix(MAGIC).ok_or_else(invalid)?;
        if take(&mut input, CONTEXT)? != command {
            return Err(invalid());
        }
        let saved = BundledSource {
            profile: text(take(&mut input, CONTEXT)?)?,
            context: take(&mut input, CONTEXT)?,
            original: take(&mut input, DOCUMENT)?,
            base: text(take(&mut input, DOCUMENT)?)?,
            effective: text(take(&mut input, DOCUMENT)?)?,
            delivered: take(&mut input, DOCUMENT)?,
        };
        if saved.profile != profile
            || saved.context != context
            || input.len() as u64 > MAX_TOTAL + 4 * MAX_DEPENDENCIES as u64
        {
            return Err(invalid());
        }
        saved.verify_projection()?;
        let mut remaining = usize::try_from(MAX_TOTAL).map_err(|_limit| invalid())?;
        let mut copies = BTreeMap::new();
        for name in required(saved.delivered)? {
            let content = take(&mut input, remaining)?;
            remaining = remaining.checked_sub(content.len()).ok_or_else(invalid)?;
            copies.insert(name, content);
        }
        if !input.is_empty() {
            return Err(invalid());
        }
        Ok(BundledReplay {
            source: saved,
            copies,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> BundledSource<'static> {
        let effective = "# naive in comment\r\nmode: rule\r\ndns: {enable: true}\r\n";
        BundledSource {
            profile: "a.yaml",
            context: b"selection, protection, owner, revision",
            original: b"# original\nmode: rule\n",
            base: "mode: rule\ndns: {enable: false}\n",
            effective,
            delivered: effective.as_bytes(),
        }
    }

    #[test]
    fn replay_checks_the_projection_and_all_boundaries() -> io::Result<()> {
        let mut source = sample();
        let command = b"test launch";
        let mut image = BundledImage(source.encode(command, &BTreeMap::new())?);
        let decode = |image: &BundledImage| {
            image
                .decode(command, source.profile, source.context)
                .map(drop)
        };
        decode(&image)?;
        assert_eq!(
            image.bound_context(command, source.profile)?,
            source.context
        );
        assert!(image.bound_context(b"other", source.profile).is_err());
        assert!(image.bound_context(command, "b.yaml").is_err());
        assert!(image
            .decode(b"other", source.profile, source.context)
            .is_err());
        assert!(image.decode(command, "b.yaml", source.context).is_err());
        assert!(image
            .decode(command, source.profile, b"new protection")
            .is_err());
        image.0.push(0);
        assert!(decode(&image).is_err());
        image.0.pop();
        *image.0.last_mut().ok_or_else(invalid)? = b' ';
        assert!(decode(&image).is_err());
        image.0.pop();
        assert!(decode(&image).is_err());
        source.delivered = source.base.as_bytes();
        assert!(source.encode(command, &BTreeMap::new()).is_err());
        source.effective = "proxies: [{name: a, type: naive}]\nproxy-groups: [{name: G, type: select, proxies: [a]}]\nrules: ['MATCH,G']";
        source.delivered = source.effective.as_bytes();
        assert!(source.encode(command, &BTreeMap::new()).is_err());
        Ok(())
    }

    #[test]
    fn replay_requires_exact_copies_and_borrows_the_authenticated_bytes() -> io::Result<()> {
        let effective = "rule-providers: {local: {type: file, path: ./rules/a.yaml}}";
        let source = BundledSource {
            effective,
            delivered: effective.as_bytes(),
            ..sample()
        };
        let command = b"fixture";
        let bytes = b"payload: ['+.invalid']\r\n";
        let copies = BTreeMap::from([("rules/a.yaml".to_owned(), bytes.to_vec())]);
        assert!(source.encode(command, &BTreeMap::new()).is_err());
        assert!(sample().encode(command, &copies).is_err());
        let mut image = BundledImage(source.encode(command, &copies)?);
        let replay = image.decode(command, source.profile, source.context)?;
        assert_eq!(
            replay.copies.get("rules/a.yaml").copied(),
            Some(bytes.as_slice())
        );
        image.0.pop();
        assert!(image
            .decode(command, source.profile, source.context)
            .is_err());
        Ok(())
    }

    #[test]
    fn projected_bytes_and_original_input_are_not_interchangeable() -> io::Result<()> {
        let mut source = sample();
        source.effective =
            "proxies: [{name: one, type: ss, server: 127.0.0.1, port: 443, x-origin: custom}]";
        let Rendered::Derived { bytes, .. } = Kernel::default().render(&RenderInput {
            canonical: Canonical::Text(source.effective),
            platform: Platform::current(),
        }) else {
            return Err(invalid());
        };
        let command = b"test launch";
        source.delivered = source.effective.as_bytes();
        assert!(source.encode(command, &BTreeMap::new()).is_err());
        source.delivered = &bytes;
        let image = BundledImage(source.encode(command, &BTreeMap::new())?);
        let replay = image.decode(command, source.profile, source.context)?;
        assert_eq!(replay.source.effective, source.effective);
        assert_eq!(replay.source.delivered, bytes);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn official(home: &std::path::Path) -> io::Result<std::path::PathBuf> {
        use std::{fs, io::Seek as _, os::unix::fs::PermissionsExt as _, path::PathBuf};
        use zephyr_kernel::manifest::Manifest;

        let exe = home.join(
            Kernel::default()
                .descriptor()
                .primary_binary_name(Platform::current()),
        );
        let entry = Manifest::embedded()
            .map_err(|_manifest| invalid())?
            .kernels
            .get(&Kernel::default().kind())
            .ok_or_else(invalid)?;
        let asset = entry
            .assets
            .get(&format!("linux-{}", std::env::consts::ARCH))
            .ok_or_else(invalid)?;
        let root = PathBuf::from(std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or_else(invalid)?);
        let mut archive = fs::File::open(root.join(asset.name.replace("{ver}", &entry.version)))?;
        if Some(archive.metadata()?.len()) != asset.size
            || super::super::digest(&archive, &|| true)? != asset.sha256.as_str()
        {
            return Err(invalid());
        }
        archive.rewind()?;
        let mut output = fs::File::create_new(&exe)?;
        io::copy(&mut flate2::read::GzDecoder::new(archive), &mut output)?;
        output.set_permissions(fs::Permissions::from_mode(0o700))?;
        drop(output);
        Ok(exe)
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official baseline archive"]
    fn official_resume_bundled_publication() -> io::Result<()> {
        use crate::recovery::BundledRunFile;
        use std::{fs, os::unix::fs::MetadataExt as _, sync::Arc};
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let exe = official(home)?;
        let launch = Arc::new(BundledLaunch::verify(home, &exe, &[], &|| true)?);
        let draft = &launch.paths().rendered;
        let image = |text: &str| {
            let source = BundledSource {
                effective: text,
                delivered: text.as_bytes(),
                ..sample()
            };
            source
                .encode(&launch.evidence()?, &BTreeMap::new())
                .map(BundledImage)
        };
        let a = image("mode: rule\n")?;
        let b = image("mode: global\n")?;
        let old = a.replay(&launch, sample().profile, sample().context)?;
        let target = b.replay(&launch, sample().profile, sample().context)?;
        let prepare = |previous, active| {
            BundledRunFile::resume_publication(Arc::clone(&launch), &target, previous, &|| active)
        };
        assert!(prepare(None, false).is_err());
        assert!(!draft.try_exists()?);
        let absent = prepare(None, true)?;
        crate::write_new_private_file(draft, b"other draft")?;
        assert!(absent().is_err());
        assert!(prepare(Some(&old), true).is_err());
        assert_eq!(fs::read(draft)?, b"other draft");
        fs::remove_file(draft)?;
        crate::write_new_private_file(draft, old.source.delivered)?;
        assert!(prepare(None, true).is_err());
        let replaced = prepare(Some(&old), true)?;
        fs::remove_file(draft)?;
        crate::write_new_private_file(draft, old.source.delivered)?;
        assert!(replaced().is_err());
        assert_eq!(fs::read(draft)?, old.source.delivered);
        prepare(Some(&old), true)?()?;
        assert_eq!(fs::read(draft)?, target.source.delivered);
        let installed = draft.metadata()?.ino();
        prepare(Some(&old), true)?()?;
        assert_eq!(draft.metadata()?.ino(), installed);
        fs::remove_file(draft)?;
        prepare(None, true)?()?;
        assert_eq!(fs::read(draft)?, target.source.delivered);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official baseline archive"]
    fn official_bundled_replay() -> io::Result<()> {
        use std::fs;
        use zephyr_kernel::recovery::{Change, Run, Snapshot};
        let dir = tempfile::tempdir()?;
        let home = dir.path();
        let source = sample();
        let exe = official(home)?;
        let verify = |args: &[String]| BundledLaunch::verify(home, &exe, args, &|| true);
        let launch = verify(&[])?;
        let key = [8; 32];
        let id = [3; 16];
        let run = Run {
            session: [2; 16],
            instance: 1,
            apply: 1,
        };
        let change = Change {
            operation: 1,
            target: Snapshot { id, run },
        };
        let sealed = source.seal(&launch, &key, id, &BTreeMap::new())?;
        let mut store = Store::acquire(home)?;
        store.reserve(&store.read()?, change, None, &[sealed])?;
        drop(store);
        let store = Store::acquire(home)?;
        assert!(BundledImage::open(&store, &[9; 32], id).is_err());
        let image = BundledImage::open(&store, &key, id)?;
        drop(store);
        let replay = image.replay(&verify(&[])?, source.profile, source.context)?;
        assert_eq!(replay.source.original, source.original);
        assert_eq!(replay.source.base, source.base);
        assert_eq!(replay.source.delivered, source.delivered);
        let other = verify(&["-m".to_owned()])?;
        assert!(image
            .replay(&other, source.profile, source.context)
            .is_err());
        let previous = home.join("previous");
        fs::rename(&exe, &previous)?;
        fs::copy(&previous, &exe)?;
        assert!(launch.confirm().is_err());
        assert!(source.seal(&launch, &key, id, &BTreeMap::new()).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn verify_closed_file(
        delivery: &crate::recovery::BundledDelivery,
        home: &std::path::Path,
    ) -> io::Result<()> {
        #[cfg(feature = "singbox")]
        assert!(delivery.hosted_input().is_err());
        let parked = delivery.controller_only(&|| true)?;
        assert_eq!(
            parked.command().args.last().ok_or_else(invalid)?,
            "/proc/self/fd/2"
        );
        let reader = parked.startup_stderr()?;
        assert!(reader.set_len(0).is_err());
        parked.confirm()?;
        drop(parked);
        assert!(home.join("run_config.yaml").is_file());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn trial_publication(
        draft: &std::path::Path,
        text: &str,
        bind: impl Fn() -> io::Result<crate::recovery::BundledDelivery>,
    ) -> io::Result<()> {
        let mut missing = bind()?;
        let receipt = missing.run_file().clone();
        receipt.retire()?;
        assert!(missing.install(&|| true).is_err());
        assert!(missing.install_trial(&|| true).is_err());
        assert!(!draft.try_exists()?);

        let mut cancelled = bind()?;
        let receipt = cancelled.run_file().clone();
        cancelled.install_trial(&|| true)?;
        let startup = cancelled.controller_only(&|| true)?;
        assert!(cancelled.install_trial(&|| true).is_err());
        receipt.confirm_trial()?;
        receipt.retire()?;
        assert!(startup.confirm().is_err());
        assert!(startup.startup_stderr().is_err());
        assert!(cancelled.installed().is_err());
        assert!(cancelled.run_file().publish_after_promotion().is_err());
        assert!(!draft.try_exists()?);

        for content in [text.as_bytes(), b"new draft"] {
            let mut trial = bind()?;
            let receipt = trial.run_file().clone();
            trial.install_trial(&|| true)?;
            trial.run_file().confirm_trial()?;
            assert!(!draft.try_exists()?);
            crate::write_new_private_file(draft, content)?;
            assert!(trial.run_file().confirm_trial().is_err());
            assert!(trial.run_file().publish_after_promotion().is_err());
            assert_eq!(std::fs::read(draft)?, content);
            std::fs::remove_file(draft)?;
            assert!(receipt.publish_after_promotion().is_err());
            assert!(trial.confirm().is_err());
        }
        let mut trial = bind()?;
        let receipt = trial.run_file().clone();
        trial.install_trial(&|| true)?;
        trial.run_file().publish_after_promotion()?;
        assert!(receipt.retire().is_err());
        assert_eq!(std::fs::read(draft)?, text.as_bytes());
        std::fs::remove_file(draft)?;
        assert!(receipt.publish_after_promotion().is_err());
        assert!(trial.install(&|| true).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn retire_pinned(
        draft: &std::path::Path,
        mut delivery: crate::recovery::BundledDelivery,
    ) -> io::Result<()> {
        let receipt = delivery.run_file().clone();
        delivery.install(&|| receipt.confirm_trial().is_err())?;
        let startup = delivery.controller_only(&|| true)?;
        assert!(draft.try_exists()?);
        assert!(receipt.publish_after_promotion().is_err());
        delivery.installed()?;
        receipt.retire()?;
        assert!(!draft.try_exists()?);
        assert!(startup.confirm().is_err());
        assert!(delivery.installed().is_err());
        assert!(delivery.install(&|| true).is_err());
        crate::write_new_private_file(draft, b"replacement")?;
        assert!(delivery.run_file().retire().is_err());
        assert_eq!(std::fs::read(draft)?, b"replacement");
        std::fs::remove_file(draft)
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the official baseline archive and unprivileged bubblewrap"]
    fn official_anonymous_check() -> io::Result<()> {
        use std::{cell::Cell, collections::BTreeMap, sync::Arc};

        let root = tempfile::tempdir()?;
        let live = tempfile::tempdir()?;
        let exe = official(live.path())?;
        let launch = Arc::new(BundledLaunch::verify(live.path(), &exe, &[], &|| true)?);
        let observed = Cell::new(false);
        let active = || {
            let inspect = || -> io::Result<()> {
                for dir in root.path().read_dir()? {
                    assert_eq!(dir?.path().read_dir()?.count(), 0);
                    observed.set(true);
                }
                Ok(())
            };
            inspect().is_ok()
        };
        let prepare = |text: &str| {
            crate::recovery::BundledCheck::prepare(
                root.path(),
                Arc::clone(&launch),
                &BundledSource {
                    effective: text,
                    delivered: text.as_bytes(),
                    ..sample()
                },
                &BTreeMap::new(),
                None,
                &active,
            )
        };
        prepare("secret: synthetic-check\nrules: ['MATCH,REJECT']\n")?;
        assert!(observed.get());
        assert!(prepare("rules: ['MATCH,missing']\n").is_err());
        assert_eq!(root.path().read_dir()?.count(), 0);
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "singbox"))]
    #[test]
    #[ignore = "requires official Mihomo and sing-box archives and unprivileged bubblewrap"]
    fn official_comparison_checks() -> Result<(), Box<dyn std::error::Error>> {
        use crate::{recovery::ProbeLaunch, StagedBuild};
        use std::{fs, path::PathBuf, sync::Arc};
        use zephyr_kernel::{comparison::ProbePath, KernelKind};

        const SECRET: &str = "abcdefghijklmnopqrstuvwxyz012345";
        let assets = PathBuf::from(std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?);
        let root = tempfile::tempdir()?;
        let live = tempfile::tempdir()?;
        let exe = official(live.path())?;
        let bundled = Arc::new(BundledLaunch::verify(live.path(), &exe, &[], &|| true)?);
        let plan = crate::pinned_plan(KernelKind::SingBox)?;
        let archive = fs::read(assets.join(plan.url.path().rsplit('/').next().ok_or("archive")?))?;
        let extension = Arc::new(StagedBuild::pinned(root.path(), plan.kind, &archive)?.install()?);
        let source = "proxies: [{name: a, type: socks5, server: 192.0.2.1, port: 1080, dialer-proxy: b}, {name: b, type: http, server: 192.0.2.2, port: 8080}]";
        let path = ProbePath::compile(source, 0, extension.evidence.features()).ok_or("compile")?;
        let work = tempfile::tempdir()?;
        let first = ProbeLaunch::bundled(work.path(), bundled, &path, 1234, SECRET, &|| true)?;
        let second = ProbeLaunch::extension(work.path(), extension, &path, 1235, SECRET, &|| true)?;
        assert_ne!(first.identity().kind, second.identity().kind);
        assert_eq!(work.path().read_dir()?.count(), 2);
        for launch in [first, second] {
            assert!(launch.command(&|| false).is_err());
            let command = launch.command(&|| true)?;
            assert!(command
                .get_args()
                .all(|arg| !arg.to_string_lossy().contains(SECRET)));
            let dir = command.get_current_dir().ok_or("home")?;
            assert_eq!(dir.parent(), Some(work.path()));
            assert_eq!(dir.read_dir()?.count(), 0);
        }
        assert_eq!(work.path().read_dir()?.count(), 0);
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "singbox"))]
    #[test]
    #[ignore = "requires the official baseline archive and unprivileged bubblewrap"]
    fn official_isolated_check_hosted_rollback() -> io::Result<()> {
        use crate::recovery::BundledCheck;
        use std::sync::Arc;
        use zephyr_kernel::{managed::TunPlan, mihomo::RollbackPorts};

        let stage = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let exe = official(home.path())?;
        let launch = Arc::new(BundledLaunch::verify(home.path(), &exe, &[], &|| true)?);
        let text = "external-controller: 127.0.0.1:9090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nmixed-port: 7890\ntun: {enable: true, strict-route: true, dns-hijack: ['any:53', 'tcp://any:53']}\nrules: ['MATCH,DIRECT']\n";
        let source = BundledSource {
            effective: text,
            delivered: text.as_bytes(),
            ..sample()
        };
        let (plan, _) = TunPlan::from_bundled(source.delivered, Platform::current(), None)
            .ok_or_else(invalid)?;
        let root = stage.path();
        assert!(BundledCheck::prepare(
            root,
            Arc::clone(&launch),
            &source,
            &BTreeMap::new(),
            None,
            &|| true
        )
        .is_err());
        let prepare = |expected: &TunPlan, active| {
            BundledCheck::prepare_hosted(
                root,
                Arc::clone(&launch),
                &source,
                expected,
                None,
                &|| active,
            )
        };
        assert!(prepare(&plan, false).is_err());
        let mut other = plan.clone();
        other.controller.set_port(9091);
        assert!(prepare(&other, true).is_err());
        let checked = prepare(&plan, true)?;
        checked.confirm()?;
        let image = BundledImage(source.encode(&launch.evidence()?, &BTreeMap::new())?);
        let replay = image.replay(&launch, source.profile, source.context)?;
        assert!(BundledCheck::replay(
            root,
            Arc::clone(&launch),
            &replay,
            &BTreeMap::new(),
            None,
            &|| true
        )
        .is_err());
        let reopened =
            BundledCheck::replay_hosted(root, Arc::clone(&launch), &replay, &plan, None, &|| true)?;
        let mut delivery = reopened.bind(&|| true)?;
        let (input, closed) = delivery.hosted_input()?;
        assert_eq!(input.launch().identity(), launch.identity());
        assert_eq!(input.delivered(), checked.delivered());
        assert_eq!(
            RollbackPorts::private_startup(source.delivered).as_deref(),
            Some(closed)
        );
        assert!(!launch.paths().rendered.exists());
        delivery.install(&|| true)?;
        delivery.installed()?;
        assert!(delivery.controller_only(&|| true).is_err());
        assert_eq!(std::fs::read(&launch.paths().rendered)?, source.delivered);
        let ordinary = text.replace("enable: true", "enable: false");
        let local = || {
            BundledCheck::prepare(
                root,
                Arc::clone(&launch),
                &BundledSource {
                    effective: &ordinary,
                    delivered: ordinary.as_bytes(),
                    ..sample()
                },
                &BTreeMap::new(),
                None,
                &|| true,
            )
        };
        assert!(checked.bind_switch(&delivery).is_err());
        let draft = &launch.paths().rendered;
        let mut cancelled = local()?.bind_switch(&delivery)?;
        assert!(cancelled.install(&|| true).is_err());
        cancelled.install_trial(&|| true)?;
        cancelled.run_file().retire()?;
        delivery.hosted_input()?;
        assert_eq!(std::fs::read(draft)?, source.delivered);

        let mut trial = local()?.bind_switch(&delivery)?;
        trial.install_trial(&|| true)?;
        trial.run_file().confirm_trial()?;
        delivery.hosted_input()?;
        trial.run_file().publish_after_promotion()?;
        assert!(delivery.hosted_input().is_err());
        assert_eq!(std::fs::read(draft)?, ordinary.as_bytes());

        let prior = local()?.bind(&|| true)?;
        let mut hosted = prepare(&plan, true)?.bind_switch(&prior)?;
        hosted.install_trial(&|| true)?;
        hosted.hosted_input()?;
        std::fs::remove_file(draft)?;
        crate::write_new_private_file(draft, ordinary.as_bytes())?;
        assert!(hosted.run_file().confirm_trial().is_err());
        assert!(hosted.run_file().publish_after_promotion().is_err());
        assert_eq!(std::fs::read(draft)?, ordinary.as_bytes());
        assert_eq!(root.read_dir()?.count(), 0);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the official baseline archive and unprivileged bubblewrap"]
    fn official_isolated_check() -> io::Result<()> {
        use crate::recovery::BundledCheck;
        use sha2::{Digest as _, Sha256};
        use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt as _, sync::Arc};

        let root = tempfile::tempdir()?;
        let live = tempfile::tempdir()?;
        let home = live.path();
        let exe = official(home)?;
        let launch = Arc::new(BundledLaunch::verify(home, &exe, &[], &|| true)?);
        let draft = &launch.paths().rendered;
        fs::write(draft, b"unapplied")?;
        let relative = "rules/local.yaml";
        fs::create_dir(home.join("rules"))?;
        let content = b"payload:\n  - '+.invalid'\n";
        fs::write(home.join(relative), content)?;
        let pins = BTreeMap::from([(relative.to_owned(), Sha256::digest(content).into())]);
        let prepare = |text: &str, deps: &BTreeMap<_, _>| {
            BundledCheck::prepare(
                root.path(),
                Arc::clone(&launch),
                &BundledSource {
                    effective: text,
                    delivered: text.as_bytes(),
                    ..sample()
                },
                deps,
                None,
                &|| true,
            )
        };
        let text = "rule-providers:\n  local: {type: file, behavior: domain, path: rules/local.yaml}\nrules: ['RULE-SET,local,REJECT','MATCH,DIRECT']\n";
        assert!(prepare(text, &BTreeMap::new()).is_err());
        assert!(prepare(
            "proxy-providers: {p: {type: file, path: nodes.yaml}}",
            &pins
        )
        .is_err());
        assert!(prepare("rule-providers: {r: {type: http, path: local.yaml}}", &pins).is_err());
        let checked = prepare(text, &pins)?;
        assert_eq!(checked.delivered(), text.as_bytes());
        assert!(prepare("rules: ['MATCH,missing']\n", &pins).is_err());
        assert!(prepare(text, &BTreeMap::from([(relative.to_owned(), [0; 32])])).is_err());
        assert!(prepare(text, &BTreeMap::from([("../other".to_owned(), [0; 32])])).is_err());
        checked.confirm()?;
        assert!(prepare(text, &pins)?.bind(&|| true).is_err());
        assert_eq!(fs::read(draft)?, b"unapplied");
        fs::remove_file(draft)?;
        trial_publication(draft, text, || prepare(text, &pins)?.bind(&|| true))?;
        retire_pinned(draft, prepare(text, &pins)?.bind(&|| true)?)?;
        let mut delivery = prepare(text, &pins)?.bind(&|| true)?;
        assert!(delivery.installed().is_err());
        assert!(delivery.install(&|| false).is_err());
        assert!(!draft.exists());
        fs::write(draft, b"newer")?;
        assert!(delivery.install(&|| true).is_err());
        assert_eq!(fs::read(draft)?, b"newer");
        fs::remove_file(draft)?;
        delivery.install(&|| true)?;
        assert!(Arc::ptr_eq(delivery.installed()?, &launch));
        verify_closed_file(&delivery, home)?;
        assert_eq!(fs::read(draft)?, text.as_bytes());
        let mut reused = prepare(text, &pins)?.bind(&|| true)?;
        reused.install(&|| true)?;
        delivery.confirm()?;
        fs::rename(draft, home.join("previous"))?;
        crate::write_new_private_file(draft, text.as_bytes())?;
        assert!(reused.installed().is_err());
        assert!(delivery.confirm().is_err());
        fs::set_permissions(draft, fs::Permissions::from_mode(0o644))?;
        assert!(prepare(text, &pins)?.bind(&|| true).is_err());
        fs::remove_file(draft)?;
        fs::write(draft, b"unapplied")?;
        fs::rename(home.join(relative), home.join("old"))?;
        fs::write(home.join(relative), content)?;
        assert!(checked.confirm().is_err());
        fs::remove_file(home.join(relative))?;
        assert!(prepare(text, &pins).is_err());
        assert_eq!(fs::read(draft)?, b"unapplied");
        assert_eq!(fs::read_dir(root.path())?.count(), 0);
        assert!(!home.join("cache.db").exists());
        Ok(())
    }
}
