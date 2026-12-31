//! Update receipts are independent of the session writer. Only a verified
//! installation can publish one; inventory and IPC never supply file pins.
use super::{invalid, open_private, snapshot, write_new_private_file, LIMIT};
use crate::{pinned_identity, pinned_plan, BuildReceipt, Sha256Hex, VerifiedBuild};
#[cfg(unix)]
use std::fs;
use std::{
    collections::BTreeMap,
    io::{self, Read as _},
    path::Path,
};
use zephyr_kernel::{
    compat::{renderer_supports, Compatibility},
    BuildIdentity, KernelKind, KernelVersion,
};

const DIRECTORY: &str = ".receipts";

fn name(kind: KernelKind, digest: &Sha256Hex) -> String {
    format!("update.v1-{}-{}", kind.id(), digest.as_str())
}

fn with_directory<T>(home: &Path, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    #[cfg(unix)]
    let root = &crate::private::private_directory(home, DIRECTORY)?;
    #[cfg(windows)]
    let directory = crate::windows::PrivateDirectory::persistent(home, DIRECTORY)?;
    #[cfg(windows)]
    let root = directory.path();
    f(root)
}

impl VerifiedBuild {
    /// Persist the archive-derived pins, never paths, launch arguments or
    /// display-cache metadata. A crash cannot publish a partial receipt.
    pub fn remember_update(&self, key: &[u8; 32]) -> io::Result<()> {
        let slot = name(self.plan.kind, &self.plan.expected_sha256);
        let pins: BTreeMap<_, _> = self
            .plan
            .files
            .iter()
            .map(|(file, hash)| (file, hash.as_str()))
            .collect();
        let bytes = serde_json::to_vec(&(self.identity(), self.plan.size, pins))?;
        let sealed = snapshot::encrypt(key, &slot, bytes)?;
        if sealed.len() as u64 > LIMIT {
            return Err(invalid());
        }
        with_directory(&self.root, |root| {
            let staging = crate::private_workspace(root, "pending-")?;
            let temp = staging.path().join("receipt");
            write_new_private_file(&temp, &sealed)?;
            let target = root.join(slot);
            #[cfg(unix)]
            {
                fs::rename(temp, target)?;
                crate::lease::sync_dir(root)?;
            }
            #[cfg(windows)]
            crate::windows::replace_synced(&temp, &target)?;
            Ok(())
        })
    }
}

impl BuildReceipt {
    /// The snapshot names a build, but cannot supply pins. Only the exact
    /// manifest identity can be resolved without an authenticated receipt.
    pub fn for_identity(
        home: &Path,
        key: &[u8; 32],
        expected: &BuildIdentity,
    ) -> io::Result<Option<Self>> {
        let pin = pinned_plan(expected.kind).map_err(|_manifest| invalid())?;
        if pinned_identity(&pin)? == *expected {
            return Ok(None);
        }
        let receipt = Self::restore_update(
            home,
            key,
            expected.kind,
            &expected.version.raw,
            &expected.archive_sha256,
        )?;
        if pinned_identity(&receipt.0)? != *expected {
            return Err(invalid());
        }
        Ok(Some(receipt))
    }

    /// Restore only an authenticated update for the exact host and archive.
    /// Always use `lookup` or `VerifiedBuild::reopen` before execution.
    pub fn restore_update(
        home: &Path,
        key: &[u8; 32],
        kind: KernelKind,
        tag: &str,
        archive: &str,
    ) -> io::Result<Self> {
        let mut plan = pinned_plan(kind).map_err(|_manifest| invalid())?;
        let version = KernelVersion::parse_token(tag).map_err(|_tag| invalid())?;
        let digest = Sha256Hex::try_from(archive.to_owned()).map_err(|_digest| invalid())?;
        if tag != format!("v{}", version.version)
            || !version.version.pre.is_empty()
            || !version.version.build.is_empty()
            || !version.cmp_precedence(&plan.version).is_gt()
            || renderer_supports(kind, &version) != Compatibility::Supported
            || archive != digest.as_str()
            || digest == plan.expected_sha256
        {
            return Err(invalid());
        }
        let slot = name(kind, &digest);
        let mut sealed = Vec::new();
        with_directory(home, |root| {
            open_private(&root.join(&slot))?
                .take(LIMIT + 1)
                .read_to_end(&mut sealed)
        })?;
        if sealed.len() as u64 > LIMIT {
            return Err(invalid());
        }
        let bytes = snapshot::decrypt(key, &slot, sealed)?;
        let (identity, size, pins): (BuildIdentity, u64, BTreeMap<String, Sha256Hex>) =
            serde_json::from_slice(&bytes).map_err(|_json| invalid())?;
        // Require the current manifest's complete set of local basenames.
        // No archive member or local path from storage is resolved here.
        if !pins.keys().eq(plan.files.keys()) {
            return Err(invalid());
        }
        plan.version = version;
        plan.size = size;
        plan.expected_sha256 = digest;
        plan.files = pins;
        if pinned_identity(&plan)? != identity {
            return Err(invalid());
        }
        Ok(Self(plan))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{tests::fixture, StagedBuild};

    #[test]
    fn update_receipt_requires_authentication_and_complete_build(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let kind = KernelKind::SingBox;
        let tag = "v1.14.11";
        let (mut plan, archive) = fixture(b"companion", false)?;
        plan.version = KernelVersion::parse_token(tag)?;
        let digest = plan.expected_sha256.as_str().to_owned();
        let dir = StagedBuild::extract(home, plan.clone(), &archive)?.publish()?;
        let key = [42; 32];
        let restore = |key, tag| BuildReceipt::restore_update(home, key, kind, tag, &digest);
        assert!(restore(&key, tag).is_err());
        let original = VerifiedBuild::open_plan(home, plan.clone())?;
        original.remember_update(&key)?;
        // The test fixture's extra member isn't in the manifest.
        assert!(restore(&key, tag).is_err());
        drop(original);
        fs::rename(dir.join("lib.so"), dir.join("libcronet.so"))?;
        let pin = plan.files.remove("lib.so").ok_or("library")?;
        plan.files.insert("libcronet.so".into(), pin);
        let build = VerifiedBuild::open_plan(home, plan)?;
        let expected = build.identity().clone();
        let installed = build.receipt();
        build.remember_update(&key)?;
        drop(build);
        assert!(restore(&[0; 32], tag).is_err());
        assert!(restore(&key, "v1.14.12").is_err());
        assert!(restore(&key, "v1.15.0").is_err());
        let receipt = restore(&key, tag)?;
        assert_ne!(installed.0.member, receipt.0.member);
        assert_eq!(installed, receipt);
        let mut resized = installed.clone();
        resized.0.size += 1;
        assert_ne!(resized, receipt);
        let mut changed = installed;
        changed
            .0
            .files
            .insert("libcronet.so".into(), "0".repeat(64).try_into()?);
        assert_ne!(changed, receipt);
        let resolve = |id| BuildReceipt::for_identity(home, &key, id);
        let pin = pinned_identity(&pinned_plan(kind)?)?;
        assert!(resolve(&pin)?.is_none());
        assert_eq!(resolve(&expected)?.as_ref(), Some(&receipt));
        let mut mismatch = expected.clone();
        mismatch.executable_sha256 = "0".repeat(64);
        assert!(resolve(&mismatch).is_err());
        drop(VerifiedBuild::reopen(home, &expected, Some(&receipt))?);
        fs::write(dir.join("libcronet.so"), b"replaced")?;
        assert!(receipt.lookup(home).is_err());
        let file = home
            .join(DIRECTORY)
            .join(name(kind, &digest.clone().try_into()?));
        let mut bytes = fs::read(&file)?;
        *bytes.first_mut().ok_or("empty receipt")? ^= 1;
        fs::write(file, bytes)?;
        assert!(restore(&key, tag).is_err());
        assert!(resolve(&expected).is_err());
        Ok(())
    }
}
