//! The production preflight and claim with the native consent dialog supplied
//! by the test. Neither the webview nor this test grants access to local files.
use super::{super::native::startup, check, HandoffResult, Previews, Switch, Uuid, NATIVE};
use crate::{
    core_manager::{resolve_app_paths, CoreData, CoreState},
    kernel::supervisor::{
        bundled::tests::{restart_switch_fixture, switch_fixture},
        extension_tests::{
            check_destination, continuity::while_serving, crash_extension, preserved_stream,
            prove_stream,
        },
        Supervisor,
    },
    Settings, SettingsState,
};
use std::{fs, io, path::Path, sync::Mutex, time::Duration};
use tauri::Manager as _;
use zephyr_kernel::{extension::pinned_plan, KernelKind};
use zephyr_kernel_install::StagedBuild;

mod blackhole;
#[cfg(target_os = "linux")]
mod interrupted;
#[cfg(target_os = "linux")]
mod stopped;

fn during(stage: &str) -> impl FnOnce(io::Error) -> io::Error + '_ {
    move |err| io::Error::new(err.kind(), format!("{stage}: {err}"))
}

#[tokio::test]
#[ignore = "requires isolated XDG_DATA_HOME, Xvfb, local IPv4 and pinned comparison builds"]
async fn official_comparison_preserves_primary_and_reclaims_probes() -> TestResult {
    use crate::kernel::{
        prepared::{comparison::probe, Issue, PreparedChange},
        supervisor::bundled::tests::switch_fixture_at,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let (_dir, app_owner) = fixture(NATIVE)?;
    let app = app_owner.handle();
    startup::wait_for_ordinary(app).await?;
    let paths = resolve_app_paths(app)?;
    // A route lookup only, no packet. Loopback proxy targets are deliberately
    // excluded by ProbePath, so use a receiver on our own interface.
    let route = std::net::UdpSocket::bind("0.0.0.0:0")?;
    route.connect("192.0.2.1:9")?;
    let receiver = tokio::net::TcpListener::bind((route.local_addr()?.ip(), 0)).await?;
    let std::net::SocketAddr::V4(address) = receiver.local_addr()? else {
        return Err("IPv4 required".into());
    };
    let core = switch_fixture_at(&paths.core_dir, 1, false, address).await?;
    let run = core.run_ref().ok_or("no run")?;
    let mixed = core.last_proxy_endpoint().ok_or("no proxy")?.port;
    let state = app.state::<CoreState>();
    *state.0.lock().unwrap() = core;
    let stream = preserved_stream(mixed).await?;
    let preflight = check::preflight(
        app.clone(),
        check::Intent::Check { kind: NATIVE },
        tauri::ipc::Channel::new(|_| Ok(())),
    );
    let ready = while_serving(mixed, "probe-preflight", preflight)
        .await?
        .map_err(|issue| io::Error::other(serde_json::to_string(&issue).unwrap()))?;
    let id = Uuid::parse_str(&ready.plan_id)?;
    assert_eq!(
        serde_json::to_value(&ready)?["managed"]["probeSlots"],
        serde_json::json!([0])
    );
    assert!(matches!(
        probe(app.clone(), id, 1).await,
        Err(Issue::Selection)
    ));
    let failed_probe = async {
        probe(app.clone(), id, 1)
            .await
            .map(|_| ())
            .map_err(|issue| io::Error::other(format!("{issue:?}")))
    };
    let waiting_receiver = async {
        receiver
            .accept()
            .await
            .map(|_| ())
            .map_err(io::Error::other)
    };
    let failure = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::try_join!(failed_probe, waiting_receiver)
    })
    .await
    .map_err(|_elapsed| "invalid slot did not cancel the pending receiver")?
    .expect_err("the probe error must cancel its pending receiver future");
    assert!(failure.to_string().contains("Selection"));
    let accept = || async {
        let (socket, from) = receiver.accept().await?;
        assert_eq!(from.ip(), *address.ip());
        let mut input = BufReader::new(socket.take(4096));
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert!(input.read_line(&mut headers).await? > 0);
        }
        assert!(headers.starts_with("CONNECT www.gstatic.com:443 HTTP/1."));
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
        Ok::<_, io::Error>(input.into_inner().into_inner())
    };
    let received = std::cell::Cell::new(0);
    let receive = async {
        for index in 1..=6 {
            let mut socket = accept().await?;
            received.set(index);
            socket
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await?;
        }
        Ok::<_, io::Error>(())
    };
    let compare = async {
        probe(app.clone(), id, 0)
            .await
            .map_err(|issue| io::Error::other(format!("{issue:?}")))
    };
    let comparison = tokio::time::timeout(Duration::from_secs(100), async {
        tokio::pin!(compare);
        // A completed report can contain failed attempts that never reached
        // the receiver. No subsequent CONNECT can arrive once probes retire.
        tokio::select! {
            biased;
            done = receive => {
                done?;
                compare.await
            }
            outcome = &mut compare => {
                outcome?;
                Err(io::Error::other(format!("comparison retired after {}/6 CONNECTs", received.get())))
            }
        }
    });
    let comparison_report = while_serving(mixed, "probe-pair", comparison)
        .await?
        .map_err(|_elapsed| {
            format!("comparison timed out after {}/6 CONNECTs", received.get())
        })??;
    assert_eq!(
        (
            comparison_report.current.attempts,
            comparison_report.candidate.attempts
        ),
        (3, 3)
    );
    assert_eq!(
        (
            comparison_report.current.successes,
            comparison_report.candidate.successes
        ),
        (0, 0)
    );
    assert!(comparison_report.faster.is_none());
    // Keep the next CONNECT unanswered. Cancellation must tear down the
    // actual socket and retire the inspection without starting its peer.
    while_serving(mixed, "probe-cancel", async {
        let pending = probe(app.clone(), id, 0);
        tokio::pin!(pending);
        let mut socket = tokio::select! {
            socket = tokio::time::timeout(Duration::from_secs(60), accept()) => {
                socket.map_err(|_elapsed| "cancellation probe never reached the receiver")??
            },
            result = &mut pending => panic!("probe ended before CONNECT: {:?}", result.err()),
        };
        assert!(PreparedChange::cancel(app, id).unwrap());
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(matches!(pending.await, Err(Issue::Cancelled)));
            let mut byte = [0; 1];
            assert_eq!(socket.read(&mut byte).await?, 0);
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|_elapsed| "cancelled probe did not close its socket")??;
        TestResult::Ok(())
    })
    .await??;
    assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
    prove_stream(stream).await?;
    assert!(
        !fs::read_dir(paths.app_data_dir.join("kernels"))?.any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".probe-"))
    );
    state
        .0
        .lock()
        .unwrap()
        .take_process()
        .ok_or("retired")?
        .terminate()?;
    Ok(())
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn install(root: &Path, kind: KernelKind) -> TestResult {
    let plan = pinned_plan(kind)?;
    let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let archive = fs::read(Path::new(&releases).join(filename))?;
    StagedBuild::pinned(root, kind, &archive)?.install()?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Scenario {
    LocalFile,
    Crash,
    Undo,
}

async fn preview(app: &tauri::AppHandle, scenario: Scenario, kind: KernelKind) -> TestResult {
    let local = matches!(scenario, Scenario::LocalFile);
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
    let tunnel = preserved_stream(mixed)
        .await
        .map_err(during("before preview: CONNECT"))?;
    let preflight = check::preflight(
        app.clone(),
        check::Intent::Preference {
            run: serde_json::from_value(serde_json::to_value(run)?)?,
            change: crate::core_manager::core::kernel_preference::Change::SetDefault { kind },
        },
        tauri::ipc::Channel::new(|_| Ok(())),
    );
    let outcome = while_serving(mixed, "switch-preflight", preflight).await?;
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
    prove_stream(tunnel)
        .await
        .map_err(during("after preview: old stream"))?;
    check_destination(mixed, &allowed, true)
        .await
        .map_err(during("after preview: allowed"))?;
    check_destination(mixed, &blocked, false)
        .await
        .map_err(during("after preview: denied"))?;
    if let Some(change) = plan {
        verify_rollback(
            app,
            change,
            run,
            mixed,
            diagnostic,
            (&allowed, &blocked),
            scenario,
        )
        .await?;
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
    receivers: (&tokio::net::TcpListener, &tokio::net::TcpListener),
    scenario: Scenario,
) -> TestResult {
    let (allowed, blocked) = receivers;
    let Switch::Extension(extension, _) = &plan else {
        panic!("expected extension target");
    };
    let target = extension.target();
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
    check_destination(mixed, allowed, true)
        .await
        .map_err(during("trial: allowed"))?;
    match target {
        KernelKind::Xray => blackhole::verify(mixed, blocked, allowed).await,
        KernelKind::SingBox => check_destination(mixed, blocked, false).await,
        KernelKind::Mihomo => unreachable!("expected an extension"),
    }
    .map_err(during("trial: denied"))?;
    match scenario {
        Scenario::Undo => undo_stable(app, trial, mixed, allowed).await?,
        Scenario::Crash => crash_extension(&app.state::<CoreState>().0, trial)?,
        Scenario::LocalFile => unreachable!("local files must block the switch"),
    }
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
    check_destination(mixed, blocked, false)
        .await
        .map_err(during("restored: denied"))?;
    check_destination(mixed, allowed, true)
        .await
        .map_err(during("restored: allowed"))?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and both pinned Linux release builds"]
async fn official_switch_preview_enforces_frontend_grants() -> TestResult {
    let (_dir, app) = fixture(NATIVE)?;
    startup::wait_for_ordinary(app.handle()).await?;
    preview(app.handle(), Scenario::LocalFile, NATIVE).await?;
    preview(app.handle(), Scenario::Crash, NATIVE).await
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and the pinned Linux mihomo and Xray builds"]
async fn official_routed_switch_reverts_the_preference_and_routes_after_a_crash() -> TestResult {
    let (_dir, app) = fixture(KernelKind::Xray)?;
    startup::wait_for_ordinary(app.handle()).await?;
    preview(app.handle(), Scenario::Crash, KernelKind::Xray).await
}

fn fixture(
    kind: KernelKind,
) -> Result<(tempfile::TempDir, tauri::App), Box<dyn std::error::Error>> {
    let (dir, app) = unstarted(kind)?;
    startup::begin(app.handle(), true);
    Ok((dir, app))
}

fn unstarted(
    kind: KernelKind,
) -> Result<(tempfile::TempDir, tauri::App), Box<dyn std::error::Error>> {
    let data = std::env::var_os("XDG_DATA_HOME").ok_or("isolated data home")?;
    let dir = tempfile::Builder::new()
        .prefix("org.zephyr.test.")
        .tempdir_in(data)?;
    let app = application(dir.path())?;
    install(&dir.path().join("kernels"), kind)?;
    Ok((dir, app))
}

fn application(dir: &Path) -> Result<tauri::App, Box<dyn std::error::Error>> {
    let mut context = tauri::generate_context!();
    context.config_mut().identifier = dir.file_name().unwrap().to_string_lossy().into_owned();
    context.config_mut().app.windows.clear();
    let settings = Settings {
        last_config: Some("test.yaml".to_owned()),
        ..Settings::default()
    };
    let app = tauri::Builder::default()
        .any_thread()
        .invoke_handler(tauri::generate_handler![
            crate::core_manager::core::core_process::start_core,
            crate::core_manager::core::core_process::stop_core
        ])
        .manage(CoreState(Mutex::new(CoreData::new())))
        .manage(SettingsState(Mutex::new(settings).into()))
        .manage(crate::tray::TrayState::default())
        .manage(Previews::default())
        .manage(crate::kernel::install::Installations::default())
        .manage(startup::Startup::default())
        .build(context)?;
    let paths = resolve_app_paths(app.handle())?;
    assert_eq!(paths.app_data_dir, dir);
    fs::create_dir_all(&paths.core_dir)?;
    fs::create_dir_all(&paths.profiles_dir)?;
    Supervisor::install(app.handle());
    Ok(app)
}

async fn init_prism(app: &tauri::AppHandle) -> TestResult {
    // Match the synchronous setup hook. SmartState initialization drives
    // the Tauri runtime and must run outside the Tokio test executor.
    let handle = app.clone();
    tokio::task::spawn_blocking(move || {
        assert!(handle.manage(crate::prism::PrismState::new(&handle)));
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and the pinned Linux Xray build"]
async fn official_cold_profile_reaches_the_remembered_member_until_static_confirmation(
) -> TestResult {
    use crate::{
        core_manager::core::core_process::user_stop_count,
        kernel::supervisor::routed::tests::delivered,
    };
    use tokio::net::TcpListener;

    let (dir, app) = fixture(KernelKind::Xray)?;
    startup::wait_for_ordinary(app.handle()).await?;
    init_prism(app.handle()).await?;
    let paths = resolve_app_paths(app.handle())?;
    let home = dir.path().join("kernels");
    let a = TcpListener::bind("127.0.0.1:0").await?;
    let b = TcpListener::bind("127.0.0.1:0").await?;
    let mixed = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    let profile = "test.yaml";
    let source = selector_source(mixed, a.local_addr()?.port(), b.local_addr()?.port());
    let file = paths.profiles_dir.join(profile);
    fs::write(&file, &source)?;
    {
        let state = app.state::<SettingsState>();
        let mut settings = state.0.lock().unwrap();
        settings.kernel.kind = KernelKind::Xray;
        settings.last_proxy_selection.insert(
            profile.to_owned(),
            r#"{"group":null,"node":"aa"}"#.to_owned(),
        );
    }
    let start =
        super::super::profile::start(app.handle().clone(), profile.to_owned(), user_stop_count())
            .await
            .map_err(|issue| io::Error::other(format!("activation {issue:?}")))?;
    assert!(start.managed);
    let run = start.run.ok_or("no receipt")?;
    let deliver = |listener| async move {
        delivered(mixed, b"one.invalid", listener)
            .await
            .map_err(io::Error::other)
    };
    deliver(&b).await?;
    wait_for_stable(&home).await?;
    let ready = check::preflight(
        app.handle().clone(),
        check::Intent::Select {
            run: serde_json::from_value(serde_json::to_value(run)?)?,
            group: 0,
            member: 0,
        },
        tauri::ipc::Channel::new(|_| Ok(())),
    )
    .await
    .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
    deliver(&b).await?;
    let id = Uuid::parse_str(&ready.plan_id)?;
    let handle = app.handle().clone();
    let receipt = tokio::task::spawn_blocking(move || {
        let plan = Switch::prepare(&handle, id, |_| true)
            .map_err(|issue| io::Error::other(format!("preview {issue:?}")))?;
        plan.run(&handle)
            .map_err(|issue| io::Error::other(format!("handoff {issue:?}")))
    })
    .await??;
    assert!(
        matches!(receipt, HandoffResult::Observing { run: next } if next.instance > run.instance)
    );
    deliver(&a).await?;
    assert_eq!(fs::read(file)?, source.as_bytes());
    stop_extension(app.handle(), &home)
}

fn stop_extension(app: &tauri::AppHandle, home: &Path) -> TestResult {
    let state = app.state::<CoreState>();
    let stop = state
        .0
        .lock()
        .unwrap()
        .extension_session()
        .ok_or("retired")?
        .stop_request();
    let mut store = zephyr_kernel_install::recovery::Store::acquire(home)?;
    stop.execute(&mut store, &state.0)?;
    Ok(())
}

async fn wait_for_stable(home: &Path) -> TestResult {
    use zephyr_kernel::recovery::Resume;
    use zephyr_kernel_install::recovery::Store;
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if Store::existing(home)
                .ok()
                .flatten()
                .and_then(|store| store.read().ok())
                .is_some_and(|journal| {
                    journal.active().is_some() && journal.resume() == Resume::Normal
                })
            {
                break;
            }
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and the pinned Linux mihomo and Xray builds"]
async fn official_user_undo_rechecks_the_previous_build_and_keeps_the_live_route_on_conflict(
) -> TestResult {
    let kind = KernelKind::Xray;
    let (_dir, app) = fixture(kind)?;
    startup::wait_for_ordinary(app.handle()).await?;
    preview(app.handle(), Scenario::Undo, kind).await
}

async fn undo_stable(
    app: &tauri::AppHandle,
    trial: crate::kernel::state::RunRef,
    mixed: u16,
    allowed: &tokio::net::TcpListener,
) -> TestResult {
    use super::super::{undo::Undo, Issue};
    let home = resolve_app_paths(app)?.app_data_dir.join("kernels");
    wait_for_stable(&home).await?;
    let rendered = resolve_app_paths(app)?.core_dir.join("run_config.yaml");
    assert!(!rendered.try_exists()?);
    let expected = serde_json::from_value(serde_json::to_value(trial)?)?;
    assert!(matches!(
        Undo::prepare(app, &expected, |_| false),
        Err(Issue::Cancelled)
    ));
    let state = app.state::<SettingsState>();
    let host = app.clone();
    let stale = Undo::prepare(app, &expected, |_| true)
        .map_err(|issue| io::Error::other(format!("undo unavailable {issue:?}")))?;
    let previous = {
        let mut settings = state.0.lock().unwrap();
        settings.tun_enabled.replace(true)
    };
    assert!(tokio::task::spawn_blocking(move || stale.run(&host))
        .await?
        .is_err());
    assert_eq!(
        app.state::<CoreState>().0.lock().unwrap().run_ref(),
        Some(trial)
    );
    assert_eq!(state.0.lock().unwrap().kernel.kind, KernelKind::Xray);
    check_destination(mixed, allowed, true).await?;
    state.0.lock().unwrap().tun_enabled = previous;
    let plan = Undo::prepare(app, &expected, |message| message.contains("mihomo"))
        .map_err(|issue| io::Error::other(format!("missing predecessor {issue:?}")))?;
    let host = app.clone();
    let restored = tokio::task::spawn_blocking(move || plan.run(&host))
        .await?
        .map_err(|issue| io::Error::other(format!("undo {issue:?}")))?;
    assert_eq!(
        app.state::<CoreState>().0.lock().unwrap().run_ref(),
        Some(restored)
    );
    assert!(Undo::prepare(app, &expected, |_| panic!("stale undo")).is_err());
    assert!(rendered.is_file());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Xvfb and pinned Linux mihomo and Xray builds"]
async fn official_profile_activation_routed_preserves_both_profiles_through_undo() -> TestResult {
    let kind = KernelKind::Xray;
    let (_dir, app) = fixture(kind)?;
    startup::wait_for_ordinary(app.handle()).await?;
    activate_and_undo(app.handle(), kind).await
}

#[tokio::test]
#[ignore = "requires Xvfb and both pinned Linux release builds"]
async fn official_profile_activation_managed_preserves_both_profiles_through_undo() -> TestResult {
    let kind = KernelKind::SingBox;
    let (_dir, app) = fixture(kind)?;
    startup::wait_for_ordinary(app.handle()).await?;
    activate_and_undo(app.handle(), kind).await
}

fn selector_source(mixed: u16, first: u16, second: u16) -> String {
    format!(
        "mixed-port: {mixed}\nmode: rule\nproxies:
  - {{name: a, type: socks5, server: 127.0.0.1, port: {first}}}
  - {{name: aa, type: socks5, server: 127.0.0.1, port: {second}}}
proxy-groups: [{{name: Pick, type: select, proxies: [a, aa]}}]
rules: ['MATCH,Pick']\n",
    )
}

async fn activate_and_undo(host: &tauri::AppHandle, kind: KernelKind) -> TestResult {
    use super::super::undo::Undo;
    use crate::kernel::supervisor::routed::tests::delivered;
    use tokio::net::TcpListener;

    init_prism(host).await?;
    let paths = resolve_app_paths(host)?;
    let blocked = TcpListener::bind("127.0.0.1:0").await?;
    let allowed = TcpListener::bind("127.0.0.1:0").await?;
    let first = TcpListener::bind("127.0.0.1:0").await?;
    let second = TcpListener::bind("127.0.0.1:0").await?;
    let core = switch_fixture(
        &paths.core_dir,
        blocked.local_addr()?.port(),
        false,
        first.local_addr()?.port(),
    )
    .await?;
    let mixed = core.last_proxy_endpoint().ok_or("missing endpoint")?.port;
    let run = core.run_ref().ok_or("missing run")?;
    let input = core.profile_input().ok_or("unconfirmed source")?;
    let source = input.profile.as_ref().ok_or("missing profile")?;
    let original = source.original.as_bytes().to_vec();
    let previous = paths.profiles_dir.join(&source.name);
    fs::write(&previous, &original)?;
    let state = host.state::<CoreState>();
    *state.0.lock().unwrap() = core;
    let target = "next.yaml";
    let mut text = selector_source(
        mixed,
        first.local_addr()?.port(),
        second.local_addr()?.port(),
    );
    let next = paths.profiles_dir.join(target);
    fs::write(&next, &text)?;
    let meta = paths.profiles_dir.join("metadata.json");
    let overrides =
        serde_json::to_vec(&serde_json::json!({"configs": { (target): {"kernel": kind}}}))?;
    fs::write(&meta, &overrides)?;
    let settings = host.state::<SettingsState>();
    settings.0.lock().unwrap().last_proxy_selection.insert(
        target.to_owned(),
        r#"{"group":null,"node":"aa"}"#.to_owned(),
    );
    let active = || settings.0.lock().unwrap().last_config.clone();
    let trial = check_activation(host, kind, run, mixed, &mut text).await?;
    delivered(mixed, b"one.invalid", &second)
        .await
        .map_err(io::Error::other)?;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), first.accept())
            .await
            .is_err()
    );
    let seen = serde_json::from_value(serde_json::to_value(trial)?)?;
    let undo = Undo::prepare(host, &seen, |message| message.contains("profile"))
        .map_err(|issue| io::Error::other(format!("undo preview {issue:?}")))?;
    let handle = host.clone();
    let restored = tokio::task::spawn_blocking(move || undo.run(&handle))
        .await?
        .map_err(|issue| io::Error::other(format!("undo {issue:?}")))?;
    assert_eq!(state.0.lock().unwrap().run_ref(), Some(restored));
    assert_eq!(active().as_deref(), Some("test.yaml"));
    check_destination(mixed, &blocked, false).await?;
    check_destination(mixed, &allowed, true).await?;
    assert_eq!(fs::read(previous)?, original);
    assert_eq!(fs::read(next)?, text.as_bytes());
    assert_eq!(fs::read(meta)?, overrides);
    let child = state.0.lock().unwrap().take_process().ok_or("retired")?;
    child.terminate()?;
    Ok(())
}

async fn check_activation(
    host: &tauri::AppHandle,
    kind: KernelKind,
    run: crate::kernel::state::RunRef,
    mixed: u16,
    text: &mut String,
) -> Result<crate::kernel::state::RunRef, Box<dyn std::error::Error>> {
    use super::super::profile;
    let expected = serde_json::from_value(serde_json::to_value(run)?)?;
    let target = "next.yaml";
    let settings = host.state::<SettingsState>();
    let state = host.state::<CoreState>();
    let active = || settings.0.lock().unwrap().last_config.clone();
    let start = |family| {
        profile::activate(
            host.clone(),
            target.to_owned(),
            &expected,
            family,
            tauri::ipc::Channel::new(|_| Ok(())),
        )
    };
    let tunnel = preserved_stream(mixed).await?;
    let other = if kind == NATIVE {
        KernelKind::Xray
    } else {
        NATIVE
    };
    assert!(while_serving(mixed, "wrong-kernel", start(other))
        .await?
        .is_err());
    if kind == NATIVE {
        // The selector only supplies TCP. A UDP fallthrough to direct must
        // block activation without disrupting the original connection.
        let Err(failure) = while_serving(mixed, "unsafe-route", start(kind)).await? else {
            panic!("unprotected fallback was accepted")
        };
        assert_eq!(
            serde_json::to_value(failure)?,
            serde_json::json!({
                "status":"blocked", "reason":{"audit":{"section":"rule","code":"protection_lost","index":0}}
            })
        );
        *text = text.replace("'MATCH,Pick'", "'NETWORK,UDP,REJECT','MATCH,Pick'");
        fs::write(
            resolve_app_paths(host)?.profiles_dir.join(target),
            text.as_bytes(),
        )?;
    }
    assert_eq!(active().as_deref(), Some("test.yaml"));
    assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
    prove_stream(tunnel).await?;
    let outcome = start(kind)
        .await
        .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
    let HandoffResult::Observing { run: trial } = outcome else {
        panic!("target failed to start")
    };
    assert_eq!(active().as_deref(), Some(target));
    assert_eq!(
        settings.0.lock().unwrap().kernel,
        zephyr_kernel::KernelSelection::MIHOMO
    );
    assert!(start(kind).await.is_err());
    Ok(trial)
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and the pinned Linux Xray build"]
async fn official_managed_profile_round_trip_preserves_the_original_route() -> TestResult {
    use super::super::{profile, undo::Undo};
    use crate::{
        core_manager::core::core_process::user_stop_count,
        kernel::supervisor::routed::tests::delivered,
    };
    use tokio::net::TcpListener;

    let (dir, app) = fixture(KernelKind::Xray)?;
    let host = app.handle();
    startup::wait_for_ordinary(host).await?;
    init_prism(host).await?;
    let paths = resolve_app_paths(host)?;
    let a = TcpListener::bind("127.0.0.1:0").await?;
    let b = TcpListener::bind("127.0.0.1:0").await?;
    let mixed = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
    for (profile, first, second) in [("test.yaml", &a, &b), ("next.yaml", &b, &a)] {
        fs::write(
            paths.profiles_dir.join(profile),
            selector_source(
                mixed,
                first.local_addr()?.port(),
                second.local_addr()?.port(),
            ),
        )?;
    }
    let settings = host.state::<SettingsState>();
    settings.0.lock().unwrap().kernel.kind = KernelKind::Xray;
    let active = || settings.0.lock().unwrap().last_config.clone();
    let original = profile::start(host.clone(), "test.yaml".to_owned(), user_stop_count())
        .await
        .map_err(|issue| io::Error::other(format!("initial {issue:?}")))?
        .run
        .ok_or("no initial receipt")?;
    delivered(mixed, b"one.invalid", &a)
        .await
        .map_err(io::Error::other)?;
    // Do not wait for promotion here. Preparation is allowed to overlap the
    // first observation, but the durable fallback must be the exact A image.
    let expected = serde_json::from_value(serde_json::to_value(original)?)?;
    let outcome = profile::activate(
        host.clone(),
        "next.yaml".to_owned(),
        &expected,
        KernelKind::Xray,
        tauri::ipc::Channel::new(|_| Ok(())),
    )
    .await
    .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
    let HandoffResult::Observing { run: trial } = outcome else {
        panic!("second profile failed to start")
    };
    assert_eq!(active().as_deref(), Some("next.yaml"));
    delivered(mixed, b"one.invalid", &b)
        .await
        .map_err(io::Error::other)?;
    let seen = serde_json::from_value(serde_json::to_value(trial)?)?;
    let undo = Undo::prepare(host, &seen, |message| message.contains("profile"))
        .map_err(|issue| io::Error::other(format!("preview {issue:?}")))?;
    let handle = host.clone();
    let restored = tokio::task::spawn_blocking(move || undo.run(&handle))
        .await?
        .map_err(|issue| io::Error::other(format!("undo {issue:?}")))?;
    assert!(restored.instance > trial.instance && trial.instance > original.instance);
    assert_eq!(active().as_deref(), Some("test.yaml"));
    delivered(mixed, b"one.invalid", &a)
        .await
        .map_err(io::Error::other)?;
    stop_extension(host, &dir.path().join("kernels"))
}

#[cfg(target_os = "linux")]
mod bundled_cases {
    use super::*;
    use crate::kernel::{prepared::profile, state::RunRef, supervisor::routed::tests::delivered};
    use tokio::net::TcpListener;

    mod scheduled;
    mod versions;

    #[tokio::test]
    #[ignore = "requires Xvfb and pinned Linux Xray and Mihomo builds"]
    async fn official_bundled_previews_and_pins_local_rules() -> TestResult {
        use crate::kernel::prepared::{native::ActivationFailure, Issue};
        let (_dir, app) = fixture(KernelKind::Xray)?;
        let host = app.handle();
        let (receivers, original) = start_source(host, KernelKind::Xray).await?;
        let expected = serde_json::from_value(serde_json::to_value(original)?)?;
        let paths = resolve_app_paths(host)?;
        let target = paths.profiles_dir.join("next.yaml");
        let rules = paths.core_dir.join("local.yaml");
        let source = fs::read_to_string(&target)?
            .replace("'MATCH,Pick'", "'RULE-SET,local,Pick','MATCH,REJECT'")
            + "rule-providers: {local: {type: file, behavior: domain, path: ./local.yaml}}\n";
        fs::write(&target, &source)?;
        let activate = || {
            profile::activate(
                host.clone(),
                "next.yaml".to_owned(),
                &expected,
                KernelKind::Mihomo,
                tauri::ipc::Channel::new(|_| Ok(())),
            )
        };
        let stream = source_stream(&receivers).await?;
        let state = host.state::<CoreState>();
        let valid = "payload:\n  - 'one.invalid'\n";
        for contents in [None, Some("payload: []\n"), Some(valid)] {
            if let Some(value) = contents {
                fs::write(&rules, value)?;
            }
            if contents == Some(valid) {
                fs::write(&target, source.replace("MATCH,REJECT", "MATCH,Missing"))?;
            }
            assert!(matches!(
                activate().await,
                Err(ActivationFailure::Blocked {
                    reason: check::Blocked::State(Issue::Check),
                })
            ));
            assert_eq!(state.0.lock().unwrap().run_ref(), Some(original));
        }
        fs::write(&target, source)?;
        let replace = Mutex::new(Some(rules.clone()));
        assert!(host.manage(profile::ActivationBarrier(Box::new(move || {
            let replacement = replace.lock().unwrap().take();
            if let Some(path) = replacement {
                fs::write(path, "payload:\n  - 'other.invalid'\n")?;
            }
            Ok(())
        }))));
        assert!(activate().await.is_err());
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(original));
        prove_stream(stream).await?;
        fs::write(rules, valid)?;
        let outcome = activate()
            .await
            .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
        assert!(matches!(outcome, HandoffResult::Observing { .. }));
        delivered(receivers.mixed, b"one.invalid", &receivers.second)
            .await
            .map_err(io::Error::other)?;
        let child = state.0.lock().unwrap().take_process().ok_or("retired")?;
        child.terminate()?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires bench/kernel/desktop_handoff.py, Xvfb and pinned Linux kernels"]
    async fn measured_activation() -> TestResult {
        use std::{
            io::{Read as _, Write as _},
            os::{fd::AsFd as _, unix::net::UnixStream},
        };

        // The sampler owns the other end of this inherited socket. No
        // controller, kernel credentials or paths cross this boundary.
        fn expect(mut pipe: &UnixStream, command: u8) -> io::Result<()> {
            let mut byte = [0];
            pipe.read_exact(&mut byte)?;
            if byte != [command] {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        }

        let source = std::env::var("ZEPHYR_HANDOFF_SOURCE")?;
        let kind = [KernelKind::SingBox, KernelKind::Xray]
            .into_iter()
            .find(|kind| kind.id() == source)
            .ok_or("unknown source")?;
        let mut pipe = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
        pipe.set_read_timeout(Some(Duration::from_secs(30)))?;
        pipe.set_write_timeout(Some(Duration::from_secs(2)))?;
        let (dir, app) = fixture(kind)?;
        let host = app.handle();
        let (receivers, original) = start_source(host, kind).await?;
        let expected = serde_json::from_value(serde_json::to_value(original)?)?;
        wait_for_stable(&dir.path().join("kernels")).await?;
        let ports = [
            receivers.mixed,
            receivers.first.local_addr()?.port(),
            receivers.second.local_addr()?.port(),
        ];
        drop(receivers);
        let barrier = pipe.try_clone()?;
        assert!(host.manage(profile::ActivationBarrier(Box::new(move || {
            (&barrier).write_all(b"P")?;
            expect(&barrier, b'A')
        }))));
        for port in ports {
            pipe.write_all(&port.to_be_bytes())?;
        }
        expect(&pipe, b'P')?;
        let result = profile::activate(
            host.clone(),
            "next.yaml".to_owned(),
            &expected,
            KernelKind::Mihomo,
            tauri::ipc::Channel::new(|_| Ok(())),
        )
        .await
        .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
        let HandoffResult::Observing { run } = result else {
            return Err("activation rolled back".into());
        };
        let state = host.state::<CoreState>();
        assert_ne!(run, original);
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
        assert_eq!(state.0.lock().unwrap().kernel(), KernelKind::Mihomo);
        pipe.write_all(b"A")?;
        expect(&pipe, b'F')?;
        let child = state.0.lock().unwrap().take_process().ok_or("retired")?;
        child.terminate()?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Xvfb and pinned Xray and Mihomo builds"]
    async fn official_bundled_global_from_xray() -> TestResult {
        let (_dir, app) = fixture(KernelKind::Xray)?;
        bundled_activation(app.handle(), KernelKind::Xray, BundledCase::Global).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb and pinned extension and Mihomo builds"]
    async fn official_bundled_global_from_singbox() -> TestResult {
        let (_dir, app) = fixture(KernelKind::SingBox)?;
        bundled_activation(app.handle(), KernelKind::SingBox, BundledCase::Global).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux Xray and Mihomo builds"]
    async fn official_managed_profile_activation_to_bundled_mihomo_keeps_old_session_on_preflight_failure(
    ) -> TestResult {
        let (_dir, app) = fixture(KernelKind::Xray)?;
        bundled_activation(app.handle(), KernelKind::Xray, BundledCase::Stable).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux extension and Mihomo builds"]
    async fn official_singbox_to_bundled_mihomo_stable() -> TestResult {
        let (_dir, app) = fixture(KernelKind::SingBox)?;
        bundled_activation(
            app.handle(),
            KernelKind::SingBox,
            BundledCase::NetworkChange,
        )
        .await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux Xray and Mihomo builds"]
    async fn official_xray_to_bundled_mihomo_wrong_choice_restores_source() -> TestResult {
        let (_dir, app) = fixture(KernelKind::Xray)?;
        bundled_activation(app.handle(), KernelKind::Xray, BundledCase::Drift).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux Xray and Mihomo builds"]
    async fn official_xray_to_bundled_mihomo_exit_restores_source() -> TestResult {
        let (_dir, app) = fixture(KernelKind::Xray)?;
        bundled_activation(app.handle(), KernelKind::Xray, BundledCase::Exit).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux Xray and Mihomo builds"]
    async fn official_bundled_settings_write_failure_restores_xray() -> TestResult {
        let (_dir, app) = fixture(KernelKind::Xray)?;
        rejected_commit(app.handle(), false).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux Xray and Mihomo builds"]
    async fn official_bundled_publication_rejection_restores_xray() -> TestResult {
        let (_dir, app) = fixture(KernelKind::Xray)?;
        rejected_commit(app.handle(), true).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux Xray and Mihomo builds"]
    async fn official_bundled_stale_and_busy_preserve_stream_and_allow_retry() -> TestResult {
        use crate::kernel::prepared::{native::ActivationFailure, Issue};
        use zephyr_kernel::recovery::Resume;
        use zephyr_kernel_install::recovery::Store;

        let (_dir, app) = fixture(KernelKind::Xray)?;
        let host = app.handle();
        let (receivers, original) = start_source(host, KernelKind::Xray).await?;
        let expected = serde_json::from_value(serde_json::to_value(original)?)?;
        let activate = || {
            profile::activate(
                host.clone(),
                "next.yaml".to_owned(),
                &expected,
                KernelKind::Mihomo,
                tauri::ipc::Channel::new(|_| Ok(())),
            )
        };
        let tunnel = source_stream(&receivers).await?;
        let paths = resolve_app_paths(host)?;
        let home = paths.app_data_dir.join("kernels");
        let target = paths.profiles_dir.join("next.yaml");
        let replacement = paths.profiles_dir.join(".replacement");
        let source = fs::read_to_string(&target)
            .map_err(|error| format!("target before stale admission: {}", error.kind()))?;
        fs::write(&replacement, source.replace("MATCH,Pick", "MATCH,REJECT"))?;
        assert!(host.manage(profile::AdmissionFault::default()));
        let fault = host.state::<profile::AdmissionFault>();
        *fault.replace.lock().unwrap() = Some((replacement, target.clone()));
        assert!(matches!(
            activate().await,
            Err(ActivationFailure::Blocked {
                reason: check::Blocked::State(Issue::Stale),
            })
        ));
        assert!(fault.replace.lock().unwrap().is_none());
        let state = host.state::<CoreState>();
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(original));
        fs::write(&target, source)?;
        let before = Store::acquire(&home)?.read()?;
        assert_eq!(before.resume(), Resume::Normal);
        fault.busy.store(true, std::sync::atomic::Ordering::Release);
        assert!(matches!(
            activate().await,
            Err(ActivationFailure::Blocked {
                reason: check::Blocked::State(Issue::Busy),
            })
        ));
        let after = Store::acquire(&home)?.read()?;
        assert_eq!(after.resume(), Resume::Normal);
        assert_eq!(after.active(), before.active());
        assert!(after.revision() > before.revision());
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(original));
        prove_stream(tunnel).await?;
        let Ok(HandoffResult::Observing { run }) = activate().await else {
            panic!("admission retry failed")
        };
        assert!(run.instance > original.instance);
        stable(host, &receivers, run, BundledCase::Stable).await
    }

    async fn rejected_commit(host: &tauri::AppHandle, reject_publication: bool) -> TestResult {
        let (receivers, original) = start_source(host, KernelKind::Xray).await?;
        let expected = serde_json::from_value(serde_json::to_value(original)?)?;
        let root = resolve_app_paths(host)?.app_data_dir;
        let home = root.join("kernels");
        wait_for_stable(&home).await?;
        let file = root.join("settings.json");
        if reject_publication {
            assert!(host.manage(profile::RejectBundledPublication::default()));
        } else {
            // Force the real atomic rename to fail even when running as root.
            if file.is_file() {
                fs::rename(&file, root.join("prior-settings.json"))?;
            }
            fs::create_dir(&file)?;
        }
        let outcome = profile::activate(
            host.clone(),
            "next.yaml".to_owned(),
            &expected,
            KernelKind::Mihomo,
            tauri::ipc::Channel::new(|_| Ok(())),
        )
        .await
        .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
        let HandoffResult::RolledBack { run } = outcome else {
            panic!("failed commit published the bundled target")
        };
        if reject_publication {
            assert!(host
                .state::<profile::RejectBundledPublication>()
                .0
                .load(std::sync::atomic::Ordering::Acquire));
            let saved: Settings = serde_json::from_slice(&fs::read(&file)?)?;
            assert_eq!(saved.last_config.as_deref(), Some("test.yaml"));
        } else {
            assert!(file.is_dir());
        }
        assert_eq!(
            host.state::<CoreState>().0.lock().unwrap().run_ref(),
            Some(run)
        );
        verify_restored(host, &receivers, original, KernelKind::Xray, &home).await?;
        if reject_publication {
            return stop_extension(host, &home);
        }
        fs::remove_dir(file)?;
        let prior = root.join("prior-settings.json");
        if prior.is_file() {
            fs::rename(prior, root.join("settings.json"))?;
        }
        let expected = serde_json::from_value(serde_json::to_value(run)?)?;
        let outcome = profile::activate(
            host.clone(),
            "next.yaml".to_owned(),
            &expected,
            KernelKind::Mihomo,
            tauri::ipc::Channel::new(|_| Ok(())),
        )
        .await
        .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
        let HandoffResult::Observing { run: retried } = outcome else {
            panic!("retry could not replace the failed target")
        };
        assert!(retried.instance > run.instance);
        stable(host, &receivers, retried, BundledCase::Stable).await
    }

    #[derive(Clone, Copy)]
    enum BundledCase {
        Global,
        Stable,
        NetworkChange,
        Drift,
        Exit,
    }

    struct Receivers {
        mixed: u16,
        first: TcpListener,
        second: TcpListener,
    }

    #[tokio::test]
    #[ignore = "requires Xvfb and pinned Linux kernels"]
    async fn official_clear_override_to_bundled() -> TestResult {
        let (dir, app) = fixture(KernelKind::SingBox)?;
        return_to_bundled(app.handle(), dir.path(), KernelKind::SingBox, false, false).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb and pinned Linux kernels"]
    async fn official_change_default_to_bundled() -> TestResult {
        let (dir, app) = fixture(KernelKind::Xray)?;
        return_to_bundled(app.handle(), dir.path(), KernelKind::Xray, false, false).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb and pinned Linux kernels"]
    async fn official_temporary_switch_to_bundled() -> TestResult {
        let (dir, app) = fixture(KernelKind::SingBox)?;
        return_to_bundled(app.handle(), dir.path(), KernelKind::SingBox, true, false).await
    }

    #[tokio::test]
    #[ignore = "requires Xvfb and pinned Linux kernels"]
    async fn official_clear_override_reverted_on_publication_failure() -> TestResult {
        let (dir, app) = fixture(KernelKind::SingBox)?;
        return_to_bundled(app.handle(), dir.path(), KernelKind::SingBox, false, true).await
    }

    async fn return_to_bundled(
        host: &tauri::AppHandle,
        dir: &std::path::Path,
        kind: KernelKind,
        temporary: bool,
        reject: bool,
    ) -> TestResult {
        use crate::core_manager::core::kernel_preference::{canonical_family, Change};
        let local = kind == KernelKind::SingBox;
        let (receivers, original) = cold_source(host, kind, local).await?;
        let tunnel = source_stream(&receivers).await?;
        let kernel = || host.state::<SettingsState>().0.lock().unwrap().kernel.kind;
        let paths = resolve_app_paths(host)?;
        let family = || canonical_family(&paths, "test.yaml");
        let before = (kernel(), family()?);
        let run = serde_json::from_value(serde_json::to_value(original)?)?;
        let target = KernelKind::Mihomo;
        let intent = if temporary {
            check::Intent::Switch { kind: target, run }
        } else {
            check::Intent::Preference {
                run,
                change: if local {
                    Change::ClearOverride {
                        profile: "test.yaml".to_owned(),
                    }
                } else {
                    Change::SetDefault { kind: target }
                },
            }
        };
        let ready = check::preflight(host.clone(), intent, tauri::ipc::Channel::new(|_| Ok(())))
            .await
            .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
        assert_eq!(ready.kind, target);
        assert_eq!(
            serde_json::to_value(&ready)?["managed"]["intent"],
            "activate"
        );
        let id = Uuid::parse_str(&ready.plan_id)?;
        let handle = host.clone();
        let plan = tokio::task::spawn_blocking(move || Switch::prepare(&handle, id, |_| true))
            .await?
            .map_err(|error| io::Error::other(format!("prepare {error:?}")))?;
        assert_eq!((kernel(), family()?), before);
        prove_stream(tunnel).await?;
        if reject {
            assert!(host.manage(profile::RejectBundledPublication::default()));
        }
        let handle = host.clone();
        let outcome = tokio::task::spawn_blocking(move || plan.run(&handle))
            .await?
            .map_err(|error| io::Error::other(format!("run {error:?}")))?;
        let state = host.state::<CoreState>();
        let home = dir.join("kernels");
        if reject {
            assert!(matches!(outcome, HandoffResult::RolledBack { .. }));
            assert_eq!((kernel(), family()?), before);
            verify_restored(host, &receivers, original, kind, &home).await?;
            return stop_extension(host, &home);
        }
        let HandoffResult::Observing { run } = outcome else {
            panic!("unexpected rollback")
        };
        assert_ne!(run, original);
        assert_eq!(state.0.lock().unwrap().kernel(), target);
        assert_eq!(
            (kernel(), family()?),
            if temporary { before } else { (target, None) }
        );
        delivered(receivers.mixed, b"one.invalid", &receivers.first)
            .await
            .map_err(io::Error::other)?;
        tokio::time::timeout(Duration::from_secs(30), async {
            while startup::require_ordinary(host).is_err() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await?;
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
        state
            .0
            .lock()
            .unwrap()
            .take_process()
            .ok_or("retired")?
            .terminate()?;
        Ok(())
    }

    async fn start_source(
        host: &tauri::AppHandle,
        kind: KernelKind,
    ) -> Result<(Receivers, RunRef), Box<dyn std::error::Error>> {
        cold_source(host, kind, false).await
    }

    async fn cold_source(
        host: &tauri::AppHandle,
        kind: KernelKind,
        override_source: bool,
    ) -> Result<(Receivers, RunRef), Box<dyn std::error::Error>> {
        use crate::core_manager::core::core_process::user_stop_count;
        startup::wait_for_ordinary(host).await?;
        init_prism(host).await?;
        let paths = resolve_app_paths(host)?;
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        fs::copy(
            Path::new(&releases).join("mihomo"),
            paths
                .core_dir
                .join(crate::core_manager::core::core_process::core_binary_name()),
        )?;
        let first = TcpListener::bind("127.0.0.1:0").await?;
        let second = TcpListener::bind("127.0.0.1:0").await?;
        let mixed = TcpListener::bind("127.0.0.1:0").await?.local_addr()?.port();
        let previous = selector_source(
            mixed,
            first.local_addr()?.port(),
            second.local_addr()?.port(),
        );
        let next = previous.replace("'MATCH,Pick'", "'NETWORK,UDP,REJECT','MATCH,Pick'");
        // Explicitly reject UDP for this build's TCP-only selector.
        let source = if kind == KernelKind::SingBox {
            &next
        } else {
            &previous
        };
        fs::write(paths.profiles_dir.join("test.yaml"), source)?;
        fs::write(paths.profiles_dir.join("next.yaml"), &next)?;
        let metadata = paths.profiles_dir.join("metadata.json");
        let (name, choice, default) = if override_source {
            ("test.yaml", kind, KernelKind::Mihomo)
        } else {
            ("next.yaml", KernelKind::Mihomo, kind)
        };
        fs::write(
            metadata,
            serde_json::to_vec(&serde_json::json!({"configs": {(name): {"kernel": choice}}}))?,
        )?;

        let settings = host.state::<SettingsState>();
        settings.0.lock().unwrap().kernel.kind = default;
        settings.0.lock().unwrap().last_proxy_selection.insert(
            "next.yaml".to_owned(),
            r#"{"group":"Pick","node":"aa"}"#.to_owned(),
        );
        let original = profile::start(host.clone(), "test.yaml".to_owned(), user_stop_count())
            .await
            .map_err(|issue| io::Error::other(format!("initial {issue:?}")))?
            .run
            .ok_or("no initial run")?;
        delivered(mixed, b"one.invalid", &first)
            .await
            .map_err(io::Error::other)?;

        let selection = settings.0.lock().unwrap().kernel;
        let session = serde_json::to_value(crate::kernel::commands::Session::snapshot(
            &host.state::<CoreState>().0.lock().unwrap(),
            selection,
        ))?;
        assert_eq!(session["activeConfig"], "test.yaml");
        assert_eq!(session["info"]["canUndoSwitch"], false);
        assert_eq!(
            session["info"]["handoffTargets"],
            serde_json::json!(["mihomo"])
        );
        assert!(session["info"]["activationTargets"]
            .as_array()
            .is_some_and(|targets| targets.iter().any(|k| k == "mihomo")));

        Ok((
            Receivers {
                mixed,
                first,
                second,
            },
            original,
        ))
    }

    async fn rejected(
        host: &tauri::AppHandle,
        receivers: &Receivers,
        original: RunRef,
    ) -> TestResult {
        let expected = serde_json::from_value(serde_json::to_value(original)?)?;
        assert!(profile::activate(
            host.clone(),
            "next.yaml".to_owned(),
            &expected,
            KernelKind::Mihomo,
            tauri::ipc::Channel::new(|_| Ok(())),
        )
        .await
        .is_err());
        let state = host.state::<CoreState>();
        let settings = host.state::<SettingsState>();
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(original));
        assert_eq!(
            settings.0.lock().unwrap().last_config.as_deref(),
            Some("test.yaml")
        );
        delivered(receivers.mixed, b"one.invalid", &receivers.first)
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }

    async fn source_stream(
        receivers: &Receivers,
    ) -> io::Result<(tokio::net::TcpStream, tokio::net::TcpStream)> {
        // connected already verifies a 42/43 exchange on the selected SOCKS
        // route. Leave both directions drained for prove_stream's next marker.
        crate::kernel::supervisor::routed::tests::connected(
            receivers.mixed,
            b"one.invalid",
            &receivers.first,
        )
        .await
        .map_err(io::Error::other)
    }

    async fn check_conflicts(
        host: &tauri::AppHandle,
        receivers: &Receivers,
        original: RunRef,
    ) -> TestResult {
        let tunnel = source_stream(receivers).await?;
        let paths = resolve_app_paths(host)?;
        let path = paths.profiles_dir.join("next.yaml");
        let next = fs::read(&path)?;
        fs::write(&path, "rules: [")?;
        rejected(host, receivers, original).await?;
        let alias = format!(
            "mixed-port: {}\nmode: global\nproxies: [{{name: aa, type: direct}}]\nproxy-groups: [{{name: Pick, type: select, proxies: [aa]}}]\nrules: ['MATCH,Pick']\n",
            receivers.mixed
        );
        fs::write(&path, alias)?;
        rejected(host, receivers, original).await?;
        let occupied = TcpListener::bind("127.0.0.1:0").await?;
        let conflict = selector_source(
            occupied.local_addr()?.port(),
            receivers.first.local_addr()?.port(),
            receivers.second.local_addr()?.port(),
        );
        fs::write(&path, conflict)?;
        rejected(host, receivers, original).await?;
        drop(occupied);
        fs::write(path, next)?;
        let draft = paths.core_dir.join("run_config.yaml");
        fs::write(&draft, b"# unapplied draft\n")?;
        rejected(host, receivers, original).await?;
        assert!(fs::read(&draft)? == b"# unapplied draft\n");
        fs::remove_file(&draft)?;
        prove_stream(tunnel).await?;
        Ok(())
    }

    async fn bundled_activation(
        host: &tauri::AppHandle,
        kind: KernelKind,
        case: BundledCase,
    ) -> TestResult {
        let override_source = matches!(case, BundledCase::Stable | BundledCase::NetworkChange);
        let (receivers, original) = cold_source(host, kind, override_source).await?;
        let default = host.state::<SettingsState>().0.lock().unwrap().kernel;
        if matches!(case, BundledCase::Global) {
            let path = resolve_app_paths(host)?.profiles_dir.join("next.yaml");
            let text = fs::read_to_string(&path)?.replace("mode: rule", "mode: global");
            fs::write(path, text)?;
        } else {
            check_conflicts(host, &receivers, original).await?;
        }
        let expected = serde_json::from_value(serde_json::to_value(original)?)?;
        let state = host.state::<CoreState>();
        let settings = host.state::<SettingsState>();
        let outcome = profile::activate(
            host.clone(),
            "next.yaml".to_owned(),
            &expected,
            KernelKind::Mihomo,
            tauri::ipc::Channel::new(|_| Ok(())),
        )
        .await
        .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
        let HandoffResult::Observing { run } = outcome else {
            panic!("bundled target failed to activate")
        };
        assert_ne!(run, original);
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
        assert_eq!(state.0.lock().unwrap().kernel(), KernelKind::Mihomo);
        assert_eq!(settings.0.lock().unwrap().kernel, default);
        assert!(startup::require_ordinary(host).is_err());
        assert_eq!(
            settings.0.lock().unwrap().last_config.as_deref(),
            Some("next.yaml")
        );
        delivered(receivers.mixed, b"one.invalid", &receivers.second)
            .await
            .map_err(io::Error::other)?;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), receivers.first.accept())
                .await
                .is_err()
        );

        match case {
            BundledCase::Drift | BundledCase::Exit => {
                rollback(host, &receivers, run, kind, case).await
            }
            BundledCase::Global => {
                crate::kernel::supervisor::routed::tests::no_bypass(
                    receivers.mixed,
                    &receivers.second,
                )
                .await
                .map_err(io::Error::other)?;
                stable(host, &receivers, run, case).await
            }
            BundledCase::Stable | BundledCase::NetworkChange => {
                stable(host, &receivers, run, case).await
            }
        }
    }

    async fn rollback(
        host: &tauri::AppHandle,
        receivers: &Receivers,
        run: RunRef,
        kind: KernelKind,
        case: BundledCase,
    ) -> TestResult {
        let paths = resolve_app_paths(host)?;
        let home = paths.app_data_dir.join("kernels");
        let state = host.state::<CoreState>();
        if matches!(case, BundledCase::Drift) {
            use crate::kernel::supervisor::bundled;
            let capture =
                bundled::Capture::read(&state.0.lock().unwrap()).ok_or("missing target")?;
            let exe = paths
                .core_dir
                .join(crate::core_manager::core::core_process::core_binary_name());
            let proof = capture.verify(&paths.core_dir, &exe, &|| true)?;
            bundled::tests::write(
                &proof,
                &zephyr_kernel::ClashRequest::select("Pick", "a"),
                tokio::time::Instant::now() + Duration::from_secs(3),
            )
            .await?;
        } else {
            // Hold admission so both readers see the failed trial before
            // the observer can claim it and publish the restored source.
            let guard = crate::core_manager::core::CORE_START_LOCK.lock().await;
            crate::kernel::supervisor::extension_tests::crash_foreground(&state.0, run, false)?;
            tokio::time::timeout(Duration::from_secs(2), async {
                while crate::core_manager::core::core_process::get_core_uptime(host.clone())
                    .await?
                    .is_some()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok::<(), String>(())
            })
            .await??;
            assert!(crate::speed_test::held_port(host).is_none());
            assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
            drop(guard);
        }
        verify_restored(host, receivers, run, kind, &home).await?;
        stop_extension(host, &home)
    }

    async fn verify_restored(
        host: &tauri::AppHandle,
        receivers: &Receivers,
        run: RunRef,
        kind: KernelKind,
        home: &Path,
    ) -> TestResult {
        let state = host.state::<CoreState>();
        let settings = host.state::<SettingsState>();
        wait_for_stable(home).await?;
        let rendered = resolve_app_paths(host)?.core_dir.join("run_config.yaml");
        assert!(!rendered.try_exists()?);
        assert_eq!(state.0.lock().unwrap().kernel(), kind);
        assert!(state
            .0
            .lock()
            .unwrap()
            .run_ref()
            .is_some_and(|restored| restored.instance > run.instance));
        assert_eq!(
            settings.0.lock().unwrap().last_config.as_deref(),
            Some("test.yaml")
        );
        assert!(startup::require_ordinary(host).is_err());
        delivered(receivers.mixed, b"one.invalid", &receivers.first)
            .await
            .map_err(io::Error::other)?;
        Ok(())
    }

    async fn stable(
        host: &tauri::AppHandle,
        receivers: &Receivers,
        run: RunRef,
        case: BundledCase,
    ) -> TestResult {
        let paths = resolve_app_paths(host)?;
        let home = paths.app_data_dir.join("kernels");
        let state = host.state::<CoreState>();
        if matches!(case, BundledCase::NetworkChange) {
            tokio::time::sleep(Duration::from_secs(3)).await;
            crate::kernel::supervisor::network::invalidate();
        }
        let since = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(30), async {
            while startup::require_ordinary(host).is_err() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await?;
        if matches!(case, BundledCase::NetworkChange) {
            assert!(since.elapsed() >= Duration::from_secs(10));
        }
        assert_eq!(state.0.lock().unwrap().run_ref(), Some(run));
        assert!(zephyr_kernel_install::recovery::Store::acquire(&home)?
            .read()?
            .active()
            .is_none());
        let content = fs::read(paths.core_dir.join("run_config.yaml"))
            .map_err(|error| format!("published config after stable handoff: {}", error.kind()))?;
        let accepted = state
            .0
            .lock()
            .unwrap()
            .profile_input()
            .ok_or("unconfirmed target")?;
        assert!(content == accepted.delivered().as_bytes());
        if matches!(case, BundledCase::Global) {
            assert_eq!(
                zephyr_kernel::mihomo::profile_mode(accepted.delivered()),
                Some(zephyr_kernel::control::Mode::Global)
            );
        }
        delivered(receivers.mixed, b"one.invalid", &receivers.second)
            .await
            .map_err(io::Error::other)?;
        let child = state.0.lock().unwrap().take_process().ok_or("retired")?;
        child.terminate()?;
        Ok(())
    }
}
