//! Exercise the publication path with offline release metadata and archives.
use super::*;
use sha2::{Digest as _, Sha256};
use std::{fs, io::Write as _, path::Path};
use zephyr_kernel::extension::LatestRelease;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

pub(crate) fn publish(
    store: &Installations,
    root: &Path,
    kind: KernelKind,
    release: &LatestRelease,
    tag: &str,
    bytes: &[u8],
) -> TestResult<BuildReceipt> {
    let latest = release.plan(kind, tag)?;
    assert_ne!(latest.artifact().url, pinned_plan(kind)?.url);
    let worker = {
        let mut state = store.0.lock().map_err(|_poison| "busy")?;
        state.update_target.insert(kind, tag.into());
        state.jobs.subscribe(kind, 1).ok_or("worker")?
    };
    assert!(store.advance(worker, Progress::Downloading(0)));
    assert!(store.advance(worker, Progress::Verifying));
    let probed = StagedBuild::latest(root, &latest, bytes)
        .map_err(Failure::code)?
        .install_if(&|| store.active(worker), || {
            store.advance(worker, Progress::Publishing)
        })?;
    let receipt = probed.build.receipt();
    let evidence = store.record(worker, root, probed).map_err(Failure::code)?;
    assert!(store.advance(worker, Progress::Installed(evidence)));
    Ok(receipt)
}

const KIND: KernelKind = KernelKind::Xray;
const TAG: &str = "v26.12.23";

fn fixture(root: &Path, data: &[u8]) -> TestResult<BuildReceipt> {
    let pin = pinned_plan(KIND)?;
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    };
    let program = format!("#!/bin/sh\necho 'Xray 26.12.23 test (go1.27 linux/{arch})'\n");
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for file in pin.files.keys() {
        zip.start_file(file.as_str(), zip::write::SimpleFileOptions::default())?;
        zip.write_all(match file.as_str() {
            "xray" => program.as_bytes(),
            "geoip.dat" => data,
            _ => b"fixture",
        })?;
    }
    let bytes = zip.finish()?.into_inner();
    let release = serde_json::from_value(serde_json::json!({
        "tag_name": TAG, "draft": false, "prerelease": false,
        "assets": [{"name": pin.url.path().rsplit('/').next(), "size": bytes.len(),
            "digest": format!("sha256:{}", hex::encode(Sha256::digest(&bytes)))}]
    }))?;
    publish(&Installations::default(), root, KIND, &release, TAG, &bytes)
}

#[tokio::test]
async fn retiring_one_archive_rechecks_the_other_under_the_same_tag() -> TestResult<()> {
    for corrupt in [false, true] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let a = fixture(root, b"first")?;
        let b = fixture(root, b"second")?;
        let store = Installations::default();
        let inspect = || store.inspect_extension(KIND, root.to_owned());
        assert_eq!(inspect().await?, None);
        {
            let state = store.0.lock().unwrap();
            assert_eq!(state.pending_updates(KIND).unwrap().len(), 2);
            assert!(state.updates.is_empty());
            drop(state);
        }
        remove_build(
            &store,
            root,
            KIND,
            Some(TAG.into()),
            Some(a.archive_sha256()),
            Some(false),
        )?;
        let build = b.lookup(root).map_err(Failure::code)?.ok_or("missing")?;
        assert_eq!(build.receipt(), b);
        if corrupt {
            fs::write(build.executable().with_file_name("geoip.dat"), b"changed")?;
        }
        drop(build);
        assert_eq!(inspect().await?, None);
        let state = store.0.lock().unwrap();
        let installed = state.installed_update(KIND, TAG, b.archive_sha256());
        assert!(state.pending_updates(KIND).unwrap().is_empty());
        let present = state.present.get(&(KIND, Some(TAG.into()))).copied();
        drop(state);
        assert_eq!(installed, (!corrupt).then_some(b));
        let expected = if corrupt {
            Err(Failure::Corrupt)
        } else {
            Ok(true)
        };
        assert_eq!(present, Some(expected));
    }
    Ok(())
}
