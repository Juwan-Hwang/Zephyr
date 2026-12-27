//! The production preflight and claim with the native consent dialog supplied
//! by the test. Neither the webview nor this test grants access to local files.
use super::{
    super::native::startup, check, CoreState, HandoffResult, Previews, Switch, Uuid, NATIVE,
};
use crate::{
    core_manager::{resolve_app_paths, CoreData},
    kernel::supervisor::{
        bundled::tests::{restart_switch_fixture, switch_fixture},
        extension_tests::{check_destination, crash_extension, preserved_stream, prove_stream},
        Supervisor,
    },
    Settings, SettingsState,
};
use std::{fs, io, path::Path, sync::Mutex, time::Duration};
use tauri::Manager as _;
use zephyr_kernel::{extension::pinned_plan, KernelKind};
use zephyr_kernel_install::StagedBuild;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn install(root: &Path, kind: KernelKind) -> TestResult {
    let plan = pinned_plan(kind)?;
    let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let archive = fs::read(Path::new(&releases).join(filename))?;
    StagedBuild::pinned(root, kind, &archive)?.install()?;
    Ok(())
}

async fn preview(app: &tauri::AppHandle, local: bool, kind: KernelKind) -> TestResult {
    let paths = resolve_app_paths(app)?;
    let blocked = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let allowed = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let core = switch_fixture(
        &paths.core_dir,
        blocked.local_addr()?.port(),
        local,
        proxy.local_addr()?.port(),
    )
    .await?;
    let diagnostic = core.speed_test_listener().ok_or("no speed listener")?.port;
    drop(tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, diagnostic)).await?);
    let profile = core.profile_input().ok_or("unconfirmed source")?;
    let source = profile.profile.as_ref().ok_or("missing profile")?;
    fs::write(
        paths.profiles_dir.join(&source.name),
        source.original.as_bytes(),
    )?;
    let run = core.run_ref().ok_or("missing run")?;
    let mixed = core.last_proxy_endpoint().ok_or("missing endpoint")?.port;
    let state = app.state::<CoreState>();
    *state.0.lock().unwrap() = core;
    let tunnel = preserved_stream(mixed).await?;
    let outcome = check::preflight(
        app.clone(),
        check::Intent::Preference {
            run: serde_json::from_value(serde_json::to_value(run)?)?,
            change: crate::core_manager::core::kernel_preference::Change::SetDefault { kind },
        },
        tauri::ipc::Channel::new(|_| Ok(())),
    )
    .await;
    let plan = if local {
        let Err(blocked) = outcome else {
            panic!("ungranted rule file was accepted")
        };
        assert_eq!(serde_json::to_value(blocked)?, "missing_permission");
        None
    } else {
        let ready =
            outcome.map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
        let id = Uuid::parse_str(&ready.plan_id)?;
        let host = app.clone();
        tokio::task::spawn_blocking(move || {
            let plan = Switch::prepare(&host, id, |_| true)
                .map_err(|issue| io::Error::other(format!("{issue:?}")))?;
            assert!(Switch::prepare(&host, id, |_| panic!("second consent")).is_err());
            Ok::<_, io::Error>(Some(plan))
        })
        .await??
    };
    assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
    assert_eq!(
        app.state::<SettingsState>().0.lock().unwrap().kernel,
        zephyr_kernel::KernelSelection::MIHOMO
    );
    prove_stream(tunnel).await?;
    check_destination(mixed, &allowed, true).await?;
    check_destination(mixed, &blocked, false).await?;
    if let Some(change) = plan {
        verify_rollback(app, change, run, mixed, diagnostic, &allowed, &blocked).await?;
    }
    if local {
        crate::core_manager::core::subscription::restore_live::isolated(app, &proxy).await?;
        let old = std::mem::take(&mut *state.0.lock().unwrap());
        let restarted = restart_switch_fixture(&paths.core_dir, old).await?;
        assert_ne!(restarted.run_ref(), Some(run));
        *state.0.lock().unwrap() = restarted;
        crate::core_manager::core::subscription::restore_live::adoption(
            app, mixed, &proxy, &allowed,
        )
        .await?;
    }
    let child = state.0.lock().unwrap().take_process().ok_or("retired")?;
    child.terminate()?;
    Ok(())
}

async fn verify_rollback(
    app: &tauri::AppHandle,
    plan: Switch,
    run: crate::kernel::state::RunRef,
    mixed: u16,
    diagnostic: u16,
    allowed: &tokio::net::TcpListener,
    blocked: &tokio::net::TcpListener,
) -> TestResult {
    let target = plan.plan.target();
    let host = app.clone();
    let receipt = tokio::task::spawn_blocking(move || plan.run(&host))
        .await?
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    let HandoffResult::Observing { run: trial } = receipt else {
        panic!("managed kernel failed to start");
    };
    assert_ne!(run, trial);
    assert_eq!(
        app.state::<SettingsState>().0.lock().unwrap().kernel.kind,
        target
    );
    check_destination(mixed, allowed, true).await?;
    check_destination(mixed, blocked, false).await?;
    crash_extension(&app.state::<CoreState>().0, trial)?;
    tokio::time::timeout(Duration::from_secs(60), async {
        while startup::require_ordinary(app).is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert_eq!(
        app.state::<SettingsState>().0.lock().unwrap().kernel,
        zephyr_kernel::KernelSelection::MIHOMO
    );
    {
        let state = app.state::<CoreState>();
        let restored = state.0.lock().unwrap();
        assert!(restored
            .run_ref()
            .is_some_and(|r| r.instance > trial.instance));
        assert!(restored.extension_session().is_none());
        assert_eq!(restored.last_proxy_endpoint().unwrap().port, mixed);
        assert_eq!(restored.speed_test_group_owned(), Some(true));
        assert!(restored.speed_test_listener().is_none());
        drop(restored);
    }
    assert!(
        tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, diagnostic))
            .await
            .is_err()
    );
    check_destination(mixed, blocked, false).await?;
    check_destination(mixed, allowed, true).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and both pinned Linux release builds"]
async fn official_switch_preview_enforces_frontend_grants() -> TestResult {
    exercise_switch(NATIVE).await
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and the pinned Linux mihomo and Xray builds"]
async fn official_routed_switch_reverts_the_preference_and_routes_after_a_crash() -> TestResult {
    exercise_switch(KernelKind::Xray).await
}

async fn exercise_switch(kind: KernelKind) -> TestResult {
    let data = std::env::var_os("XDG_DATA_HOME").ok_or("isolated data home")?;
    let dir = tempfile::Builder::new()
        .prefix("org.zephyr.test.")
        .tempdir_in(data)?;
    let mut context = tauri::generate_context!();
    context.config_mut().identifier = dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    context.config_mut().app.windows.clear();
    let settings = Settings {
        last_config: Some("test.yaml".to_owned()),
        ..Settings::default()
    };
    let app = tauri::Builder::default()
        .any_thread()
        .manage(CoreState(Mutex::new(CoreData::new())))
        .manage(SettingsState(Mutex::new(settings).into()))
        .manage(Previews::default())
        .manage(startup::Startup::default())
        .build(context)?;
    let paths = resolve_app_paths(app.handle())?;
    assert_eq!(paths.app_data_dir, dir.path());
    fs::create_dir_all(&paths.core_dir)?;
    fs::create_dir_all(&paths.profiles_dir)?;
    install(&dir.path().join("kernels"), kind)?;
    Supervisor::install(app.handle());
    startup::begin(app.handle(), true);
    startup::wait_for_ordinary(app.handle()).await?;
    if kind == NATIVE {
        preview(app.handle(), true, kind).await?;
    }
    preview(app.handle(), false, kind).await?;
    Ok(())
}
