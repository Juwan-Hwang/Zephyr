use super::*;
use crate::{core_manager::core::crypto, kernel::providers::recovery::Saved};
use sha2::{Digest as _, Sha256};
use zephyr_kernel::recovery::{Change, Observation, Run, Snapshot};
use zephyr_kernel_install::recovery::Store;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cut {
    Saved,
    Handoff,
    Edited,
}

fn prior_session(host: &tauri::AppHandle, first: &str, second: &str, cut: Cut) -> TestResult {
    let paths = resolve_app_paths(host)?;
    let home = paths.app_data_dir.join("kernels");
    let name = "test.yaml";
    let path = paths.profiles_dir.join(name);
    let mut settings = host.state::<SettingsState>().0.lock().unwrap().clone();
    settings.kernel.kind = KernelKind::Xray;
    *host.state::<SettingsState>().0.lock().unwrap() = settings.clone();
    let run = Run {
        session: [23; 16],
        instance: 1,
        apply: 0,
    };
    let base = Snapshot { id: [1; 16], run };
    let change = Change {
        operation: 17,
        target: base,
    };
    let old = interrupted::seal(&home, name, first, &settings, None, base)?;
    let mut writer = Store::acquire(&home)?;
    let ready = writer.reserve(&writer.read()?, change, None, &[old])?;
    let applying = writer.apply_reserved(&ready, change, None)?;
    let observed = writer.update(&applying, |j| j.verified(change))?;
    let now = std::time::Instant::now();
    let mut window = Observation::new(change, now);
    window
        .sample(change, now + Duration::from_secs(10), true)
        .map_err(io::Error::other)?;
    let stable = writer.update(&observed, |j| j.promote(&window))?;
    let key = crypto::kernel_snapshot_key().ok_or("snapshot key")?;
    let saved = Saved::open(&writer, &key, base.id)?;
    let binding = Sha256::digest(serde_json::to_vec(saved.binding())?).into();
    let original = saved.binding().source_revision;
    let next = Sha256::digest(second.as_bytes()).into();
    writer.schedule_source(&key, run, binding, original, original, next)?;
    crypto::write_profile_file(&path, second, true)?;
    writer.schedule_source(&key, run, binding, original, next, next)?;
    if cut == Cut::Edited {
        fs::write(path, format!("{second}\n# unrelated change\n"))?;
    } else if cut == Cut::Handoff {
        let target = Snapshot {
            id: [2; 16],
            run: Run { instance: 2, ..run },
        };
        let new = interrupted::seal(&home, name, second, &settings, None, target)?;
        let trial = Change {
            operation: 18,
            target,
        };
        let reserved = writer.reserve(&stable, trial, Some(base), &[new])?;
        writer.apply_reserved(&reserved, trial, Some(base))?;
    }
    Ok(())
}

async fn restart(host: &tauri::AppHandle, cut: Cut) -> TestResult {
    let a = TcpListener::bind("127.0.0.1:0").await?;
    let b = TcpListener::bind("127.0.0.1:0").await?;
    let port = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let old = selector_source(port, a.local_addr()?.port(), b.local_addr()?.port());
    let latest = old.replace("'MATCH,Pick'", "'DOMAIN,one.invalid,aa','MATCH,Pick'");
    let handle = host.clone();
    tokio::task::spawn_blocking(move || {
        prior_session(&handle, &old, &latest, cut).map_err(|e| e.to_string())
    })
    .await??;
    init_prism(host).await?;
    startup::begin(host, true);
    assert!(
        tokio::time::timeout(Duration::from_secs(45), startup::wait_for_ordinary(host))
            .await?
            .is_err()
    );
    let current = host.state::<CoreState>().0.lock().unwrap().run_ref();
    if cut == Cut::Edited {
        assert!(current.is_none());
        assert!(!startup::can_enter(host));
        return Ok(());
    }
    let recovered = current.ok_or("missing recovered run")?;
    let families = crate::kernel::commands::Session::tray_families(
        &host.state::<CoreState>().0.lock().unwrap(),
    )
    .ok_or("missing recovered tray session")?;
    assert_eq!(families.run, recovered);
    assert!(!families.has_controller);
    let installed = crate::kernel::install::Installations::default();
    assert_eq!(
        crate::tray::kernel_choices(&families, &installed).collect::<Vec<_>>(),
        [KernelKind::Xray, KernelKind::Mihomo]
    );
    let expected = serde_json::from_value(serde_json::to_value(recovered)?)?;
    let queued = pending(host, &expected).await?;
    assert!(!queued.deferred);
    delivered(port, b"one.invalid", &a)
        .await
        .map_err(io::Error::other)?;
    refresh::control(
        host.clone(),
        &expected,
        RefreshRequest::Apply(queued.operation),
    )
    .await
    .map_err(|issue| io::Error::other(format!("apply after recovery {issue:?}")))?;
    let home = resolve_app_paths(host)?.app_data_dir.join("kernels");
    wait_for_stable(&home).await?;
    delivered(port, b"one.invalid", &b)
        .await
        .map_err(io::Error::other)?;
    delivered(port, b"two.invalid", &a)
        .await
        .map_err(io::Error::other)?;
    stop_extension(host, &home)
}

#[tokio::test]
#[ignore = "requires isolated XDG_DATA_HOME, Xvfb and pinned Linux Xray"]
async fn official_resume_saved_subscription() -> TestResult {
    let (_dir, app) = unstarted(KernelKind::Xray)?;
    restart(app.handle(), Cut::Saved).await
}

#[tokio::test]
#[ignore = "requires isolated XDG_DATA_HOME, Xvfb and pinned Linux Xray"]
async fn official_resume_interrupted_refresh() -> TestResult {
    let (_dir, app) = unstarted(KernelKind::Xray)?;
    restart(app.handle(), Cut::Handoff).await
}

#[tokio::test]
#[ignore = "requires isolated XDG_DATA_HOME, Xvfb and pinned Linux Xray"]
async fn official_resume_rejects_unrelated_edit() -> TestResult {
    let (_dir, app) = unstarted(KernelKind::Xray)?;
    restart(app.handle(), Cut::Edited).await
}
