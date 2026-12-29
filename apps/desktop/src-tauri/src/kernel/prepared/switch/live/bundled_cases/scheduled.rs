use super::*;
use crate::{
    core_manager::core::subscription_scheduler::{trigger_auto_update, SchedulerState},
    kernel::{
        commands::ExpectedRun,
        prepared::{refresh, RefreshRequest, RefreshStatus},
    },
};
use std::sync::Arc;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernels"]
async fn official_subscription_waits_for_idle() -> TestResult {
    let (dir, app) = fixture(KernelKind::SingBox)?;
    scheduled(app.handle(), KernelKind::SingBox, dir.path()).await
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux kernels"]
async fn official_subscription_defers_until_explicit_apply() -> TestResult {
    let (dir, app) = fixture(KernelKind::Xray)?;
    scheduled(app.handle(), KernelKind::Xray, dir.path()).await
}

async fn download(host: &tauri::AppHandle, text: &str) -> TestResult {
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
    let update = trigger_auto_update(host.clone(), host.state::<Arc<SchedulerState>>());
    let (sent, updated) = tokio::time::timeout(Duration::from_secs(25), async {
        tokio::join!(server, update)
    })
    .await?;
    sent?;
    assert_eq!(updated?, 1);
    Ok(())
}

async fn pending(host: &tauri::AppHandle, expected: &ExpectedRun) -> io::Result<RefreshStatus> {
    refresh::control(host.clone(), expected, RefreshRequest::Status)
        .await
        .map_err(|issue| io::Error::other(format!("status {issue:?}")))?
        .ok_or_else(|| io::Error::other("missing scheduled refresh"))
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
    let profile = resolve_app_paths(host)?.profiles_dir.join("test.yaml");
    let next = fs::read_to_string(profile)?.replace("[a, aa]", "[aa, a]");
    download(host, &next).await?;
    let first = pending(host, &expected).await?;
    assert!(!first.deferred);
    if kind == KernelKind::Xray {
        let request = RefreshRequest::Defer(first.operation);
        let held = refresh::control(host.clone(), &expected, request)
            .await
            .unwrap()
            .unwrap();
        assert!(held.deferred);
    }
    download(host, &next).await?;
    assert_eq!(pending(host, &expected).await?.operation, first.operation);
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
    delivered(receivers.mixed, b"one.invalid", &receivers.second)
        .await
        .map_err(io::Error::other)?;
    stop_extension(host, &home)
}
