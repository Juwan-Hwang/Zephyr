use super::*;
use crate::core_manager::core::subscription::FailMetadataOnce;
use crate::{
    core_manager::core::subscription_scheduler::{trigger_auto_update, SchedulerState},
    kernel::{
        commands::ExpectedRun,
        prepared::{refresh, RefreshRequest, RefreshStatus},
    },
};
use std::sync::Arc;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

mod recovery;
mod selection;

async fn fail_metadata(host: &tauri::AppHandle, next: &str) -> TestResult {
    use std::{os::unix::fs::MetadataExt as _, sync::atomic::Ordering};
    let profiles = resolve_app_paths(host)?.profiles_dir;
    let profile = profiles.join("test.yaml");
    let bytes = fs::read(&profile)?;
    let inode = fs::metadata(&profile)?.ino();
    let old = refresh::Target::capture(host, "test.yaml").await?.unwrap();
    let grant = refresh::ScheduledSave::new(Some(&old));
    assert!(host.manage(FailMetadataOnce(true.into())));
    download_expect(host, next, 0).await?;
    assert!(!host.state::<FailMetadataOnce>().0.load(Ordering::SeqCst));
    assert_eq!(fs::read(&profile)?, bytes);
    assert_ne!(fs::metadata(&profile)?.ino(), inode);
    assert!(grant
        .prepare(host, &profiles, "test.yaml", [7; 32])
        .is_err());
    assert!(refresh::Target::capture(host, "test.yaml").await?.is_some());
    for entry in fs::read_dir(profiles)? {
        assert!(!entry?.file_name().as_encoded_bytes().starts_with(b".sub-"));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernels"]
async fn official_metadata_rollback_allows_retry_but_not_external_replacement() -> TestResult {
    let (dir, app) = fixture(KernelKind::SingBox)?;
    let host = app.handle();
    let (receivers, original) = start_source(host, KernelKind::SingBox).await?;
    let home = dir.path().join("kernels");
    wait_for_stable(&home).await?;
    assert!(host.manage(Arc::new(SchedulerState::new())));
    let tunnel = source_stream(&receivers).await?;
    let profiles = resolve_app_paths(host)?.profiles_dir;
    let profile = profiles.join("test.yaml");
    let next = fs::read_to_string(&profile)?
        .replace("'MATCH,Pick'", "'DOMAIN,two.invalid,aa','MATCH,Pick'");
    fail_metadata(host, &next).await?;
    let run = serde_json::from_value(serde_json::to_value(original)?)?;
    assert!(refresh::control(host.clone(), &run, RefreshRequest::Status)
        .await
        .unwrap()
        .is_none());
    download(host, &next).await?;
    let first = pending(host, &run).await?;
    download(host, &next.replace("[a, aa]", "[aa, a]")).await?;
    assert_ne!(pending(host, &run).await?.operation, first.operation);
    let external = profiles.join("external");
    fs::copy(&profile, &external)?;
    fs::rename(external, profile)?;
    assert!(refresh::Target::capture(host, "test.yaml").await.is_err());
    prove_stream(tunnel).await?;
    stop_extension(host, &home)
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernels"]
async fn official_subscription_waits_for_idle() -> TestResult {
    let (dir, app) = fixture(KernelKind::SingBox)?;
    scheduled(app.handle(), KernelKind::SingBox, dir.path()).await
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernels"]
async fn official_scheduled_save_rejects_activation_during_download() -> TestResult {
    let (dir, app) = fixture(KernelKind::SingBox)?;
    let host = app.handle();
    let name = "test.yaml";
    let captured = refresh::Target::capture(host, name).await?;
    assert!(captured.is_none());
    let save = refresh::ScheduledSave::new(captured.as_ref());
    let (receivers, _) = start_source(host, KernelKind::SingBox).await?;
    let home = dir.path().join("kernels");
    wait_for_stable(&home).await?;
    let profiles = resolve_app_paths(host)?.profiles_dir;
    assert!(save.prepare(host, &profiles, name, [7; 32]).is_err());
    delivered(receivers.mixed, b"one.invalid", &receivers.first)
        .await
        .map_err(io::Error::other)?;
    stop_extension(host, &home)
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernels"]
async fn official_subscription_defers_until_explicit_apply() -> TestResult {
    let (dir, app) = fixture(KernelKind::Xray)?;
    scheduled(app.handle(), KernelKind::Xray, dir.path()).await
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernels"]
async fn official_subscription_deferral_survives_primary_restart() -> TestResult {
    let (dir, app) = fixture(KernelKind::Xray)?;
    let host = app.handle();
    let (receivers, original) = start_source(host, KernelKind::Xray).await?;
    let home = dir.path().join("kernels");
    wait_for_stable(&home).await?;
    assert!(host.manage(Arc::new(SchedulerState::new())));
    let old = serde_json::from_value(serde_json::to_value(original)?)?;
    let profile = resolve_app_paths(host)?.profiles_dir.join("test.yaml");
    let next = fs::read_to_string(profile)?
        .replace("'MATCH,Pick'", "'DOMAIN,two.invalid,aa','MATCH,Pick'");
    download(host, &next).await?;
    let first = pending(host, &old).await?;
    defer(host, &old, &first).await;
    fail_metadata(host, &next.replace("[a, aa]", "[aa, a]")).await?;
    assert_eq!(pending(host, &old).await?.operation, first.operation);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let state = host.state::<CoreState>();
    crash_extension(&state.0, original)?;
    let replacement = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let current = state.0.lock().unwrap().run_ref();
            if let Some(run) = current.filter(|run| run.instance > original.instance) {
                break run;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await?;
    wait_for_stable(&home).await?;
    let current = serde_json::from_value(serde_json::to_value(replacement)?)?;
    let restored = pending(host, &current).await?;
    assert_eq!(restored.operation, first.operation);
    assert!(restored.deferred && restored.seconds >= 2);
    download(host, &next).await?;
    let repeated = pending(host, &current).await?;
    assert_eq!(repeated.operation, first.operation);
    assert!(repeated.deferred && repeated.seconds >= restored.seconds);
    for command in [
        RefreshRequest::Apply(first.operation),
        RefreshRequest::Defer(first.operation),
    ] {
        assert!(refresh::control(host.clone(), &old, command).await.is_err());
    }
    delivered(receivers.mixed, b"two.invalid", &receivers.first)
        .await
        .map_err(io::Error::other)?;
    refresh::control(
        host.clone(),
        &current,
        RefreshRequest::Apply(first.operation),
    )
    .await
    .map_err(|issue| io::Error::other(format!("apply {issue:?}")))?;
    wait_for_stable(&home).await?;
    assert_ne!(state.0.lock().unwrap().run_ref(), Some(replacement));
    delivered(receivers.mixed, b"one.invalid", &receivers.first)
        .await
        .map_err(io::Error::other)?;
    delivered(receivers.mixed, b"two.invalid", &receivers.second)
        .await
        .map_err(io::Error::other)?;
    stop_extension(host, &home)
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernels"]
async fn official_subscription_preserves_temporary_switch() -> TestResult {
    let (dir, app) = fixture(KernelKind::SingBox)?;
    let host = app.handle();
    startup::wait_for_ordinary(host).await?;
    init_prism(host).await?;
    let paths = resolve_app_paths(host)?;
    let first = TcpListener::bind("127.0.0.1:0").await?;
    let second = TcpListener::bind("127.0.0.1:0").await?;
    let core = switch_fixture(&paths.core_dir, 1, false, first.local_addr()?.port()).await?;
    let mixed = core.last_proxy_endpoint().ok_or("missing endpoint")?.port;
    let profile = core.profile_input().ok_or("missing profile")?;
    let source = profile.profile.as_ref().ok_or("missing original")?;
    fs::write(
        paths.profiles_dir.join(&source.name),
        source.original.as_bytes(),
    )?;
    let run = serde_json::from_value(serde_json::to_value(core.run_ref().ok_or("missing run")?)?)?;
    let state = host.state::<CoreState>();
    *state.0.lock().unwrap() = core;
    let ready = check::preflight(
        host.clone(),
        check::Intent::Switch {
            kind: KernelKind::SingBox,
            run,
        },
        tauri::ipc::Channel::new(|_| Ok(())),
    )
    .await
    .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
    let id = Uuid::parse_str(&ready.plan_id)?;
    let handle = host.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let plan = Switch::prepare(&handle, id, |_| true)
            .map_err(|error| io::Error::other(format!("prepare {error:?}")))?;
        plan.run(&handle)
            .map_err(|error| io::Error::other(format!("switch {error:?}")))
    })
    .await??;
    let HandoffResult::Observing { run } = outcome else {
        return Err("temporary switch rolled back".into());
    };
    let home = dir.path().join("kernels");
    wait_for_stable(&home).await?;
    assert!(host.manage(Arc::new(SchedulerState::new())));
    let expected = serde_json::from_value(serde_json::to_value(run)?)?;
    let next = source
        .original
        .replacen(
            "proxies: [",
            &format!(
                "proxies: [{{name: Extra, type: socks5, server: 127.0.0.1, port: {}}},",
                second.local_addr()?.port()
            ),
            1,
        )
        .replace("'MATCH,Route'", "'DOMAIN,one.invalid,Extra','MATCH,Route'");
    download(host, &next).await?;
    let actual = pending(host, &expected).await?;
    refresh::control(
        host.clone(),
        &expected,
        RefreshRequest::Apply(actual.operation),
    )
    .await
    .map_err(|issue| io::Error::other(format!("apply temporary {issue:?}")))?;
    wait_for_stable(&home).await?;
    assert_eq!(
        host.state::<SettingsState>().0.lock().unwrap().kernel.kind,
        KernelKind::Mihomo
    );
    assert_eq!(state.0.lock().unwrap().kernel(), KernelKind::SingBox);
    assert_ne!(state.0.lock().unwrap().run_ref(), Some(run));
    delivered(mixed, b"one.invalid", &second)
        .await
        .map_err(io::Error::other)?;
    stop_extension(host, &home)
}

async fn download(host: &tauri::AppHandle, text: &str) -> TestResult {
    download_expect(host, text, 1).await
}

async fn download_expect(host: &tauri::AppHandle, text: &str, count: usize) -> TestResult {
    let paths = resolve_app_paths(host)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/profile", listener.local_addr()?);
    fs::write(
        paths.profiles_dir.join("metadata.json"),
        serde_json::to_vec(&serde_json::json!({
            "configs": {"test.yaml": {"auto_update_interval": 1, "fetch_as": "clashOnly", "url": url}}
        }))?,
    )?;
    let server = async {
        let (mut stream, _) = listener.accept().await?;
        let mut request = [0; 4096];
        let mut used = 0;
        while !request[..used].windows(4).any(|part| part == b"\r\n\r\n") {
            let read = stream.read(&mut request[used..]).await?;
            assert!(read > 0);
            used += read;
        }
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/yaml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
        stream.write_all(response.as_bytes()).await
    };
    let update = async {
        let result = Box::pin(trigger_auto_update(
            host.clone(),
            host.state::<Arc<SchedulerState>>(),
        ))
        .await
        .map_err(io::Error::other)?;
        assert_eq!(result, count, "unexpected scheduled save count");
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(25), async {
        tokio::try_join!(server, update)
    })
    .await??;
    Ok(())
}

async fn pending(host: &tauri::AppHandle, expected: &ExpectedRun) -> io::Result<RefreshStatus> {
    refresh::control(host.clone(), expected, RefreshRequest::Status)
        .await
        .map_err(|issue| io::Error::other(format!("status {issue:?}")))?
        .ok_or_else(|| io::Error::other("missing scheduled refresh"))
}

async fn defer(host: &tauri::AppHandle, expected: &ExpectedRun, first: &RefreshStatus) {
    let request = RefreshRequest::Defer(first.operation);
    let held = refresh::control(host.clone(), expected, request)
        .await
        .unwrap()
        .unwrap();
    assert!(held.deferred);
}

async fn repeat_update(
    host: &tauri::AppHandle,
    kind: KernelKind,
    expected: &ExpectedRun,
) -> TestResult {
    let profile = resolve_app_paths(host)?.profiles_dir.join("test.yaml");
    let next = fs::read_to_string(profile)?
        .replace("[a, aa]", "[aa, a]")
        .replace("'MATCH,Pick'", "'DOMAIN,two.invalid,aa','MATCH,Pick'");
    download(host, &next).await?;
    let first = pending(host, expected).await?;
    assert!(!first.deferred);
    if kind == KernelKind::Xray {
        defer(host, expected, &first).await;
    }
    download(host, &next).await?;
    assert_eq!(pending(host, expected).await?.operation, first.operation);
    Ok(())
}

async fn scheduled(host: &tauri::AppHandle, kind: KernelKind, dir: &Path) -> TestResult {
    let (receivers, original) = start_source(host, kind).await?;
    let home = dir.join("kernels");
    wait_for_stable(&home).await?;
    assert!(host.manage(Arc::new(SchedulerState::new())));
    let expected = serde_json::from_value(serde_json::to_value(original)?)?;
    let state = host.state::<CoreState>();
    let current = || state.0.lock().unwrap().run_ref();
    let tunnel = source_stream(&receivers).await?;
    repeat_update(host, kind, &expected).await?;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(current(), Some(original));
    let latest = pending(host, &expected).await?;
    assert!(latest.seconds >= 6);
    assert_eq!(latest.deferred, kind == KernelKind::Xray);
    prove_stream(tunnel).await?;
    if latest.deferred {
        refresh::control(
            host.clone(),
            &expected,
            RefreshRequest::Apply(latest.operation),
        )
        .await
        .map_err(|issue| io::Error::other(format!("apply {issue:?}")))?;
    }
    tokio::time::timeout(Duration::from_secs(45), async {
        while current().is_none_or(|run| run.instance <= original.instance) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await?;
    wait_for_stable(&home).await?;
    assert!(refresh::control(
        host.clone(),
        &expected,
        RefreshRequest::Apply(latest.operation)
    )
    .await
    .is_err());
    delivered(receivers.mixed, b"one.invalid", &receivers.first)
        .await
        .map_err(io::Error::other)?;
    delivered(receivers.mixed, b"two.invalid", &receivers.second)
        .await
        .map_err(io::Error::other)?;
    stop_extension(host, &home)
}
