//! With an actual mihomo controller, adopt the temporary GLOBAL selection
//! while the subscription downloader has released its mode guard.
use super::{
    get_mihomo_proxy_group_at, mihomo_base_api, mode_at, notify_user_mode_changed,
    notify_user_node_changed, read_global_mode_restore_marker, reconcile_global_mode_restore,
    restore_core_state, set_mihomo_mode, set_mihomo_proxy_group_at,
    write_global_mode_restore_marker, AppHandle, CoreState, Duration, ModeRestoreGuard,
    ReconcileResult, RestoreOrigin, GLOBAL_FALLBACK_ACTIVE, GLOBAL_MODE_LOCK,
};
use std::sync::atomic::Ordering;
use tauri::Manager as _;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::timeout,
};

pub(crate) async fn adoption(
    app: &AppHandle,
    mixed: u16,
    proxy: &TcpListener,
    direct: &TcpListener,
) -> Result<(), Box<dyn std::error::Error>> {
    let controller = mihomo_base_api(app).ok_or("missing controller")?;
    let mut origin = RestoreOrigin::capture(controller.run);
    origin.mode_switched = true;
    assert_eq!(
        get_mihomo_proxy_group_at(&controller, "GLOBAL")
            .await
            .as_deref(),
        Some("DIRECT")
    );
    write_global_mode_restore_marker(
        app,
        origin,
        Some("rule"),
        Some("DIRECT"),
        Some("Other"),
        true,
    )?;
    let saved = read_global_mode_restore_marker(app).ok_or("missing restore marker")?;
    set_mihomo_proxy_group_at(&controller, "GLOBAL", "Other")
        .await
        .unwrap();
    set_mihomo_mode(&controller, "global")
        .await
        .ok_or("global")?;
    notify_user_mode_changed();
    let state = app.state::<CoreState>();
    // Force both cleanup attempts to miss a valid mode response. A mode-only
    // change must still preserve the operation's original node generation.
    state
        .0
        .lock()
        .unwrap()
        .set_last_secret("test rejection".to_owned());
    let mut pending = ModeRestoreGuard {
        app: app.clone(),
        orig_mode: Some("rule".to_owned()),
        orig_global_now: Some("DIRECT".to_owned()),
        candidate_node: Some("Other".to_owned()),
        lock_guard: Some(GLOBAL_MODE_LOCK.clone().lock_owned().await),
        origin,
        switch_dispatched: true,
    };
    GLOBAL_FALLBACK_ACTIVE.store(true, Ordering::SeqCst);
    restore_core_state(
        app,
        &mut pending.orig_global_now,
        &mut pending.orig_mode,
        pending.candidate_node.as_deref(),
        None,
        false,
        origin,
    )
    .await;
    let partial = read_global_mode_restore_marker(app).ok_or("missing partial marker")?;
    assert!(partial.mode_switched && partial.orig_mode.is_none());
    assert_eq!(partial.mode_generation, saved.mode_generation);
    assert_eq!(partial.node_generation, saved.node_generation);
    drop(pending);
    timeout(Duration::from_secs(5), async {
        while GLOBAL_FALLBACK_ACTIVE.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // The user explicitly adopts the candidate even though no PUT is needed.
    // Cancellation must retire both pending steps without waiting for GET.
    notify_user_node_changed();
    let mut mode = saved.orig_mode.clone();
    let mut node = saved.orig_global_now.clone();
    restore_core_state(
        app,
        &mut node,
        &mut mode,
        Some("Other"),
        None,
        false,
        origin,
    )
    .await;
    assert!(node.is_none() && mode.is_none());
    assert!(read_global_mode_restore_marker(app).is_none());
    // Simulate interruption before removing the marker. An old durable
    // marker must not authorize a later compensation over either choice.
    write_global_mode_restore_marker(
        app,
        origin,
        Some("rule"),
        Some("DIRECT"),
        Some("Other"),
        true,
    )?;
    assert_eq!(read_global_mode_restore_marker(app), Some(saved));
    state
        .0
        .lock()
        .unwrap()
        .set_last_secret(controller.secret.clone());
    assert_eq!(
        reconcile_global_mode_restore(app).await,
        ReconcileResult::Reconciled
    );
    assert_eq!(mode_at(&controller).await.as_deref(), Some("global"));
    assert_eq!(
        get_mihomo_proxy_group_at(&controller, "GLOBAL")
            .await
            .as_deref(),
        Some("Other")
    );

    check_receiver(mixed, proxy, direct).await
}

async fn check_receiver(
    mixed: u16,
    proxy: &TcpListener,
    direct: &TcpListener,
) -> Result<(), Box<dyn std::error::Error>> {
    let destination = direct.local_addr()?;
    let mut client = TcpStream::connect(("127.0.0.1", mixed)).await?;
    let request = format!("CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\n\r\n");
    client.write_all(request.as_bytes()).await?;
    let (mut via_proxy, _) = timeout(Duration::from_secs(5), proxy.accept()).await??;
    let expected = format!("CONNECT {destination} ");
    let mut prefix = vec![0; expected.len()];
    timeout(Duration::from_secs(5), via_proxy.read_exact(&mut prefix)).await??;
    assert_eq!(prefix, expected.as_bytes());
    assert!(timeout(Duration::from_millis(150), direct.accept())
        .await
        .is_err());
    Ok(())
}
