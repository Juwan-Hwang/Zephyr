//! Unit and timing/concurrency tests for Network Coordinator.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::detector::invalidate_ssid_cache;
use super::types::{CoordinatorMetrics, InterfaceType, NetworkChangeReason, NetworkState};

#[test]
fn test_network_state_default() {
    let state = NetworkState::default();
    assert_eq!(state.interface_type, InterfaceType::None);
    assert!(!state.is_connected);
    assert!(state.ssid.is_none());
    assert!(!state.is_wifi());
}

#[test]
fn test_network_state_wifi() {
    let state = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("MyOfficeWiFi".to_owned()),
    };
    assert!(state.is_wifi());
    assert_eq!(state.ssid.as_deref(), Some("MyOfficeWiFi"));
}

#[test]
fn test_network_state_ethernet() {
    let state = NetworkState {
        interface_type: InterfaceType::Ethernet,
        is_connected: true,
        ssid: None,
    };
    assert!(!state.is_wifi());
    assert!(state.is_connected);
}

#[test]
fn test_network_state_equality() {
    let state1 = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("HomeNet".to_owned()),
    };
    let state2 = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("HomeNet".to_owned()),
    };
    let state3 = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("OfficeNet".to_owned()),
    };
    assert_eq!(state1, state2);
    assert_ne!(state1, state3);
}

#[test]
fn test_network_state_serialization() {
    let state = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("ZephyrWiFi".to_owned()),
    };
    let json = serde_json::to_string(&state).unwrap();
    let deserialized: NetworkState = serde_json::from_str(&json).unwrap();
    assert_eq!(state, deserialized);
}

#[test]
fn test_network_state_masking_privacy() {
    let state_short = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("AP".to_owned()),
    };
    assert_eq!(state_short.masked(), "wifi(***)");

    let state_medium = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("Office".to_owned()),
    };
    assert_eq!(state_medium.masked(), "wifi(O***)");

    let state_long = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("ZephyrOfficeWiFi".to_owned()),
    };
    assert_eq!(state_long.masked(), "wifi(Ze***Fi)");

    let state_eth = NetworkState {
        interface_type: InterfaceType::Ethernet,
        is_connected: true,
        ssid: None,
    };
    assert_eq!(state_eth.masked(), "ethernet");
}

#[test]
fn test_mask_ssid_sanitizes_control_chars() {
    // SSID with bidi override, zero-width, and BOM — sanitize_text must strip these
    // before masking, preventing log injection and text reordering.
    let state = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("\u{202e}Home\u{200b}WiFi\u{feff}".to_owned()),
    };
    // After sanitization, the SSID should be "HomeWiFi" (8 chars).
    // mask_ssid shows first 2 + *** + last 2 = "Ho***Fi"
    assert_eq!(state.masked(), "wifi(Ho***Fi)");
}

#[test]
fn test_network_change_reason_display() {
    let r1 = NetworkChangeReason::NativeEvent("win32".to_owned());
    assert_eq!(r1.to_string(), "native_event(win32)");

    let r2 = NetworkChangeReason::Polling;
    assert_eq!(r2.to_string(), "polling");

    let r3 = NetworkChangeReason::Resume;
    assert_eq!(r3.to_string(), "resume");

    let r4 = NetworkChangeReason::OnlineEvent;
    assert_eq!(r4.to_string(), "online_event");

    let r5 = NetworkChangeReason::Manual;
    assert_eq!(r5.to_string(), "manual");
}

#[test]
fn test_coordinator_metrics_defaults() {
    let metrics = CoordinatorMetrics::default();
    assert_eq!(metrics.events_received, 0);
    assert_eq!(metrics.debounce_expirations, 0);
    assert_eq!(metrics.state_detections, 0);
    assert_eq!(metrics.state_transitions, 0);
    assert_eq!(metrics.apply_started, 0);
    assert_eq!(metrics.apply_succeeded, 0);
    assert_eq!(metrics.apply_failed, 0);
    assert_eq!(metrics.apply_deferred, 0);
    assert_eq!(metrics.pending_reruns, 0);
}

#[test]
fn test_invalidate_cache() {
    // Invalidate must not panic. We cannot assert the cache stays empty
    // because STATE_CACHE is a process-wide static and other tests running
    // in parallel may repopulate it between the invalidate and the check.
    invalidate_ssid_cache();
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Timing & Concurrency State Machine Tests
// ═══════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn test_debounce_burst_events_single_evaluation() {
    // Simulates: 5 rapid events in 100ms -> Debounce cancels previous -> Exactly 1 final apply
    let eval_count = Arc::new(AtomicU32::new(0));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<NetworkChangeReason>(16);

    let eval_count_clone = Arc::clone(&eval_count);
    let handle = tokio::spawn(async move {
        let mut debounce_deadline: Option<tokio::time::Instant> = None;
        // Run the loop for 500ms — long enough for a second debounce
        // to fire if the implementation is broken. With correct
        // debounce, only one eval should occur after the burst.
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                tokio::select! {
                    Some(_reason) = rx.recv() => {
                        // Reset debounce window on every arrival
                        debounce_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(150));
                    }
                    _ = async {
                        match debounce_deadline {
                            Some(d) => tokio::time::sleep_until(d).await,
                            None => std::future::pending().await,
                        }
                    }, if debounce_deadline.is_some() => {
                        let _ = debounce_deadline.take();
                        eval_count_clone.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        })
        .await;
    });

    // Send 5 rapid events spaced 20ms apart
    for _ in 0..5 {
        tx.send(NetworkChangeReason::NativeEvent("test".to_owned()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    handle.await.unwrap();
    assert_eq!(
        eval_count.load(Ordering::SeqCst),
        1,
        "Burst events should be debounced into a single evaluation"
    );
}

#[tokio::test(start_paused = true)]
async fn test_sliding_debounce_window_delays_execution() {
    // Simulates: event at t=0, event at t=80, event at t=160 -> fires at t=160+150=310ms
    let evaluated_at = Arc::new(Mutex::new(None::<tokio::time::Instant>));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<NetworkChangeReason>(16);

    let start_time = tokio::time::Instant::now();
    let eval_time_clone = Arc::clone(&evaluated_at);

    let handle = tokio::spawn(async move {
        let mut debounce_deadline: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                Some(_reason) = rx.recv() => {
                    debounce_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(150));
                }
                _ = async {
                    match debounce_deadline {
                        Some(d) => tokio::time::sleep_until(d).await,
                        None => std::future::pending().await,
                    }
                }, if debounce_deadline.is_some() => {
                    let _ = debounce_deadline.take();
                    if let Ok(mut g) = eval_time_clone.lock() {
                        *g = Some(tokio::time::Instant::now());
                    }
                    break;
                }
            }
        }
    });

    // First event at t=0
    tx.send(NetworkChangeReason::NativeEvent("1".to_owned()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Second event at t=80 (resets timer)
    tx.send(NetworkChangeReason::NativeEvent("2".to_owned()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Third event at t=160 (resets timer again)
    tx.send(NetworkChangeReason::NativeEvent("3".to_owned()))
        .await
        .unwrap();

    handle.await.unwrap();

    let finish_time = evaluated_at.lock().unwrap().unwrap();
    let total_elapsed = finish_time.duration_since(start_time);
    assert!(
        (Duration::from_millis(280)..=Duration::from_millis(340)).contains(&total_elapsed),
        "Debounce window should slide and only execute after the last event has stabilized (elapsed: {total_elapsed:?}, expected ~310ms)"
    );
}

#[tokio::test(start_paused = true)]
async fn test_single_flight_coalescing_and_pending_rerun() {
    // Simulates: Apply 1 starts -> while running, new event arrives -> Apply 2 runs immediately after Apply 1 completes
    let is_applying = Arc::new(AtomicBool::new(false));
    let pending_rerun = Arc::new(AtomicBool::new(false));
    let total_apply_executions = Arc::new(AtomicU32::new(0));

    let is_applying_clone = Arc::clone(&is_applying);
    let pending_rerun_clone = Arc::clone(&pending_rerun);
    let total_exec_clone = Arc::clone(&total_apply_executions);

    // Initial trigger
    assert!(is_applying_clone
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok());

    let worker = tokio::spawn(async move {
        loop {
            // Simulate Prism compilation taking 100ms
            tokio::time::sleep(Duration::from_millis(100)).await;
            total_exec_clone.fetch_add(1, Ordering::SeqCst);

            if pending_rerun_clone.swap(false, Ordering::SeqCst) {
                // Rerun detected
                continue;
            }

            // Release is_applying first, then re-check pending_rerun — mirrors
            // the production trigger_single_flight_apply ordering that closes
            // the lost-wakeup window between the swap and the store.
            is_applying_clone.store(false, Ordering::SeqCst);
            if !pending_rerun_clone.swap(false, Ordering::SeqCst) {
                return;
            }
            // Re-acquire; if another worker already took it, that worker handles the rerun.
            if is_applying_clone
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
        }
    });

    // While Apply 1 is in progress (at t=30ms), a new event arrives
    tokio::time::sleep(Duration::from_millis(30)).await;
    // Attempting to start another apply fails and sets pending_rerun
    if is_applying
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        pending_rerun.store(true, Ordering::SeqCst);
    }

    worker.await.unwrap();

    assert_eq!(
        total_apply_executions.load(Ordering::SeqCst),
        2,
        "Should execute exactly 2 serial applies (initial + coalesced rerun)"
    );
    assert!(
        !is_applying.load(Ordering::SeqCst),
        "is_applying should be released back to false"
    );
}

#[test]
fn test_reconciliation_retry_on_apply_failure_semantic() {
    // Simulates: Home-WiFi -> Office-WiFi transition where Apply #1 Fails
    let applied_state = Arc::new(Mutex::new(Some(NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("Home-WiFi".to_owned()),
    })));

    // 1. Transition occurs: observed becomes Office-WiFi
    let fresh_state = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("Office-WiFi".to_owned()),
    };

    // 2. Reconciliation check detects unaligned state (uses production code)
    let needs_reconcile =
        super::coordinator::needs_reconciliation(&applied_state.lock().unwrap(), &fresh_state);
    assert!(
        needs_reconcile,
        "Should detect unaligned state requiring reconciliation"
    );

    // 3. Apply #1 FAILS — applied_state is NOT updated; it remains Home-WiFi
    assert_eq!(
        applied_state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .ssid
            .as_deref(),
        Some("Home-WiFi")
    );

    // 4. Next polling interval / tick samples Office-WiFi again
    let sampled_on_next_tick = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("Office-WiFi".to_owned()),
    };
    let retry_needed = super::coordinator::needs_reconciliation(
        &applied_state.lock().unwrap(),
        &sampled_on_next_tick,
    );
    assert!(
        retry_needed,
        "On next tick, system MUST automatically retry reconciliation because desired != applied!"
    );

    // 5. Apply #2 SUCCEEDS — update applied_state
    *applied_state.lock().unwrap() = Some(sampled_on_next_tick.clone());
    assert_eq!(
        applied_state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .ssid
            .as_deref(),
        Some("Office-WiFi")
    );

    // 6. Next polling tick: desired == applied -> No-Op
    let no_op = !super::coordinator::needs_reconciliation(
        &applied_state.lock().unwrap(),
        &sampled_on_next_tick,
    );
    assert!(no_op, "Once reconciled, subsequent ticks must be No-Op");
}

#[test]
fn test_ping_pong_state_reversion_no_op() {
    // Simulates: Home-WiFi -> Office-WiFi -> Home-WiFi within debounce window
    // If the applied state already matches the fresh sample, no reconciliation is needed.
    let sampled_ground_truth = NetworkState {
        interface_type: InterfaceType::Wifi,
        is_connected: true,
        ssid: Some("Home-WiFi".to_owned()),
    };

    let applied = Arc::new(Mutex::new(Some(sampled_ground_truth.clone())));
    let no_op =
        !super::coordinator::needs_reconciliation(&applied.lock().unwrap(), &sampled_ground_truth);

    assert!(no_op, "Ping-pong reversion back to original state should be detected as No-Op with 0 apply triggers");
}

#[test]
fn test_hot_reload_ack_fail_closed_semantics() {
    use super::coordinator::verify_hot_reload_ack;

    // 1. Valid nested ACK from Prism status
    let valid_nested = serde_json::json!({
        "patches": [],
        "status": {
            "files_saved": true,
            "hot_reload_success": true,
            "message": "Config applied and reloaded"
        }
    });
    assert_eq!(verify_hot_reload_ack(&valid_nested), Some(true));

    // 2. Valid top-level ACK
    let valid_top = serde_json::json!({
        "hot_reload_success": true
    });
    assert_eq!(verify_hot_reload_ack(&valid_top), Some(true));

    // 3. Explicit false from Mihomo
    let core_error_nested = serde_json::json!({
        "status": {
            "files_saved": true,
            "hot_reload_success": false,
            "message": "Config error"
        }
    });
    assert_eq!(verify_hot_reload_ack(&core_error_nested), Some(false));

    // 4. Missing ACK field entirely -> None
    let missing_field = serde_json::json!({
        "patches": ["patch1", "patch2"]
    });
    assert_eq!(verify_hot_reload_ack(&missing_field), None);

    // 5. Malformed null status -> None
    let null_status = serde_json::json!({
        "status": null
    });
    assert_eq!(verify_hot_reload_ack(&null_status), None);

    // 6. Invalid non-boolean type -> None
    let string_boolean = serde_json::json!({
        "status": {
            "hot_reload_success": "true" // String instead of bool
        }
    });
    assert_eq!(verify_hot_reload_ack(&string_boolean), None);
}

#[test]
fn test_layered_protocol_verification_matrix() {
    use super::coordinator::{parse_apply_result, validate_http_status, verify_core_apply_success};
    use super::types::CoreApplyResult;

    // Layer 1: HTTP transport status codes
    assert!(validate_http_status(Some(200)), "HTTP 200 is valid 2xx");
    assert!(validate_http_status(Some(204)), "HTTP 204 is valid 2xx");
    assert!(validate_http_status(Some(299)), "HTTP 299 is valid 2xx");
    assert!(
        !validate_http_status(Some(199)),
        "HTTP 199 must be rejected (boundary)"
    );
    assert!(
        !validate_http_status(Some(300)),
        "HTTP 300 must be rejected (boundary)"
    );
    assert!(
        !validate_http_status(Some(400)),
        "HTTP 400 must be rejected"
    );
    assert!(
        !validate_http_status(Some(500)),
        "HTTP 500 must be rejected"
    );
    assert!(
        !validate_http_status(Some(502)),
        "HTTP 502 must be rejected"
    );
    assert!(
        !validate_http_status(None),
        "None HTTP status must be rejected (fail-closed)"
    );

    // ── 4-Quadrant Truth Table Tests ─────────────────────────────────────────

    // 1. (HTTP 204, ACK true) => SUCCESS
    let case1 = CoreApplyResult {
        http_status: Some(204),
        hot_reload_success: Some(true),
    };
    assert!(
        verify_core_apply_success(&case1),
        "HTTP 204 + ACK true must be SUCCESS"
    );

    // 2. (HTTP 204, ACK false) => FAIL (Mihomo responded but failed to apply rules)
    let case2 = CoreApplyResult {
        http_status: Some(204),
        hot_reload_success: Some(false),
    };
    assert!(
        !verify_core_apply_success(&case2),
        "HTTP 204 + ACK false must be FAIL"
    );

    // 3. (HTTP 500, ACK true) => FAIL (Contradictory payload claiming success during 500)
    let case3 = CoreApplyResult {
        http_status: Some(500),
        hot_reload_success: Some(true),
    };
    assert!(
        !verify_core_apply_success(&case3),
        "HTTP 500 + ACK true must be FAIL"
    );

    // 4. (HTTP None, ACK true) => FAIL (Unreachable REST API claiming ACK)
    let case4 = CoreApplyResult {
        http_status: None,
        hot_reload_success: Some(true),
    };
    assert!(
        !verify_core_apply_success(&case4),
        "HTTP None + ACK true must be FAIL"
    );

    // 5. (HTTP 204, ACK None) => FAIL (Missing ACK field)
    let case5 = CoreApplyResult {
        http_status: Some(204),
        hot_reload_success: None,
    };
    assert!(
        !verify_core_apply_success(&case5),
        "HTTP 204 + ACK None must be FAIL"
    );

    // 6. (HTTP None, ACK None) => FAIL (Total outage)
    let case6 = CoreApplyResult {
        http_status: None,
        hot_reload_success: None,
    };
    assert!(
        !verify_core_apply_success(&case6),
        "HTTP None + ACK None must be FAIL"
    );

    // ── JSON Parser Orthogonal Extraction Tests ──────────────────────────────
    // Parser must NEVER fake http_status from hot_reload_success
    let ack_only_false = serde_json::json!({
        "status": {
            "hot_reload_success": false
        }
    });
    let parsed_ack_only_false = parse_apply_result(&ack_only_false);
    assert_eq!(
        parsed_ack_only_false.http_status, None,
        "Must NOT fake HTTP 500 from hot_reload_success=false"
    );
    assert_eq!(parsed_ack_only_false.hot_reload_success, Some(false));
    assert!(!verify_core_apply_success(&parsed_ack_only_false));

    let ack_only_true = serde_json::json!({
        "status": {
            "hot_reload_success": true
        }
    });
    let parsed_ack_only_true = parse_apply_result(&ack_only_true);
    assert_eq!(
        parsed_ack_only_true.http_status, None,
        "Must NOT fake HTTP 200 from hot_reload_success=true"
    );
    assert_eq!(parsed_ack_only_true.hot_reload_success, Some(true));
    assert!(
        !verify_core_apply_success(&parsed_ack_only_true),
        "Missing HTTP status must fail closed"
    );

    // Full structured 204 + true
    let full_valid_json = serde_json::json!({
        "status": {
            "http_status": 204,
            "hot_reload_success": true
        }
    });
    let parsed_full = parse_apply_result(&full_valid_json);
    assert_eq!(parsed_full.http_status, Some(204));
    assert_eq!(parsed_full.hot_reload_success, Some(true));
    assert!(verify_core_apply_success(&parsed_full));
}

// spawn_blocking always dispatches to the separate blocking thread pool
// (up to 512 threads by default), so two closures with a Barrier(2) will
// run on distinct OS threads under any runtime flavor. The multi_thread
// flavor is used for consistency, but the real thread isolation guarantee
// comes from spawn_blocking's pool, not worker_threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_http_status_is_thread_confined_with_raii_cleanup() {
    use crate::prism::host::{
        set_current_apply_http_status, take_current_apply_http_status, HttpStatusGuard,
    };
    use std::sync::Barrier;

    // Barrier ensures both closures hold their own status simultaneously,
    // proving thread-local isolation rather than sequential reuse.
    let barrier = Arc::new(Barrier::new(2));
    let barrier_a = Arc::clone(&barrier);
    let barrier_b = Arc::clone(&barrier);

    // 1. Task A on thread 1 sets HTTP 204 via HttpStatusGuard
    let handle_a = tokio::task::spawn_blocking(move || {
        let guard = HttpStatusGuard::enter();
        set_current_apply_http_status(Some(204));
        // Wait for Task B to also set its status, then verify isolation.
        barrier_a.wait();
        let status_a = guard.take();
        assert_eq!(status_a, Some(204));
        assert_eq!(take_current_apply_http_status(), None);
        status_a
    });

    // 2. Task B on thread 2 sets HTTP 500 via HttpStatusGuard
    let handle_b = tokio::task::spawn_blocking(move || {
        let guard = HttpStatusGuard::enter();
        set_current_apply_http_status(Some(500));
        // Wait for Task A to also set its status, then verify isolation.
        barrier_b.wait();
        let status_b = guard.take();
        assert_eq!(status_b, Some(500));
        assert_eq!(take_current_apply_http_status(), None);
        status_b
    });

    let res_a = handle_a.await.unwrap();
    let res_b = handle_b.await.unwrap();

    assert_eq!(res_a, Some(204), "Request A must receive its own 204");
    assert_eq!(res_b, Some(500), "Request B must receive its own 500");

    // 3. Test RAII Drop cleanup on simulated error / early return (?)
    tokio::task::spawn_blocking(|| {
        {
            let _guard = HttpStatusGuard::enter();
            set_current_apply_http_status(Some(500));
            // Simulate early return without guard.take() (e.g. ext.apply()? returned Err)
        } // _guard drops here and MUST clean up TLS
        assert_eq!(
            take_current_apply_http_status(),
            None,
            "HttpStatusGuard Drop must guarantee TLS cleanup even on early error returns"
        );
    })
    .await
    .unwrap();

    // 4. Test worker thread reuse:
    // Even if previous dirty state existed, new guard's enter() unconditionally resets TLS to None
    tokio::task::spawn_blocking(|| {
        // Step 4a: Force dirty state
        set_current_apply_http_status(Some(502));

        // Step 4b: New guard enters on the same thread
        let fresh_guard = HttpStatusGuard::enter();

        // Step 4c: If no status was written during this execution, take() must return None (never 502)
        assert_eq!(
            fresh_guard.take(),
            None,
            "Worker reuse must unconditionally start clean with None"
        );
    })
    .await
    .unwrap();
}

#[test]
fn debounced_apply_waits_for_a_pending_frontend_rebuild_up_to_its_ceiling() {
    use super::coordinator::should_wait_for_external_apply;
    // Nothing pending: apply now.
    assert!(!should_wait_for_external_apply(false, Duration::ZERO));
    // A rebuild runs or was announced: wait, then re-check.
    assert!(should_wait_for_external_apply(true, Duration::ZERO));
    assert!(should_wait_for_external_apply(
        true,
        Duration::from_secs(29)
    ));
    // A rebuild that never finishes cannot hold the network rules back for good.
    assert!(!should_wait_for_external_apply(
        true,
        Duration::from_secs(30)
    ));
    assert!(!should_wait_for_external_apply(
        true,
        Duration::from_secs(120)
    ));
}

#[test]
fn announced_frontend_rebuild_is_pending_until_it_runs_and_finishes() {
    use super::coordinator::{
        expect_external_apply_at, external_apply_pending_at, ExternalApplyGuard,
    };
    let start = std::time::Instant::now();
    // Announced by a core start with the window open.
    expect_external_apply_at(start, Duration::from_secs(5));
    assert!(external_apply_pending_at(start));
    {
        // The rebuild begins: the running count covers it, the announcement is consumed.
        let _rebuild = ExternalApplyGuard::acquire();
        assert!(external_apply_pending_at(start));
    }
    // Finished: the coordinator re-checks (and finds the rules applied).
    assert!(!external_apply_pending_at(start));
    // An announcement that no rebuild follows expires on its own.
    expect_external_apply_at(start, Duration::from_millis(20));
    assert!(external_apply_pending_at(start + Duration::from_millis(10)));
    assert!(!external_apply_pending_at(
        start + Duration::from_millis(20)
    ));
}

#[tokio::test]
async fn shutdown_stops_real_actor_loop_and_rejects_new_notifications() {
    use super::coordinator::{new_test_coordinator_parts, run_actor_loop_with};

    let (handle, event_rx, shared) = new_test_coordinator_parts(8);
    let actor = tokio::spawn(async move {
        run_actor_loop_with(
            event_rx,
            shared,
            Duration::from_secs(60),
            || false,
            || async { Some(NetworkState::default()) },
            |_shared, _reason, _waited| async { None },
        )
        .await;
    });

    // Let the real actor enter its idle select!, then signal shutdown via the production handle.
    tokio::task::yield_now().await;
    assert!(!handle.is_shutdown());
    handle.shutdown();
    assert!(handle.is_shutdown());

    // Notifications after shutdown must fail immediately rather than reporting Ok.
    assert!(handle.try_notify(NetworkChangeReason::Manual).is_err());
    assert!(handle.notify(NetworkChangeReason::Manual).await.is_err());

    tokio::time::timeout(Duration::from_secs(2), actor)
        .await
        .expect("real coordinator actor must exit promptly on handle.shutdown()")
        .expect("actor task must not panic");
}

#[tokio::test(start_paused = true)]
async fn expired_debounce_deadline_is_not_starved_by_backlogged_events() {
    use super::coordinator::{new_test_coordinator_parts, run_actor_loop_with};

    let (handle, event_rx, shared) = new_test_coordinator_parts(32);
    let poll_calls = Arc::new(AtomicU32::new(0));
    let detect_entered = Arc::new(tokio::sync::Notify::new());
    let release_detect = Arc::new(tokio::sync::Notify::new());
    let stable_called = Arc::new(tokio::sync::Notify::new());
    let events_seen_at_stable = Arc::new(AtomicU32::new(u32::MAX));

    let poll_calls_actor = Arc::clone(&poll_calls);
    let detect_entered_actor = Arc::clone(&detect_entered);
    let release_detect_actor = Arc::clone(&release_detect);
    let stable_called_actor = Arc::clone(&stable_called);
    let events_seen_actor = Arc::clone(&events_seen_at_stable);

    let actor = tokio::spawn(async move {
        run_actor_loop_with(
            event_rx,
            shared,
            Duration::from_millis(500),
            || false,
            move || {
                let n = poll_calls_actor.fetch_add(1, Ordering::SeqCst);
                let entered = Arc::clone(&detect_entered_actor);
                let release = Arc::clone(&release_detect_actor);
                async move {
                    if n == 1 {
                        entered.notify_one();
                        release.notified().await;
                    }
                    None
                }
            },
            move |shared_state, _reason, _waited| {
                let seen_out = Arc::clone(&events_seen_actor);
                let called = Arc::clone(&stable_called_actor);
                async move {
                    let received = shared_state.metrics_events_received();
                    seen_out.store(received, Ordering::SeqCst);
                    called.notify_one();
                    None
                }
            },
        )
        .await;
    });

    // Enqueue 1 event so the actor sets `debounce_deadline = t + 2s` (events_received = 1).
    handle
        .notify(NetworkChangeReason::NativeEvent("burst-0".to_owned()))
        .await
        .unwrap();

    // Advance to the 2nd poll tick (t = 500ms), pausing the actor inside `detect_fn`.
    tokio::time::timeout(Duration::from_secs(2), detect_entered.notified())
        .await
        .expect("actor must reach second poll tick");

    // Advance past the 2s debounce deadline while the actor is paused, then fill the
    // channel with 20 backlogged events before releasing `detect_fn`.
    tokio::time::sleep(Duration::from_secs(5)).await;
    for i in 1..=20 {
        handle
            .try_notify(NetworkChangeReason::NativeEvent(format!("backlog-{i}")))
            .unwrap();
    }
    release_detect.notify_one();

    tokio::time::timeout(Duration::from_secs(2), stable_called.notified())
        .await
        .expect("expired debounce deadline must execute immediately");

    assert_eq!(
        events_seen_at_stable.load(Ordering::SeqCst),
        1,
        "expired debounce deadline must run before draining any of the 20 backlogged events"
    );

    handle.shutdown();
    tokio::time::timeout(Duration::from_secs(2), actor)
        .await
        .expect("actor must exit on shutdown")
        .expect("actor task must not panic");
}

#[tokio::test]
async fn shutdown_aborts_pending_detection_immediately() {
    use super::coordinator::{new_test_coordinator_parts, run_actor_loop_with};

    let (handle, event_rx, shared) = new_test_coordinator_parts(8);
    let detect_started = Arc::new(tokio::sync::Notify::new());
    let detect_started_actor = Arc::clone(&detect_started);

    let actor = tokio::spawn(async move {
        run_actor_loop_with(
            event_rx,
            shared,
            Duration::from_secs(60),
            || false,
            move || {
                let started = Arc::clone(&detect_started_actor);
                async move {
                    started.notify_one();
                    std::future::pending::<Option<NetworkState>>().await
                }
            },
            |_shared, _reason, _waited| async { None },
        )
        .await;
    });

    // Wait until the initial poll tick enters the hanging `detect_fn`.
    tokio::time::timeout(Duration::from_secs(2), detect_started.notified())
        .await
        .expect("actor must enter detect_fn on initial poll tick");

    handle.shutdown();
    tokio::time::timeout(Duration::from_millis(500), actor)
        .await
        .expect("shutdown must abort pending detection immediately")
        .expect("actor task must not panic");
}
