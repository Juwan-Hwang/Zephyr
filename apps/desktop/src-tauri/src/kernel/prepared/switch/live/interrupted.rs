//! Reopen a real journal from another session on both sides of the profile
//! write. Use different loopback receivers to verify the recovered route.
use super::{selector_source, startup, stop_extension, unstarted, TestResult};
use crate::{
    core_manager::{
        core::{crypto, session::Mode},
        resolve_app_paths, CoreState,
    },
    kernel::{
        prepared::cold::host_revision,
        providers::recovery::{Binding, ProfileEdit},
        state::RunRef,
        supervisor::routed::{tests::delivered, Candidate},
    },
    Settings, SettingsState,
};
use sha2::{Digest as _, Sha256};
use std::{fs, io, os::unix::fs::MetadataExt as _, path::Path, time::Duration};
use tauri::{AppHandle, Manager as _};
use tokio::net::TcpListener;
use zephyr_kernel::{
    recovery::{Change, Journal, Run, Snapshot, Stage},
    xray::render::profile_input,
    KernelKind,
};
use zephyr_kernel_install::{
    recovery::{SealedSnapshot, Store},
    VerifiedBuild,
};

const A: &str = "test.yaml";
const B: &str = "next.yaml";
const C: &str = "other.yaml";
const KIND: KernelKind = KernelKind::Xray;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    BeforeWrite,
    AfterWrite,
    Observing,
    Reversed,
    Changed,
}

impl Boundary {
    const fn persisted(self) -> &'static str {
        match self {
            Self::BeforeWrite | Self::Reversed => A,
            Self::AfterWrite | Self::Observing => B,
            Self::Changed => C,
        }
    }
}

fn seal(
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
        profile: name.to_owned(),
        build: Box::new(candidate.receipt().identity().clone()),
        scope: candidate.document().source_revision(),
        source_revision: Sha256::digest(source.as_bytes()).into(),
        host_revision: Some(host_revision(settings, name, None, KIND).ok_or_else(invalid)?),
        preference: None,
        activation,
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

fn write_journal(host: &AppHandle, boundary: Boundary, first: &str, second: &str) -> TestResult {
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
    let new = seal(&home, B, second, &settings, Some(edit), target)?;
    let mut writer = Store::acquire(&home)?;
    let pending = writer.reserve(&Journal::default(), change, Some(base), &[old, new])?;
    let applying = writer.apply_reserved(&pending, change, Some(base))?;
    if matches!(boundary, Boundary::Observing | Boundary::Reversed) {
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

async fn exercise(host: &AppHandle, boundary: Boundary) -> TestResult {
    let paths = resolve_app_paths(host)?;
    let home = paths.app_data_dir.join("kernels");
    let file = paths.app_data_dir.join("settings.json");
    let a = TcpListener::bind("127.0.0.1:0").await?;
    let b = TcpListener::bind("127.0.0.1:0").await?;
    let port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let first = selector_source(port, a.local_addr()?.port(), b.local_addr()?.port());
    let second = selector_source(port, b.local_addr()?.port(), a.local_addr()?.port());
    let handle = host.clone();
    tokio::task::spawn_blocking(move || {
        write_journal(&handle, boundary, &first, &second).map_err(|e| e.to_string())
    })
    .await??;
    // Keep the old inode alive so an accidental atomic rewrite is observable.
    let original = fs::File::open(&file)?;
    let expected = host.state::<SettingsState>().0.lock().unwrap().clone();
    startup::begin(host, true);
    assert!(
        tokio::time::timeout(Duration::from_secs(45), startup::wait_for_ordinary(host))
            .await?
            .is_err()
    );
    check_settings(host, boundary, &file, &original, expected)?;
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
    stop_extension(host, &home)
}

// Each GUI fixture owns its own process. Run each ignored test separately.
macro_rules! recovery_case {
    ($name:ident, $boundary:ident) => {
        #[tokio::test]
        #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and the pinned Linux Xray build"]
        async fn $name() -> TestResult {
            let (_dir, app) = unstarted(KIND)?;
            exercise(app.handle(), Boundary::$boundary).await
        }
    };
}

recovery_case!(official_interrupted_before_write, BeforeWrite);
recovery_case!(official_interrupted_after_write, AfterWrite);
recovery_case!(official_interrupted_observing, Observing);
recovery_case!(official_interrupted_reversed, Reversed);
recovery_case!(official_interrupted_third_choice, Changed);
