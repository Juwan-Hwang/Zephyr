//! Best-effort version labels. This file can never select an executable, prove
//! installation, authorize a build or replace a candidate's integrity checks.
use crate::core_manager::core::secure_io::write_file_secure_atomic;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Read as _,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};
use zephyr_kernel::{KernelKind, KernelVersion};

static WRITER: Mutex<()> = Mutex::new(());
const LIMIT: u64 = 64 * 1024;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Stamp {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
}

impl Stamp {
    pub(super) fn read(executable: &Path) -> Option<Self> {
        let meta = executable.symlink_metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            path: executable.to_owned(),
            size: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Label {
    stamp: Stamp,
    version: String,
}

type Labels = BTreeMap<KernelKind, Label>;

fn load(root: &Path) -> Option<Labels> {
    let path = root.join("installed.json");
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn valid_label(version: &str) -> bool {
    version.len() <= 128 && version.trim() == version && KernelVersion::parse_token(version).is_ok()
}

fn save(root: &Path, kind: KernelKind, stamp: Stamp, version: &str) {
    if !valid_label(version)
        || fs::create_dir_all(root).is_err()
        || !root.symlink_metadata().is_ok_and(|meta| meta.is_dir())
    {
        return;
    }
    let Ok(_guard) = WRITER.lock() else { return };
    if Stamp::read(&stamp.path).as_ref() != Some(&stamp) {
        return;
    }
    let mut labels = load(root).unwrap_or_default();
    if labels
        .get(&kind)
        .is_some_and(|old| old.stamp == stamp && old.version == version)
    {
        return;
    }
    labels.insert(
        kind,
        Label {
            stamp,
            version: version.to_owned(),
        },
    );
    write_labels(root, &labels);
}

pub(super) fn forget(root: &Path, kind: KernelKind) {
    let Ok(_guard) = WRITER.lock() else { return };
    let Some(mut labels) = load(root) else { return };
    if labels.remove(&kind).is_some() {
        write_labels(root, &labels);
    }
}

fn write_labels(root: &Path, labels: &Labels) {
    if let Ok(text) = serde_json::to_string(labels) {
        if text.len() as u64 <= LIMIT {
            let _ = write_file_secure_atomic(&root.join("installed.json"), &text);
        }
    }
}

/// Record a just-probed build while the installer still holds its lease.
pub(super) fn record(root: &Path, build: &zephyr_kernel_install::VerifiedBuild) {
    if let Some(stamp) = Stamp::read(&build.executable()) {
        save(
            root,
            build.identity().kind,
            stamp,
            &build.identity().version.raw,
        );
    }
}

/// Read file metadata only from the trusted path supplied by the caller. A
/// changed file during a probe must not be credited with the prior version.
pub(crate) fn display_or_probe(
    root: &Path,
    kind: KernelKind,
    executable: &Path,
    probe: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    let Some(stamp) = Stamp::read(executable) else {
        return probe();
    };
    if let Some(hit) = load(root).and_then(|mut labels| labels.remove(&kind)) {
        if stamp == hit.stamp && valid_label(&hit.version) {
            return Ok(hit.version);
        }
    }
    let version = probe()?;
    save(root, kind, stamp, &version);
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, error::Error, time::Duration};

    #[test]
    fn hit_avoids_spawn_and_every_stamp_field_matters() -> Result<(), Box<dyn Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("kernels");
        let exe = temp.path().join("demo");
        let other = temp.path().join("other");
        fs::write(&exe, "abc")?;
        let probes = Cell::new(0);
        let check = |kind, path: &Path| {
            display_or_probe(&root, kind, path, || {
                probes.set(probes.get() + 1);
                Ok("v1.2.3".to_owned())
            })
        };
        let first = KernelKind::Mihomo;
        assert_eq!(check(first, &exe)?, "v1.2.3");
        check(first, &exe)?;
        assert_eq!(probes.get(), 1);
        let changed = fs::metadata(&exe)?.modified()? + Duration::from_secs(10);
        File::options()
            .write(true)
            .open(&exe)?
            .set_modified(changed)?;
        check(first, &exe)?;
        fs::write(&exe, "abcd")?;
        File::options()
            .write(true)
            .open(&exe)?
            .set_modified(changed)?;
        check(first, &exe)?;
        fs::rename(&exe, &other)?;
        check(first, &other)?;
        check(KernelKind::SingBox, &other)?;
        check(first, &other)?;
        assert_eq!(probes.get(), 5);
        Ok(())
    }

    #[test]
    fn repeated_record_does_not_rewrite_the_same_label() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("kernel");
        fs::write(&exe, b"fixture")?;
        let record = || -> Result<(), Box<dyn Error>> {
            save(
                dir.path(),
                KernelKind::SingBox,
                Stamp::read(&exe).ok_or("stamp")?,
                "v1.2.3",
            );
            Ok(())
        };
        record()?;
        let cache = dir.path().join("installed.json");
        let sentinel = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        File::options()
            .write(true)
            .open(&cache)?
            .set_modified(sentinel)?;
        record()?;
        assert_eq!(fs::metadata(&cache)?.modified()?, sentinel);
        Ok(())
    }

    #[test]
    fn cache_damage_and_replaced_binary_never_suppress_the_next_probe() -> Result<(), Box<dyn Error>>
    {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let exe = root.join("demo");
        fs::write(&exe, "abc")?;
        let cache = root.join("installed.json");
        fs::write(&cache, "not json")?;
        let kind = KernelKind::Mihomo;
        display_or_probe(root, kind, &exe, || {
            fs::write(&exe, "different").map_err(|error| error.to_string())?;
            Ok("v1.2.3".to_owned())
        })?;
        assert_eq!(fs::read_to_string(&cache)?, "not json");
        assert_eq!(
            display_or_probe(root, kind, &exe, || Ok("v2.3.4".to_owned()))?,
            "v2.3.4"
        );
        let corrupt = fs::read_to_string(&cache)?.replace("v2.3.4", "untrusted text");
        fs::write(cache, corrupt)?;
        assert!(display_or_probe(root, kind, &exe, || Err("probe failed".to_owned())).is_err());
        Ok(())
    }
}
