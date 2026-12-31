use super::*;
use flate2::{write::GzEncoder, Compression};
use std::error::Error;
use zephyr_kernel::extension::pinned_plan_for;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

pub(super) fn fixture(library: &[u8], duplicate: bool) -> TestResult<(InstallPlan, Vec<u8>)> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (member, data) in [
        ("pkg/core", &b"test kernel"[..]),
        ("pkg/license", b"ignored"),
        ("pkg/lib.so", library),
        ("pkg/core", if duplicate { b"second" } else { &[][..] }),
    ] {
        if !data.is_empty() {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o777);
            header.set_cksum();
            tar.append_data(&mut header, member, data)?;
        }
    }
    let bytes = tar.into_inner()?.finish()?;
    let mut plan = pinned_plan_for(KernelKind::SingBox, "linux", "aarch64")?;
    plan.member = Some("pkg/core".to_owned());
    plan.companions = vec!["pkg/lib.so".to_owned()];
    plan.files = BTreeMap::from([
        (
            "sing-box".to_owned(),
            hex::encode(Sha256::digest(b"test kernel")).try_into()?,
        ),
        (
            "lib.so".to_owned(),
            hex::encode(Sha256::digest(library)).try_into()?,
        ),
    ]);
    plan.size = bytes.len() as u64;
    plan.expected_sha256 = hex::encode(Sha256::digest(&bytes)).try_into()?;
    Ok((plan, bytes))
}

#[test]
fn publishes_complete_sets_and_preserves_previous_library() -> TestResult {
    let root = tempfile::tempdir()?;
    let (plan, bytes) = fixture(b"first", false)?;
    let stage = || StagedBuild::extract(root.path(), plan.clone(), &bytes);
    let first = stage()?.publish()?;
    assert_eq!(fs::read(first.join("sing-box"))?, b"test kernel");
    assert_eq!(fs::read(first.join("lib.so"))?, b"first");
    assert_eq!(fs::read_dir(&first)?.count(), 2);
    assert_eq!(stage()?.publish()?, first);
    let (other, second) = fixture(b"next", false)?;
    let next = StagedBuild::extract(root.path(), other.clone(), &second)?.publish()?;
    let original = VerifiedBuild::open_plan(root.path(), plan.clone())?;
    let replacement = VerifiedBuild::open_plan(root.path(), other)?;
    assert_eq!(
        original.identity().executable_sha256,
        replacement.identity().executable_sha256
    );
    assert_ne!(original.identity(), replacement.identity());
    let validation = zephyr_kernel::ProfileValidation {
        build: original.identity().clone(),
        profile_id: "local".to_owned(),
        source_sha256: "b".repeat(64),
        rendered_sha256: "c".repeat(64),
        dependencies_sha256: "f".repeat(64),
        validated_at_unix_ms: 42,
    };
    assert!(validation.matches_delivery(
        original.identity(),
        "local",
        &validation.source_sha256,
        &validation.rendered_sha256,
        &validation.dependencies_sha256
    ));
    assert!(!validation.matches_delivery(
        replacement.identity(),
        "local",
        &validation.source_sha256,
        &validation.rendered_sha256,
        &validation.dependencies_sha256
    ));
    assert_ne!(first, next);
    assert_eq!(fs::read(first.join("lib.so"))?, b"first");
    assert_eq!(fs::read(next.join("lib.so"))?, b"next");
    fs::write(first.join("lib.so"), b"wrong")?;
    assert!(stage()?.publish().is_err());
    assert_eq!(fs::read(first.join("lib.so"))?, b"wrong");
    Ok(())
}

#[test]
fn wrong_digest_and_unwritable_staging_have_distinct_repair_paths() -> TestResult {
    use transfer::Failure;
    let root = tempfile::tempdir()?;
    let (plan, mut bytes) = fixture(b"first", false)?;
    let home = root.path().join(plan.kind.id());
    fs::create_dir(&home)?;
    fs::write(home.join(".staging"), b"occupied")?;
    let classify = |input: &[u8]| {
        StagedBuild::extract(root.path(), plan.clone(), input)
            .err()
            .map(stage_failure)
    };
    assert_eq!(classify(&bytes), Some(Failure::Store));
    *bytes.first_mut().ok_or("empty archive")? ^= 1;
    assert_eq!(classify(&bytes), Some(Failure::Integrity));
    assert!(!home.join("versions").exists());
    Ok(())
}

#[test]
fn rejects_unpinned_incomplete_or_duplicate_files_without_leaving_candidates() -> TestResult {
    let root = tempfile::tempdir()?;
    let (plan, mut bytes) = fixture(b"first", false)?;
    bytes.reverse();
    assert!(StagedBuild::extract(root.path(), plan, &bytes).is_err());
    assert_eq!(fs::read_dir(root.path())?.count(), 0);
    for (spec, archive) in [fixture(b"", false)?, fixture(b"first", true)?] {
        assert!(StagedBuild::extract(root.path(), spec, &archive).is_err());
    }
    assert_eq!(
        fs::read_dir(root.path().join("sing-box/.staging"))?.count(),
        0
    );
    Ok(())
}

#[test]
fn rejects_changes_between_staging_and_publication() -> TestResult {
    let root = tempfile::tempdir()?;
    let (plan, bytes) = fixture(b"first", false)?;
    let candidate = StagedBuild::extract(root.path(), plan, &bytes)?;
    let exe = candidate.executable();
    fs::write(&exe, b"altered")?;
    assert!(candidate.publish().is_err());
    assert!(!exe.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_store_and_insecure_modes() -> TestResult {
    use std::os::unix::fs::{symlink, PermissionsExt as _};
    let root = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let (plan, bytes) = fixture(b"first", false)?;
    let stage = || StagedBuild::extract(root.path(), plan.clone(), &bytes);
    symlink(outside.path(), root.path().join("sing-box"))?;
    assert!(stage().is_err());
    assert_eq!(fs::read_dir(outside.path())?.count(), 0);
    fs::remove_file(root.path().join("sing-box"))?;
    let candidate = stage()?;
    fs::set_permissions(candidate.executable(), fs::Permissions::from_mode(0o777))?;
    assert!(candidate.publish().is_err());
    Ok(())
}

#[test]
#[ignore = "requires ZEPHYR_RELEASE_DIR containing official pinned archives"]
fn official_archive_staging() -> TestResult {
    let releases = PathBuf::from(std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?);
    let root = tempfile::tempdir()?;
    for os in ["linux", "darwin", "windows"] {
        for arch in ["x86_64", "aarch64"] {
            let plan = pinned_plan_for(KernelKind::SingBox, os, arch)?;
            let name = plan.url.path().rsplit('/').next().ok_or("no filename")?;
            let bytes = fs::read(releases.join(name))?;
            let candidate = StagedBuild::extract(root.path(), plan, &bytes)?;
            assert!(candidate.publish()?.is_dir());
        }
    }
    Ok(())
}

#[test]
fn reopening_trusts_embedded_file_pins_only() -> TestResult {
    let root = tempfile::tempdir()?;
    let (plan, bytes) = fixture(b"first", false)?;
    let dir = StagedBuild::extract(root.path(), plan.clone(), &bytes)?.publish()?;
    let reopen = || VerifiedBuild::open_plan(root.path(), plan.clone());
    let checked = reopen()?;
    assert_eq!(checked.executable(), dir.join("sing-box"));
    fs::write(dir.join("lib.so"), b"other")?;
    assert!(reopen().is_err());
    assert!(checked.verify().is_err());
    fs::write(dir.join("lib.so"), b"first")?;
    fs::write(checked.executable(), b"fake kernel")?;
    assert!(reopen().is_err());
    Ok(())
}

#[test]
fn archive_hash_cannot_override_a_conflicting_file_pin() -> TestResult {
    let root = tempfile::tempdir()?;
    let (mut plan, bytes) = fixture(b"first", false)?;
    plan.files
        .insert("lib.so".to_owned(), "0".repeat(64).try_into()?);
    assert!(StagedBuild::extract(root.path(), plan, &bytes).is_err());
    Ok(())
}

#[test]
fn latest_member_pins_come_from_verified_bytes_and_follow_the_lease() -> TestResult {
    let root = tempfile::tempdir()?;
    let (mut plan, bytes) = fixture(b"first", false)?;
    let expected = std::mem::take(&mut plan.files);
    let stage =
        |archive: &[u8]| StagedBuild::extract_archive(root.path(), plan.clone(), archive, true);
    let mut flipped = bytes.clone();
    *flipped.last_mut().ok_or("empty fixture")? ^= 1;
    assert!(stage(&flipped).is_err());
    assert!(StagedBuild::extract(root.path(), plan.clone(), &bytes).is_err());
    let candidate = stage(&bytes)?;
    assert_eq!(candidate.plan.files, expected);
    fs::write(candidate.dir.path().join("lib.so"), b"after")?;
    assert!(candidate.publish().is_err());
    let candidate = stage(&bytes)?;
    let checked = candidate.plan.clone();
    let dir = candidate.publish()?;
    let receipt = VerifiedBuild::open_plan(root.path(), checked)?.receipt();
    assert_eq!(receipt.archive_sha256(), plan.expected_sha256.as_str());
    let running = receipt
        .lookup(root.path())
        .map_err(transfer::Failure::code)?
        .ok_or("missing build")?;
    assert_eq!(
        receipt.uninstall(root.path()).err().map(|err| err.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    let exact = running.identity().clone();
    assert!(VerifiedBuild::reopen(root.path(), &exact, Some(&receipt)).is_ok());
    assert!(VerifiedBuild::reopen(root.path(), &exact, None).is_err());
    let mut different = exact.clone();
    different.archive_sha256 = "0".repeat(64);
    assert!(VerifiedBuild::reopen(root.path(), &different, Some(&receipt)).is_err());
    drop(running);
    fs::write(dir.join("lib.so"), b"after")?;
    assert!(VerifiedBuild::reopen(root.path(), &exact, Some(&receipt)).is_err());
    assert!(matches!(
        receipt.lookup(root.path()),
        Err(transfer::Failure::Corrupt)
    ));
    receipt.uninstall(root.path())?.cleanup()?;
    assert!(matches!(receipt.lookup(root.path()), Ok(None)));
    Ok(())
}
