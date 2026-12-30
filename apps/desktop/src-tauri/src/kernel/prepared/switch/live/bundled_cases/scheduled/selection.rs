use super::*;
use crate::kernel::prepared::Issue;

async fn changed_endpoint(host: &tauri::AppHandle, home: &Path, kind: KernelKind) -> TestResult {
    let (receivers, run) = start_source(host, kind).await?;
    wait_for_stable(home).await?;
    assert!(host.manage(Arc::new(SchedulerState::new())));
    let expected = serde_json::from_value(serde_json::to_value(run)?)?;
    let tunnel = source_stream(&receivers).await?;
    let replacement = TcpListener::bind("127.0.0.1:0").await?;
    let file = resolve_app_paths(host)?.profiles_dir.join("test.yaml");
    let text = fs::read_to_string(file)?.replace(
        &format!("port: {}}}", receivers.first.local_addr()?.port()),
        &format!("port: {}}}", replacement.local_addr()?.port()),
    );
    download(host, &text).await?;
    let operation = pending(host, &expected).await?.operation;
    let result = refresh::control(host.clone(), &expected, RefreshRequest::Apply(operation)).await;
    assert!(matches!(result, Err(Issue::Selection)));
    let held = pending(host, &expected).await?;
    assert!(held.deferred && held.operation == operation);
    assert_eq!(
        host.state::<CoreState>().0.lock().unwrap().run_ref(),
        Some(run)
    );
    prove_stream(tunnel).await?;
    delivered(receivers.mixed, b"one.invalid", &receivers.first)
        .await
        .map_err(io::Error::other)?;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), replacement.accept())
            .await
            .is_err()
    );
    stop_extension(host, home)
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux sing-box"]
async fn official_singbox_holds_changed_endpoint() -> TestResult {
    let (dir, app) = fixture(KernelKind::SingBox)?;
    changed_endpoint(
        app.handle(),
        &dir.path().join("kernels"),
        KernelKind::SingBox,
    )
    .await
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux Xray"]
async fn official_xray_holds_changed_endpoint() -> TestResult {
    let (dir, app) = fixture(KernelKind::Xray)?;
    changed_endpoint(app.handle(), &dir.path().join("kernels"), KernelKind::Xray).await
}

#[tokio::test]
#[ignore = "requires Xvfb, isolated XDG_DATA_HOME and pinned Linux Xray"]
async fn official_xray_keeps_manual_choice_after_rules_change() -> TestResult {
    let (dir, app) = fixture(KernelKind::Xray)?;
    let host = app.handle();
    let home = dir.path().join("kernels");
    let (receivers, original) = start_source(host, KernelKind::Xray).await?;
    wait_for_stable(&home).await?;
    let ready = check::preflight(
        host.clone(),
        check::Intent::Select {
            run: serde_json::from_value(serde_json::to_value(original)?)?,
            group: 0,
            member: 1,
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
            .map_err(|error| io::Error::other(format!("selection {error:?}")))
    })
    .await??;
    let HandoffResult::Observing { run } = outcome else {
        return Err("selection rolled back".into());
    };
    wait_for_stable(&home).await?;
    delivered(receivers.mixed, b"one.invalid", &receivers.second)
        .await
        .map_err(io::Error::other)?;
    let expected = serde_json::from_value(serde_json::to_value(run)?)?;
    assert!(host.manage(Arc::new(SchedulerState::new())));
    let file = resolve_app_paths(host)?.profiles_dir.join("test.yaml");
    let next =
        fs::read_to_string(file)?.replace("'MATCH,Pick'", "'DOMAIN,two.invalid,a','MATCH,Pick'");
    download(host, &next).await?;
    let operation = pending(host, &expected).await?.operation;
    refresh::control(host.clone(), &expected, RefreshRequest::Apply(operation))
        .await
        .map_err(|issue| io::Error::other(format!("apply {issue:?}")))?;
    wait_for_stable(&home).await?;
    delivered(receivers.mixed, b"one.invalid", &receivers.second)
        .await
        .map_err(io::Error::other)?;
    delivered(receivers.mixed, b"two.invalid", &receivers.first)
        .await
        .map_err(io::Error::other)?;
    stop_extension(host, &home)
}
