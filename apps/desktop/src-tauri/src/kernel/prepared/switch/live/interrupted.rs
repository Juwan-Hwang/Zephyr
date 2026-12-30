//! Reopen a real journal from another session on both sides of the profile
//! write. Use different loopback receivers to verify the recovered route.
use super::{selector_source, startup, stop_extension, unstarted, TestResult};
use crate::{
    core_manager::{
        core::{core_process, crypto, session::Mode},
        resolve_app_paths, CoreState,
    },
    kernel::{
        prepared::cold::host_revision,
        providers::recovery::{Binding, ProfileEdit},
        state::{AcceptedText, ProfileSource, RunRef},
        supervisor::{
            bundled,
            routed::{tests::delivered, Candidate},
        },
    },
    Settings, SettingsState,
};
use sha2::{Digest as _, Sha256};
use std::{fs, io, os::unix::fs::MetadataExt as _, path::Path, sync::Arc, time::Duration};
use tauri::{AppHandle, Manager as _};
use tokio::net::TcpListener;
use zephyr_kernel::{
    recovery::{Change, Journal, Run, Snapshot, Stage},
    xray::render::profile_input,
    KernelKind,
};
use zephyr_kernel_install::{
    recovery::{BundledLaunch, SealedSnapshot, Store},
    VerifiedBuild,
};

const A: &str = "test.yaml";
const B: &str = "next.yaml";
const C: &str = "other.yaml";
const KIND: KernelKind = KernelKind::Xray;
const MARKER: &str = "zephyr-interrupted-trial-fixture-";

#[allow(
    clippy::filetype_is_file,
    reason = "scan regular files only; never follow symlinks or open a FIFO"
)]
fn assert_no_named_config(home: &Path) -> TestResult {
    for entry in fs::read_dir(home)? {
        let item = entry?;
        if item.file_type()?.is_file() && item.file_name() != core_process::core_binary_name() {
            let bytes = fs::read(item.path())?;
            assert!(!bytes
                .windows(MARKER.len())
                .any(|part| part == MARKER.as_bytes()));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    BeforeWrite,
    AfterWrite,
    Observing,
    Publishing,
    Draft,
    Reversed,
    Changed,
}

impl Boundary {
    const fn persisted(self) -> &'static str {
        match self {
            Self::BeforeWrite | Self::Reversed => A,
            Self::AfterWrite | Self::Observing | Self::Publishing | Self::Draft => B,
            Self::Changed => C,
        }
    }
}

pub(super) fn seal(
    home: &Path,
    name: &str,
    source: &str,
    settings: &Settings,
    activation: Option<ProfileEdit>,
    snapshot: Snapshot,
) -> io::Result<SealedSnapshot> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let (text, mixed, choices) = profile_input(source, None, None).ok_or_else(invalid)?;
    let candidate = Candidate::prepare(
        VerifiedBuild::open(home, KIND)?,
        &text,
        mixed,
        &choices,
        &|| true,
    )
    .map_err(|failure| io::Error::other(format!("preflight {failure:?}")))?;
    let binding = Binding {
        elevated: false,
        profile: name.to_owned(),
        build: Box::new(candidate.receipt().identity().clone()),
        scope: candidate.document().source_revision(),
        source_revision: Sha256::digest(source.as_bytes()).into(),
        host_revision: Some(host_revision(settings, name, None, KIND).ok_or_else(invalid)?),
        preference: None,
        activation,
        device: None,
        selection_revision: None,
        intent_revision: snapshot.run.instance,
    };
    candidate.seal(
        source.as_bytes(),
        &binding,
        &crypto::kernel_snapshot_key().ok_or_else(invalid)?,
        snapshot.id,
    )
}

fn seal_bundled(
    app: &AppHandle,
    source: &str,
    settings: &Settings,
    edit: ProfileEdit,
    snapshot: Snapshot,
) -> Result<(bundled::Fallback, SealedSnapshot), Box<dyn std::error::Error>> {
    let paths = resolve_app_paths(app)?;
    let exe = paths.core_dir.join(core_process::core_binary_name());
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    fs::copy(Path::new(&releases).join("mihomo"), &exe)?;
    let kind = KernelKind::Mihomo;
    fs::write(
        paths.profiles_dir.join("metadata.json"),
        serde_json::to_vec(&serde_json::json!({"configs": {(B): {"kernel": kind}}}))?,
    )?;
    let host = host_revision(settings, B, Some(kind), kind).ok_or("target host")?;
    let launch = Arc::new(BundledLaunch::verify(&paths.core_dir, &exe, &[], &|| true)?);
    let controller_port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let secret = format!("{MARKER}{}", uuid::Uuid::new_v4());
    let mut text = AcceptedText::new(format!(
        "{source}external-controller: 127.0.0.1:{controller_port}\nsecret: {secret}\n"
    ));
    text.profile = Some(Arc::new(ProfileSource {
        name: B.to_owned(),
        original: source.to_owned(),
    }));
    let activation = Binding {
        elevated: false,
        profile: B.to_owned(),
        build: Box::new(launch.identity().clone()),
        scope: Sha256::digest(text.delivered().as_bytes()).into(),
        source_revision: Sha256::digest(source.as_bytes()).into(),
        host_revision: Some(host),
        preference: None,
        activation: Some(edit),
        device: None,
        selection_revision: None,
        intent_revision: snapshot.run.instance,
    };
    let input = bundled::TargetInput {
        root: paths.app_data_dir.join("kernels"),
        launch,
        snapshot,
        host,
        proxy: core_process::extract_configured_proxy_endpoint(text.delivered()).ok_or("proxy")?,
        text: Arc::new(text),
        dependencies: std::collections::BTreeMap::new(),
        secret,
        controller_port,
        remembered: None,
        activation,
        speed: None,
    };
    let key = crypto::kernel_snapshot_key().ok_or("snapshot key")?;
    let target = bundled::prepare_target(input, &|| true)?;
    assert!(target.seal(&key, [0; 16]).is_err());
    let sealed = target.seal(&key, snapshot.id)?;
    Ok((target, sealed))
}

fn write_journal(
    host: &AppHandle,
    boundary: Boundary,
    bundled: bool,
    first: &str,
    second: &str,
) -> TestResult {
    let paths = resolve_app_paths(host)?;
    let home = paths.app_data_dir.join("kernels");
    for (name, text) in [(A, first), (B, second), (C, first)] {
        fs::write(paths.profiles_dir.join(name), text)?;
    }
    let mut previous = RunRef::new(1, 0).durable()?;
    previous.session[0] ^= 1;
    let base = Snapshot {
        id: [1; 16],
        run: previous,
    };
    let target = Snapshot {
        id: [2; 16],
        run: Run {
            instance: 3,
            ..previous
        },
    };
    let change = Change {
        operation: 7,
        target,
    };
    let mut settings = host.state::<SettingsState>().0.lock().unwrap().clone();
    settings.kernel.kind = KIND;
    let old = seal(&home, A, first, &settings, None, base)?;
    let edit = ProfileEdit {
        previous: A.to_owned(),
        previous_host: host_revision(&settings, A, None, KIND).ok_or("source host")?,
    };
    settings.last_config = Some(B.to_owned());
    let (trial, new) = if bundled {
        let (trial, sealed) = seal_bundled(host, second, &settings, edit, target)?;
        (Some(trial), sealed)
    } else {
        (None, seal(&home, B, second, &settings, Some(edit), target)?)
    };
    let mut writer = Store::acquire(&home)?;
    let pending = writer.reserve(&Journal::default(), change, Some(base), &[old, new])?;
    let applying = writer.apply_reserved(&pending, change, Some(base))?;
    if let Some(candidate) = trial {
        let key = crypto::kernel_snapshot_key().ok_or("snapshot key")?;
        let mut standby = candidate.bind(&writer, &key, &|| true)?;
        standby.stage_interrupted_trial()?;
        assert_no_named_config(&paths.core_dir)?;
        assert!(!paths.core_dir.join("run_config.yaml").try_exists()?);
    }
    if matches!(boundary, Boundary::Publishing | Boundary::Draft) {
        let observing = writer.update(&applying, |j| j.verified(change))?;
        let now = std::time::Instant::now();
        let mut window = zephyr_kernel::recovery::Observation::new(change, now);
        window.sample(change, now + Duration::from_secs(10), true)?;
        writer.update(&observing, |j| j.promote_ordinary(&window, target))?;
        if boundary == Boundary::Draft {
            fs::write(paths.core_dir.join("run_config.yaml"), b"other draft")?;
        }
    } else if matches!(boundary, Boundary::Observing | Boundary::Reversed) {
        let observing = writer.update(&applying, |j| j.verified(change))?;
        if boundary == Boundary::Reversed {
            let retired = Run {
                instance: 5,
                ..previous
            };
            writer.update(&observing, |j| j.restore(change, retired, false))?;
        }
    }
    drop(writer);
    settings.last_config = Some(boundary.persisted().to_owned());
    crate::persist_settings(host, &settings)?;
    *host.state::<SettingsState>().0.lock().unwrap() = settings;
    Ok(())
}

fn verify_policy(host: &AppHandle, home: &Path) -> TestResult {
    let state = host.state::<CoreState>();
    let (snapshot, saved, policy) = {
        let core = state.0.lock().unwrap();
        let session = core.extension_session().ok_or("missing recovery")?;
        let Mode::Routed {
            access, binding, ..
        } = &session.mode
        else {
            panic!("unexpected recovery protocol")
        };
        let captured = (session.snapshot, binding.clone(), access.clone());
        drop(core);
        captured
    };
    assert_eq!(saved.profile, A);
    assert_eq!(snapshot.id, [1; 16]);
    let journal = Store::acquire(home)?.read()?;
    let active = journal.active().ok_or("missing journal")?;
    assert_eq!(active.stage, Stage::Restored(snapshot.run));
    assert_ne!(snapshot.run.session, active.change.target.run.session);
    assert_eq!(active.current(), Some(snapshot));
    (policy.authorize)(&saved)?;
    let settings = host.state::<SettingsState>();
    settings.0.lock().unwrap().last_config = Some(B.to_owned());
    assert!((policy.authorize)(&saved).is_err());
    settings.0.lock().unwrap().last_config = Some(A.to_owned());
    Ok(())
}

fn check_settings(
    host: &AppHandle,
    boundary: Boundary,
    file: &Path,
    original: &fs::File,
    mut expected: Settings,
) -> TestResult {
    if boundary != Boundary::Changed {
        expected.last_config = Some(A.to_owned());
    }
    assert_eq!(
        original.metadata()?.ino() != file.metadata()?.ino(),
        boundary.persisted() == B
    );
    assert!(fs::read(file)? == serde_json::to_vec(&expected)?);
    assert_eq!(
        host.state::<SettingsState>().0.lock().unwrap().last_config,
        expected.last_config
    );
    Ok(())
}

async fn repair_draft(host: &AppHandle, home: &Path, core_dir: &Path) -> TestResult {
    let path = core_dir.join("run_config.yaml");
    let saved = core_dir.join("saved-draft");
    let draft = b"other draft";
    let stale = core_process::user_stop_count();
    assert!(startup::retry_publication(host, stale).await.is_err());
    core_process::stop_core(host.clone()).await?;
    assert_eq!(fs::read(&path)?, draft);
    core_process::kill_cores_on_exit(host);
    let (_, reopened) = Store::startup(home)?.ok_or("missing journal")?;
    assert_eq!(reopened.resume(), zephyr_kernel::recovery::Resume::Stopped);
    assert_eq!(reopened.active().unwrap().stage, Stage::Publishing);
    assert_eq!(fs::read(&path)?, draft);
    let current = core_process::user_stop_count();
    assert!(startup::retry_publication(host, current).await.is_err());
    fs::rename(&path, &saved)?;
    assert!(startup::retry_publication(host, stale).await.is_err());
    assert!(!path.try_exists()?);
    startup::retry_publication(host, current).await?;
    assert_eq!(fs::read(saved)?, draft);
    assert!(fs::read(path)?
        .windows(MARKER.len())
        .any(|part| part == MARKER.as_bytes()));
    let repaired = Store::acquire(home)?.read()?;
    assert!(repaired.active().is_none());
    assert_eq!(repaired.resume(), zephyr_kernel::recovery::Resume::Stopped);
    assert!(startup::require_ordinary(host).is_err());
    startup::StoppedStart::capture(host, current)?;
    Ok(())
}

async fn check_publication(
    host: &AppHandle,
    home: &Path,
    core_dir: &Path,
    boundary: Boundary,
    result: Result<(), String>,
) -> TestResult {
    let draft = fs::read(core_dir.join("run_config.yaml"))?;
    let journal = Store::acquire(home)?.read()?;
    assert!(host
        .state::<CoreState>()
        .0
        .lock()
        .unwrap()
        .run_ref()
        .is_none());
    if boundary == Boundary::Publishing {
        result?;
        assert!(journal.active().is_none());
        assert!(draft
            .windows(MARKER.len())
            .any(|part| part == MARKER.as_bytes()));
        return Ok(());
    }
    assert_eq!(result.unwrap_err(), "KERNEL_PUBLICATION_BLOCKED");
    assert_eq!(journal.active().unwrap().stage, Stage::Publishing);
    assert_eq!(draft, b"other draft");
    repair_draft(host, home, core_dir).await
}

async fn exercise(host: &AppHandle, boundary: Boundary, bundled: bool) -> TestResult {
    let paths = resolve_app_paths(host)?;
    let home = paths.app_data_dir.join("kernels");
    let file = paths.app_data_dir.join("settings.json");
    let a = TcpListener::bind("127.0.0.1:0").await?;
    let b = TcpListener::bind("127.0.0.1:0").await?;
    let reserved = TcpListener::bind("127.0.0.1:0").await?;
    let port = reserved.local_addr()?.port();
    let first = selector_source(port, a.local_addr()?.port(), b.local_addr()?.port());
    let second = selector_source(port, b.local_addr()?.port(), a.local_addr()?.port());
    let handle = host.clone();
    tokio::task::spawn_blocking(move || {
        write_journal(&handle, boundary, bundled, &first, &second).map_err(|e| e.to_string())
    })
    .await??;
    drop(reserved);
    // Keep the old inode alive so an accidental atomic rewrite is observable.
    let original = fs::File::open(&file)?;
    let expected = host.state::<SettingsState>().0.lock().unwrap().clone();
    if bundled && boundary == Boundary::Observing {
        // Re-activation after recovery uses the normal profile override check.
        super::init_prism(host).await?;
    }
    startup::begin(host, true);
    let startup =
        tokio::time::timeout(Duration::from_secs(45), startup::wait_for_ordinary(host)).await?;
    if matches!(boundary, Boundary::Publishing | Boundary::Draft) {
        assert_eq!(original.metadata()?.ino(), file.metadata()?.ino());
        assert!(fs::read(file)? == serde_json::to_vec(&expected)?);
        return check_publication(host, &home, &paths.core_dir, boundary, startup).await;
    }
    assert!(startup.is_err());
    check_settings(host, boundary, &file, &original, expected)?;
    if bundled {
        assert_no_named_config(&paths.core_dir)?;
    }
    if boundary == Boundary::Changed {
        assert!(!startup::can_enter(host));
        assert!(host
            .state::<CoreState>()
            .0
            .lock()
            .unwrap()
            .run_ref()
            .is_none());
        assert_eq!(
            Store::acquire(&home)?.read()?.active().unwrap().stage,
            Stage::Applying
        );
        assert!(TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .is_ok());
        return Ok(());
    }
    verify_policy(host, &home)?;
    delivered(port, b"one.invalid", &a)
        .await
        .map_err(io::Error::other)?;
    assert!(tokio::time::timeout(Duration::from_millis(100), b.accept())
        .await
        .is_err());
    if bundled && boundary == Boundary::Observing {
        return retry_bundled(host, port, &b).await;
    }
    stop_extension(host, &home)
}

async fn retry_bundled(host: &AppHandle, port: u16, receiver: &TcpListener) -> TestResult {
    use crate::kernel::prepared::{admission::HandoffResult, profile};
    let state = host.state::<CoreState>();
    let current = state.0.lock().unwrap().run_ref().ok_or("missing run")?;
    let expected = serde_json::from_value(serde_json::to_value(current)?)?;
    let result = profile::activate(
        host.clone(),
        B.to_owned(),
        &expected,
        KernelKind::Mihomo,
        tauri::ipc::Channel::new(|_| Ok(())),
    )
    .await
    .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
    let HandoffResult::Observing { run } = result else {
        panic!("retry failed after interrupted observation")
    };
    assert!(run.instance > current.instance);
    tokio::time::timeout(Duration::from_secs(30), async {
        while startup::require_ordinary(host).is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await?;
    assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
    delivered(port, b"one.invalid", receiver)
        .await
        .map_err(io::Error::other)?;
    let child = state
        .0
        .lock()
        .unwrap()
        .take_process()
        .ok_or("missing trial")?;
    child.terminate()?;
    Ok(())
}

// Each GUI fixture owns its own process. Run each ignored test separately.
macro_rules! recovery_case {
    ($name:ident, $boundary:ident) => {
        recovery_case!($name, $boundary, false);
    };
    ($name:ident, $boundary:ident, $bundled:literal) => {
        #[tokio::test]
        #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernel builds"]
        async fn $name() -> TestResult {
            let (_dir, app) = unstarted(KIND)?;
            exercise(app.handle(), Boundary::$boundary, $bundled).await
        }
    };
}

recovery_case!(official_interrupted_before_write, BeforeWrite);
recovery_case!(official_interrupted_after_write, AfterWrite);
recovery_case!(official_interrupted_observing, Observing);
recovery_case!(official_interrupted_reversed, Reversed);
recovery_case!(official_interrupted_third_choice, Changed);
recovery_case!(official_bundled_interrupted_before_write, BeforeWrite, true);
recovery_case!(official_bundled_interrupted_after_write, AfterWrite, true);
recovery_case!(official_bundled_interrupted_observing, Observing, true);
recovery_case!(official_bundled_interrupted_publishing, Publishing, true);
recovery_case!(official_bundled_interrupted_draft, Draft, true);
recovery_case!(official_bundled_interrupted_reversed, Reversed, true);
recovery_case!(official_bundled_interrupted_third_choice, Changed, true);
