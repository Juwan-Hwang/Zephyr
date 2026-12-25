//! Network change coordinator: debounce state machine and single-flight rule application.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager as _};
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::Notify;
use tokio::time::Instant;

/// Maximum time to wait for a Prism apply (compile + HTTP PUT /configs) before giving up.
const APPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// After this many consecutive apply failures, suppress polling-driven retries
/// until a Manual event arrives to reset. Other explicit events (native, resume,
/// online) still trigger one apply attempt but do not reset the counter — if
/// apply is persistently failing, the cap must still engage to back off.
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// Hard ceiling on debounce extension so a flapping interface cannot starve
/// reconciliation indefinitely. If events arrive faster than the debounce
/// window, the deadline is capped at `first_event + MAX_DEBOUNCE_WAIT`.
const MAX_DEBOUNCE_WAIT: Duration = Duration::from_secs(10);

use super::detector::{detect_network_state, invalidate_ssid_cache};
/// How long a debounced apply waits at most for a frontend rebuild that was
/// announced (core start with a window open) or is running. Past this the
/// coordinator applies on its own, as it always did.
const MAX_EXTERNAL_APPLY_WAIT: Duration = Duration::from_secs(30);

/// How often a debounced apply re-checks a frontend rebuild it waits for.
const EXTERNAL_APPLY_POLL: Duration = Duration::from_millis(250);

/// Frontend Prism rebuilds (`prism_rebuild`) in progress.
static EXTERNAL_APPLIES: AtomicUsize = AtomicUsize::new(0);

/// Until when a rebuild announced by a core start may still begin.
static EXTERNAL_APPLY_EXPECTED_UNTIL: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// A core start with the window open is followed by the page's restart
/// recovery, which rebuilds Prism (rules, patches and overrides) and reloads
/// the core once. Announce it, so the coordinator's own apply for that start
/// waits for the rebuild instead of reloading the same rules a second time.
pub(crate) fn expect_external_apply(within: Duration) {
    expect_external_apply_at(std::time::Instant::now(), within);
}

pub(crate) fn expect_external_apply_at(now: std::time::Instant, within: Duration) {
    let until = now + within;
    if let Ok(mut guard) = EXTERNAL_APPLY_EXPECTED_UNTIL.lock() {
        *guard = Some(guard.map_or(until, |current| current.max(until)));
    }
}

/// Marks a frontend Prism rebuild in progress for its whole run.
#[must_use]
pub(crate) struct ExternalApplyGuard;

impl ExternalApplyGuard {
    pub(crate) fn acquire() -> Self {
        EXTERNAL_APPLIES.fetch_add(1, SeqCst);
        // The announced rebuild has begun: the running count covers it now.
        if let Ok(mut guard) = EXTERNAL_APPLY_EXPECTED_UNTIL.lock() {
            *guard = None;
        }
        Self
    }
}

impl Drop for ExternalApplyGuard {
    fn drop(&mut self) {
        EXTERNAL_APPLIES.fetch_sub(1, SeqCst);
    }
}

/// Whether a frontend rebuild runs or was announced and may still begin.
pub(crate) fn external_apply_pending() -> bool {
    external_apply_pending_at(std::time::Instant::now())
}

pub(crate) fn external_apply_pending_at(now: std::time::Instant) -> bool {
    // Check the announcement BEFORE the running counter: `acquire()` increments
    // `EXTERNAL_APPLIES` first and then clears `EXTERNAL_APPLY_EXPECTED_UNTIL`,
    // so if the announcement was already cleared by `acquire()`, the subsequent
    // SeqCst load is guaranteed to observe the nonzero counter.
    let announced = EXTERNAL_APPLY_EXPECTED_UNTIL
        .lock()
        .ok()
        .and_then(|guard| *guard)
        .is_some_and(|until| now < until);
    announced || EXTERNAL_APPLIES.load(SeqCst) > 0
}

/// Whether a debounced apply should wait (again) for a frontend rebuild:
/// one is pending and the wait has not reached its ceiling.
#[must_use]
pub fn should_wait_for_external_apply(pending: bool, waited: Duration) -> bool {
    pending && waited < MAX_EXTERNAL_APPLY_WAIT
}

/// The network a frontend rebuild compiles its rules for, read before it
/// compiles them. Uses the uncached detector so a recent network change is not
/// masked by the 4-second `STATE_CACHE` window.
pub(crate) fn external_apply_network() -> NetworkState {
    super::detector::detect_network_state_uncached()
}

/// A frontend rebuild reloaded the complete rules for `network`: record them
/// as applied, so the coordinator does not reload them again. A network that
/// changed meanwhile still differs and is applied as before.
pub(crate) fn note_external_apply(app: &AppHandle, network: NetworkState) {
    if let Some(handle) = app.try_state::<NetworkCoordinatorHandle>() {
        handle.mark_applied(network);
        handle.reset_retry_counters();
    }
}

use super::types::{CoordinatorMetrics, CoreApplyResult, NetworkChangeReason, NetworkState};

/// Shared coordinator state passed to the actor loop and helper functions.
/// Bundles the Arc handles to avoid exceeding clippy's argument count limit.
#[derive(Clone)]
pub(super) struct CoordinatorShared {
    observed_state: Arc<Mutex<NetworkState>>,
    applied_state: Arc<Mutex<Option<NetworkState>>>,
    is_applying: Arc<AtomicBool>,
    pending_rerun: Arc<AtomicBool>,
    consecutive_failures: Arc<AtomicU32>,
    consecutive_deferred: Arc<AtomicU32>,
    /// Whether the coordinator has completed at least one network detection.
    has_detected: Arc<AtomicBool>,
    metrics: Arc<Mutex<CoordinatorMetrics>>,
    /// Set during application or OS shutdown to halt polling, native events,
    /// and pending rule reconciliations immediately.
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
}

#[cfg(test)]
impl CoordinatorShared {
    pub(super) fn metrics_events_received(&self) -> u32 {
        self.metrics
            .lock()
            .map(|m| u32::try_from(m.events_received).unwrap_or(u32::MAX))
            .unwrap_or(0)
    }
}

/// Handle to the active `NetworkCoordinator`.
#[derive(Clone)]
pub struct NetworkCoordinatorHandle {
    event_tx: Sender<NetworkChangeReason>,
    observed_state: Arc<Mutex<NetworkState>>,
    applied_state: Arc<Mutex<Option<NetworkState>>>,
    consecutive_failures: Arc<AtomicU32>,
    consecutive_deferred: Arc<AtomicU32>,
    has_detected: Arc<AtomicBool>,
    metrics: Arc<Mutex<CoordinatorMetrics>>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    #[cfg(target_os = "windows")]
    windows_shutdown_signal: super::platform::windows::WindowsShutdownSignal,
}

impl NetworkCoordinatorHandle {
    /// Send a notification trigger to the coordinator.
    ///
    /// Returns `Err` if the coordinator is shutting down or has terminated.
    /// Callers should handle this to avoid silently dropping events.
    pub async fn notify(
        &self,
        reason: NetworkChangeReason,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<NetworkChangeReason>> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(tokio::sync::mpsc::error::SendError(reason));
        }
        self.event_tx.send(reason).await
    }

    /// Non-blocking notification: drops the event if the channel is full.
    /// Use this from latency-sensitive paths (e.g. system resume) where
    /// blocking on a full channel would delay subsequent health checks.
    ///
    /// Returns `Err` if the coordinator is shutting down, closed, or full.
    pub fn try_notify(
        &self,
        reason: NetworkChangeReason,
    ) -> Result<(), tokio::sync::mpsc::error::TrySendError<NetworkChangeReason>> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(tokio::sync::mpsc::error::TrySendError::Closed(reason));
        }
        self.event_tx.try_send(reason)
    }

    /// Synchronously send a notification trigger (for non-async contexts).
    ///
    /// Returns `Err` if the coordinator is shutting down or has terminated.
    ///
    /// # Panics
    ///
    /// Panics if called from a thread that is driving a Tokio runtime
    /// (e.g. inside an `async` task or a `#[tokio::main]` context).
    /// Use `notify` in async contexts instead.
    pub fn notify_blocking(
        &self,
        reason: NetworkChangeReason,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<NetworkChangeReason>> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(tokio::sync::mpsc::error::SendError(reason));
        }
        self.event_tx.blocking_send(reason)
    }

    /// Clear `applied_state` directly, bypassing the event channel.
    ///
    /// Use this when a `Manual` notification times out and the stale
    /// `applied_state` must be invalidated to ensure the next polling tick
    /// triggers reconciliation rather than skipping it.
    pub fn invalidate_applied_state(&self) {
        if let Ok(mut g) = self.applied_state.lock() {
            *g = None;
        }
    }

    /// Reset the failure and deferred counters so polling-driven retries resume.
    ///
    /// When a `Manual` event is dropped due to timeout, the counters would
    /// otherwise remain at their pre-restart values, potentially suppressing
    /// retries via `MAX_CONSECUTIVE_FAILURES`. This resets them to zero,
    /// mirroring what the actor loop does when it successfully receives a
    /// `Manual` event.
    pub fn reset_retry_counters(&self) {
        self.consecutive_failures.store(0, Ordering::SeqCst);
        self.consecutive_deferred.store(0, Ordering::SeqCst);
    }

    /// Retrieve a snapshot of the current observed network state.
    #[must_use]
    pub fn get_current_state(&self) -> NetworkState {
        self.observed_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Retrieve a snapshot of the current successfully applied network state.
    #[must_use]
    pub fn get_applied_state(&self) -> Option<NetworkState> {
        self.applied_state.lock().ok().and_then(|g| g.clone())
    }

    /// Retrieve coordinator telemetry metrics.
    #[must_use]
    pub fn get_metrics(&self) -> CoordinatorMetrics {
        self.metrics.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// Whether the coordinator has completed at least one network detection.
    /// Callers should check this before trusting `get_current_state()` to
    /// avoid reading the initial default state before the first async detection.
    #[must_use]
    pub fn has_detected(&self) -> bool {
        self.has_detected.load(Ordering::SeqCst)
    }

    /// Manually mark that the initial/active rules in Prism match the given network state.
    pub fn mark_applied(&self, state: NetworkState) {
        if let Ok(mut g) = self.applied_state.lock() {
            *g = Some(state);
        }
    }

    /// Signal the coordinator actor and native listener to stop all background
    /// network detection and rule reconciliation (e.g. on app exit or OS shutdown).
    /// Idempotent and safe to call from any thread, including Win32 `WM_ENDSESSION`.
    pub fn shutdown(&self) {
        if !self.shutdown.swap(true, Ordering::SeqCst) {
            self.shutdown_notify.notify_waiters();
            #[cfg(target_os = "windows")]
            self.windows_shutdown_signal.signal();
        }
    }

    /// Returns `true` after [`Self::shutdown`] has been invoked.
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }
}

/// Construct a coordinated `(handle, event_rx, shared)` triple for unit tests
/// that drive [`run_actor_loop_with`] directly without requiring a Tauri `AppHandle`.
#[cfg(test)]
pub(super) fn new_test_coordinator_parts(
    capacity: usize,
) -> (
    NetworkCoordinatorHandle,
    Receiver<NetworkChangeReason>,
    CoordinatorShared,
) {
    let observed_state = Arc::new(Mutex::new(NetworkState::default()));
    let applied_state = Arc::new(Mutex::new(None));
    let metrics = Arc::new(Mutex::new(CoordinatorMetrics::default()));
    let (event_tx, event_rx) = mpsc::channel::<NetworkChangeReason>(capacity);
    let is_applying = Arc::new(AtomicBool::new(false));
    let pending_rerun = Arc::new(AtomicBool::new(false));
    let consecutive_failures = Arc::new(AtomicU32::new(0));
    let consecutive_deferred = Arc::new(AtomicU32::new(0));
    let has_detected = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_notify = Arc::new(Notify::new());
    #[cfg(target_os = "windows")]
    let windows_shutdown_signal = super::platform::windows::WindowsShutdownSignal::new();

    let handle = NetworkCoordinatorHandle {
        event_tx,
        observed_state: Arc::clone(&observed_state),
        applied_state: Arc::clone(&applied_state),
        consecutive_failures: Arc::clone(&consecutive_failures),
        consecutive_deferred: Arc::clone(&consecutive_deferred),
        has_detected: Arc::clone(&has_detected),
        metrics: Arc::clone(&metrics),
        shutdown: Arc::clone(&shutdown),
        shutdown_notify: Arc::clone(&shutdown_notify),
        #[cfg(target_os = "windows")]
        windows_shutdown_signal,
    };
    let shared = CoordinatorShared {
        observed_state,
        applied_state,
        is_applying,
        pending_rerun,
        consecutive_failures,
        consecutive_deferred,
        has_detected,
        metrics,
        shutdown,
        shutdown_notify,
    };
    (handle, event_rx, shared)
}

/// Start the `NetworkChangeCoordinator` background actor.
#[must_use]
pub fn start_coordinator(app: &AppHandle) -> NetworkCoordinatorHandle {
    // Seed with default state; the actor's first polling tick (within 5s)
    // will detect the real network state via spawn_blocking, avoiding a
    // blocking subprocess call during Tauri setup.
    let initial_state = NetworkState::default();
    let observed_state = Arc::new(Mutex::new(initial_state));
    // Start with applied_state = None so the first polling cycle triggers
    // reconciliation. The frontend runs prism.apply() during startup, but
    // if that fails silently, we must not mask the failure by pre-seeding
    // applied_state.  Starting with None ensures the coordinator verifies
    // the initial apply and retries if needed.
    let applied_state = Arc::new(Mutex::new(None));
    let metrics = Arc::new(Mutex::new(CoordinatorMetrics::default()));

    let (event_tx, event_rx) = mpsc::channel::<NetworkChangeReason>(32);
    let is_applying = Arc::new(AtomicBool::new(false));
    let pending_rerun = Arc::new(AtomicBool::new(false));
    let consecutive_failures = Arc::new(AtomicU32::new(0));
    let consecutive_deferred = Arc::new(AtomicU32::new(0));
    let has_detected = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_notify = Arc::new(Notify::new());
    #[cfg(target_os = "windows")]
    let windows_shutdown_signal = super::platform::windows::WindowsShutdownSignal::new();

    let handle = NetworkCoordinatorHandle {
        event_tx: event_tx.clone(),
        observed_state: Arc::clone(&observed_state),
        applied_state: Arc::clone(&applied_state),
        consecutive_failures: Arc::clone(&consecutive_failures),
        consecutive_deferred: Arc::clone(&consecutive_deferred),
        has_detected: Arc::clone(&has_detected),
        metrics: Arc::clone(&metrics),
        shutdown: Arc::clone(&shutdown),
        shutdown_notify: Arc::clone(&shutdown_notify),
        #[cfg(target_os = "windows")]
        windows_shutdown_signal: windows_shutdown_signal.clone(),
    };

    // Spawn the coordinator actor in Tauri's async runtime
    let app_clone = app.clone();
    let shared = CoordinatorShared {
        observed_state: Arc::clone(&observed_state),
        applied_state: Arc::clone(&applied_state),
        is_applying: Arc::clone(&is_applying),
        pending_rerun: Arc::clone(&pending_rerun),
        consecutive_failures: Arc::clone(&consecutive_failures),
        consecutive_deferred: Arc::clone(&consecutive_deferred),
        has_detected: Arc::clone(&has_detected),
        metrics: Arc::clone(&metrics),
        shutdown: Arc::clone(&shutdown),
        shutdown_notify: Arc::clone(&shutdown_notify),
    };

    tauri::async_runtime::spawn(async move {
        if crate::kernel::prepared::native::startup::wait_for_scheduler(&app_clone).await {
            coordinator_actor_loop(app_clone, event_rx, shared).await;
        }
    });

    // Start native OS event listener
    super::platform::start_native_listener(
        event_tx,
        shutdown,
        #[cfg(target_os = "windows")]
        windows_shutdown_signal,
    );

    handle
}

/// Main async actor loop for network event aggregation and debounce.
async fn coordinator_actor_loop(
    app: AppHandle,
    event_rx: Receiver<NetworkChangeReason>,
    shared: CoordinatorShared,
) {
    run_actor_loop_with(
        event_rx,
        shared,
        Duration::from_secs(5),
        external_apply_pending,
        || async { detect_via_spawn_blocking(detect_network_state).await },
        move |shared_clone, reason, waited_since| {
            let app_ref = app.clone();
            async move {
                handle_stable_network_check(&app_ref, &shared_clone, reason, waited_since).await
            }
        },
    )
    .await;
}

enum ActorSelectStep {
    Shutdown,
    Inbound(Option<NetworkChangeReason>),
    PollTick,
    DebounceExpired,
}

#[derive(Default)]
struct ActorLoopState {
    debounce_deadline: Option<Instant>,
    debounce_anchor: Option<Instant>,
    last_reason: Option<NetworkChangeReason>,
    last_deferred_deadline: Option<Instant>,
    external_wait_started: Option<Instant>,
}

async fn await_or_shutdown_signal<F, T>(
    shutdown: &AtomicBool,
    shutdown_notify: &Notify,
    fut: F,
) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    if shutdown.load(Ordering::Acquire) {
        return None;
    }
    let shutdown_notified = shutdown_notify.notified();
    tokio::pin!(shutdown_notified);
    shutdown_notified.as_mut().enable();
    if shutdown.load(Ordering::Acquire) {
        return None;
    }
    tokio::select! {
        biased;
        () = &mut shutdown_notified => None,
        out = fut => Some(out),
    }
}

/// Await `fut` unless coordinator shutdown fires first, returning `None` on shutdown.
async fn await_or_shutdown<F, T>(shared: &CoordinatorShared, fut: F) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    await_or_shutdown_signal(&shared.shutdown, &shared.shutdown_notify, fut).await
}

async fn select_next_actor_step(
    shared: &CoordinatorShared,
    event_rx: &mut Receiver<NetworkChangeReason>,
    polling_interval: &mut tokio::time::Interval,
    debounce_deadline: Option<Instant>,
) -> ActorSelectStep {
    if shared.shutdown.load(Ordering::Acquire) {
        return ActorSelectStep::Shutdown;
    }
    // Deterministically service an already-expired debounce deadline before
    // draining more events so a backlogged `event_rx` can never starve
    // reconciliation or defeat `MAX_DEBOUNCE_WAIT`.
    if debounce_deadline.is_some_and(|d| Instant::now() >= d) {
        return ActorSelectStep::DebounceExpired;
    }

    // Outer `await_or_shutdown` prioritizes shutdown; inner select stays fair
    // across inbound events, periodic polling, and debounce expiration.
    let work = async {
        tokio::select! {
            recv_result = event_rx.recv() => ActorSelectStep::Inbound(recv_result),
            _ = polling_interval.tick() => ActorSelectStep::PollTick,
            () = async {
                match debounce_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            }, if debounce_deadline.is_some() => ActorSelectStep::DebounceExpired,
        }
    };

    await_or_shutdown(shared, work)
        .await
        .unwrap_or(ActorSelectStep::Shutdown)
}

fn handle_inbound_event(
    shared: &CoordinatorShared,
    state: &mut ActorLoopState,
    reason: NetworkChangeReason,
) {
    if let Ok(mut m) = shared.metrics.lock() {
        m.events_received += 1;
    }

    let debounce_ms = match &reason {
        NetworkChangeReason::Resume => {
            // Force reconciliation after sleep — even if the network snapshot
            // is unchanged, the core may have restarted and Prism rules need re-application.
            if let Ok(mut guard) = shared.applied_state.lock() {
                *guard = None;
            }
            2500 // Longer window for Wi-Fi reconnect on system wake
        }
        NetworkChangeReason::NativeEvent(_)
        | NetworkChangeReason::Polling
        | NetworkChangeReason::OnlineEvent
        | NetworkChangeReason::Manual => 2000,
    };

    emit_info!(
        System,
        SYS_NETWORK_STATE_CHANGED,
        "[NetworkCoordinator] Network event received: {reason}. Resetting debounce timer ({debounce_ms}ms)."
    );

    // Invalidate SSID cache so upcoming check gets fresh hardware status.
    invalidate_ssid_cache();
    // Manual trigger (e.g. after core restart) resets failure/deferred counters
    // because the context has changed (new process). Other events do NOT reset.
    if reason == NetworkChangeReason::Manual {
        shared.consecutive_failures.store(0, Ordering::SeqCst);
        shared.consecutive_deferred.store(0, Ordering::SeqCst);
        state.last_deferred_deadline = None;
        if let Ok(mut g) = shared.applied_state.lock() {
            *g = None;
        }
    }
    state.last_reason = Some(reason);
    let now = Instant::now();
    let anchor = *state.debounce_anchor.get_or_insert(now);
    let ceiling = anchor + MAX_DEBOUNCE_WAIT;
    state.debounce_deadline = Some((now + Duration::from_millis(debounce_ms)).min(ceiling));
}

fn handle_poll_sample(
    shared: &CoordinatorShared,
    state: &mut ActorLoopState,
    sampled: &NetworkState,
) {
    let last_observed = shared
        .observed_state
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let last_applied = shared.applied_state.lock().ok().and_then(|g| g.clone());

    let state_changed = *sampled != last_observed;
    let needs_retry = needs_reconciliation(&last_applied, sampled);
    let failures = shared.consecutive_failures.load(Ordering::SeqCst);
    let deferred = shared.consecutive_deferred.load(Ordering::SeqCst);

    let deferred_backoff = Duration::from_secs(1u64.checked_shl(deferred).unwrap_or(64).min(60));
    let deferred_eligible = state_changed
        || deferred == 0
        || state
            .last_deferred_deadline
            .is_none_or(|d| Instant::now() >= d);

    let should_trigger = (state_changed || (needs_retry && failures < MAX_CONSECUTIVE_FAILURES))
        && deferred_eligible
        && state.debounce_deadline.is_none();

    if !should_trigger {
        return;
    }

    if deferred > 0 && !state_changed {
        state.last_deferred_deadline = Some(Instant::now() + deferred_backoff);
    }
    emit_info!(
        System,
        SYS_NETWORK_STATE_CHANGED,
        "[NetworkCoordinator] State discrepancy or unaligned applied state detected via polling (sampled: {}, observed: {}, applied: {:?}). Starting debounce (1.5s).",
        sampled.masked(),
        last_observed.masked(),
        last_applied.as_ref().map(NetworkState::masked)
    );
    invalidate_ssid_cache();
    state.last_reason = Some(NetworkChangeReason::Polling);
    let now = Instant::now();
    state.debounce_anchor.get_or_insert(now);
    state.debounce_deadline = Some(now + Duration::from_millis(1500));
}

/// Core actor event/debounce/polling loop parameterized over `external_pending_fn`,
/// `detect_fn`, and `on_stable_fn` so production shutdown, fairness, and
/// debounce-ceiling behavior can be verified directly in unit tests without
/// duplicating loop logic or depending on process-global state.
pub(super) async fn run_actor_loop_with<FE, FD, FutD, FS, FutS>(
    mut event_rx: Receiver<NetworkChangeReason>,
    shared: CoordinatorShared,
    poll_period: Duration,
    mut external_pending_fn: FE,
    mut detect_fn: FD,
    mut on_stable_fn: FS,
) where
    FE: FnMut() -> bool,
    FD: FnMut() -> FutD,
    FutD: std::future::Future<Output = Option<NetworkState>>,
    FS: FnMut(CoordinatorShared, NetworkChangeReason, Instant) -> FutS,
    FutS: std::future::Future<Output = Option<NetworkChangeReason>>,
{
    let mut state = ActorLoopState::default();
    let mut polling_interval = tokio::time::interval(poll_period);
    polling_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        match select_next_actor_step(
            &shared,
            &mut event_rx,
            &mut polling_interval,
            state.debounce_deadline,
        )
        .await
        {
            ActorSelectStep::Shutdown => {
                emit_info!(
                    System,
                    SYS_NETWORK_STATE_CHANGED,
                    "[NetworkCoordinator] Shutdown requested. Stopping coordinator actor."
                );
                break;
            }
            ActorSelectStep::Inbound(Some(reason)) => {
                handle_inbound_event(&shared, &mut state, reason);
            }
            ActorSelectStep::Inbound(None) => {
                emit_info!(
                    System,
                    SYS_NETWORK_STATE_CHANGED,
                    "[NetworkCoordinator] Event channel closed. Shutting down coordinator actor."
                );
                break;
            }
            ActorSelectStep::PollTick => {
                let Some(maybe_sampled) = await_or_shutdown(&shared, detect_fn()).await else {
                    break;
                };
                if let Some(sampled) = maybe_sampled {
                    handle_poll_sample(&shared, &mut state, &sampled);
                }
            }
            ActorSelectStep::DebounceExpired => {
                let waited_since = *state.external_wait_started.get_or_insert_with(Instant::now);
                if should_wait_for_external_apply(external_pending_fn(), waited_since.elapsed()) {
                    state.debounce_deadline = Some(Instant::now() + EXTERNAL_APPLY_POLL);
                    continue;
                }
                state.debounce_deadline = None;
                state.debounce_anchor = None;
                if let Ok(mut m) = shared.metrics.lock() {
                    m.debounce_expirations += 1;
                }
                let reason = state
                    .last_reason
                    .take()
                    .unwrap_or(NetworkChangeReason::Polling);
                let Some(deferred) =
                    await_or_shutdown(&shared, on_stable_fn(shared.clone(), reason, waited_since))
                        .await
                else {
                    break;
                };
                if let Some(deferred_reason) = deferred {
                    state.last_reason = Some(deferred_reason);
                    state.debounce_deadline = Some(Instant::now() + EXTERNAL_APPLY_POLL);
                } else {
                    state.external_wait_started = None;
                }
            }
        }
    }
}

/// Offload blocking network detection to `spawn_blocking`, returning `None`
/// and emitting a warning if the task panicked (`JoinError`). This prevents
/// a detection panic from being silently converted into a fabricated
/// "disconnected" `NetworkState::default()`, which the coordinator would
/// treat as a real state change.
async fn detect_via_spawn_blocking(detector: fn() -> NetworkState) -> Option<NetworkState> {
    // Wrap in a timeout so a hung subprocess (netsh, networksetup, nmcli)
    // cannot stall the coordinator actor loop indefinitely.
    match tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(detector),
    )
    .await
    {
        Ok(Ok(state)) => Some(state),
        Ok(Err(e)) => {
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "Network detection task panicked: {e}. Skipping this tick."
            );
            None
        }
        Err(_) => {
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "Network detection timed out after 5s. Skipping this tick."
            );
            None
        }
    }
}

/// Check if reconciliation is needed: true when `fresh_state` differs from
/// the currently applied state (or no state has been applied yet).
/// Pure function shared by production code and tests.
#[must_use]
pub fn needs_reconciliation(applied: &Option<NetworkState>, fresh: &NetworkState) -> bool {
    applied.as_ref() != Some(fresh)
}

/// Evaluates state change after network has stabilized and schedules single-flight reconciliation.
///
/// Network detection (`detect_network_state_uncached`) performs blocking OS calls
/// (`netsh`, `networksetup`, `ifconfig`, `GetAdaptersAddresses`) that must not
/// run on the async actor thread. It is offloaded to `spawn_blocking`.
async fn handle_stable_network_check(
    app: &AppHandle,
    shared: &CoordinatorShared,
    reason: NetworkChangeReason,
    waited_since: Instant,
) -> Option<NetworkChangeReason> {
    if shared.shutdown.load(Ordering::Acquire) {
        return None;
    }
    let fresh_state =
        match detect_via_spawn_blocking(super::detector::detect_network_state_uncached).await {
            Some(s) => s,
            None => return None,
        };
    if shared.shutdown.load(Ordering::Acquire) {
        return None;
    }

    // Mark that the coordinator has completed at least one detection,
    // so `get_network_state` can trust the cached observed_state.
    shared.has_detected.store(true, Ordering::SeqCst);

    if let Ok(mut m) = shared.metrics.lock() {
        m.state_detections += 1;
    }

    let (old_observed, observed_changed) = {
        let mut guard = if let Ok(g) = shared.observed_state.lock() {
            g
        } else {
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "observed_state mutex poisoned — skipping stable network check"
            );
            return None;
        };
        let changed = *guard != fresh_state;
        let old = guard.clone();
        if changed {
            *guard = fresh_state.clone();
        }
        drop(guard);
        (old, changed)
    };

    if observed_changed {
        crate::kernel::supervisor::network::invalidate();
        if let Ok(mut m) = shared.metrics.lock() {
            m.state_transitions += 1;
        }

        emit_info!(
            System,
            SYS_NETWORK_STATE_CHANGED,
            "[NetworkCoordinator] Network state transition ({} -> {}) triggered by {reason}.",
            old_observed.masked(),
            fresh_state.masked()
        );

        // Emit event to frontend UI — use masked states to avoid leaking raw SSIDs.
        // Use reason.to_string() instead of serializing the enum to avoid
        // inconsistent JSON shapes (unit variants become strings, but
        // NativeEvent(String) becomes an object via external tagging).
        crate::backend_event::emit_to_main(
            app,
            "network-state-changed",
            serde_json::json!({
                "reason": reason.to_string(),
                "old_state": masked_network_state_json(&old_observed),
                "new_state": masked_network_state_json(&fresh_state),
            }),
        );
    }

    // Check if reconciliation is required (i.e. fresh_state != applied_state)
    let needs_reconcile = {
        let applied_guard = if let Ok(g) = shared.applied_state.lock() {
            g
        } else {
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "applied_state mutex poisoned — skipping reconciliation check"
            );
            return None;
        };
        needs_reconciliation(&applied_guard, &fresh_state)
    };

    if !needs_reconcile {
        emit_info!(
            System,
            SYS_NETWORK_STATE_CHANGED,
            "[NetworkCoordinator] Debounce complete ({reason}) | Desired state matches applied state ({}) -> No-Op.",
            fresh_state.masked()
        );
        return None;
    }

    // Re-check after blocking network detection: if a frontend recovery rebuild
    // was announced or started while detection ran, defer instead of launching
    // a competing reload.
    if should_wait_for_external_apply(external_apply_pending(), waited_since.elapsed()) {
        return Some(reason);
    }

    emit_info!(
        System,
        SYS_NETWORK_STATE_CHANGED,
        "[NetworkCoordinator] Scheduling rule reconciliation to state {} triggered by {reason}.",
        fresh_state.masked()
    );

    // Trigger single-flight rule apply
    trigger_single_flight_apply(app, shared, reason, fresh_state);
    None
}

/// Schedules `prism_apply` ensuring at most one execution is active at any time.
fn trigger_single_flight_apply(
    app: &AppHandle,
    shared: &CoordinatorShared,
    reason: NetworkChangeReason,
    target_state: NetworkState,
) {
    if shared.shutdown.load(Ordering::Acquire) {
        return;
    }
    if shared
        .is_applying
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        if let Ok(mut m) = shared.metrics.lock() {
            m.pending_reruns += 1;
        }
        emit_info!(
            System,
            SYS_NETWORK_STATE_CHANGED,
            "[NetworkCoordinator] Apply task already in-flight; marking pending rerun for {reason}."
        );
        // Store pending_rerun FIRST, then re-check is_applying.
        shared.pending_rerun.store(true, Ordering::SeqCst);
        // Re-check: the worker may have released is_applying between the
        // failed CAS and the store above.
        if shared
            .is_applying
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            // The second CAS succeeded — the apply will run now, so
            // correct the prematurely-incremented pending_reruns counter.
            if let Ok(mut m) = shared.metrics.lock() {
                m.pending_reruns = m.pending_reruns.saturating_sub(1);
            }
            shared.pending_rerun.store(false, Ordering::SeqCst);
        } else {
            return;
        }
    }

    let app_clone = app.clone();
    let applied_state_clone = Arc::clone(&shared.applied_state);
    let is_applying_clone = Arc::clone(&shared.is_applying);
    let pending_rerun_clone = Arc::clone(&shared.pending_rerun);
    let consecutive_failures_clone = Arc::clone(&shared.consecutive_failures);
    let consecutive_deferred_clone = Arc::clone(&shared.consecutive_deferred);
    let metrics_clone = Arc::clone(&shared.metrics);
    let shutdown_clone = Arc::clone(&shared.shutdown);
    let shutdown_notify_clone = Arc::clone(&shared.shutdown_notify);

    let worker_handle = tauri::async_runtime::spawn(async move {
        let mut current_reason = reason;
        let mut active_target = target_state;
        loop {
            if shutdown_clone.load(Ordering::Acquire) {
                is_applying_clone.store(false, Ordering::SeqCst);
                return;
            }
            if let Ok(mut m) = metrics_clone.lock() {
                m.apply_started += 1;
            }

            let shutdown_wait = shutdown_notify_clone.notified();
            tokio::pin!(shutdown_wait);
            shutdown_wait.as_mut().enable();
            if shutdown_clone.load(Ordering::Acquire) {
                is_applying_clone.store(false, Ordering::SeqCst);
                return;
            }

            let outcome = tokio::select! {
                biased;
                () = &mut shutdown_wait => {
                    is_applying_clone.store(false, Ordering::SeqCst);
                    return;
                }
                res = run_prism_apply_task(
                    &app_clone,
                    &current_reason,
                    &active_target,
                    Arc::clone(&shutdown_clone),
                ) => res,
            };

            if shutdown_clone.load(Ordering::Acquire) {
                is_applying_clone.store(false, Ordering::SeqCst);
                return;
            }

            match outcome {
                ApplyOutcome::Applied => {
                    // Apply succeeded: mark applied_state and reset both counters
                    if let Ok(mut g) = applied_state_clone.lock() {
                        *g = Some(active_target.clone());
                    }
                    consecutive_failures_clone.store(0, Ordering::SeqCst);
                    consecutive_deferred_clone.store(0, Ordering::SeqCst);
                    if let Ok(mut m) = metrics_clone.lock() {
                        m.apply_succeeded += 1;
                    }
                }
                ApplyOutcome::Failed => {
                    consecutive_failures_clone
                        .try_update(SeqCst, SeqCst, |v| Some(v.saturating_add(1)))
                        .ok();
                    consecutive_deferred_clone.store(0, Ordering::SeqCst);
                    if let Ok(mut m) = metrics_clone.lock() {
                        m.apply_failed += 1;
                    }
                }
                ApplyOutcome::Deferred => {
                    // Core not running — increment deferred counter for backoff.
                    // Do NOT increment consecutive_failures.
                    consecutive_deferred_clone
                        .try_update(SeqCst, SeqCst, |v| Some(v.saturating_add(1)))
                        .ok();
                    if let Ok(mut m) = metrics_clone.lock() {
                        m.apply_deferred += 1;
                    }
                }
            }

            if shutdown_clone.load(Ordering::Acquire) {
                is_applying_clone.store(false, Ordering::SeqCst);
                return;
            }

            if pending_rerun_clone.swap(false, Ordering::SeqCst) {
                // Re-sample latest ground-truth network state before rerun,
                // aborting immediately if coordinator shutdown fires while waiting.
                let Some(Some(latest)) = await_or_shutdown_signal(
                    &shutdown_clone,
                    &shutdown_notify_clone,
                    detect_via_spawn_blocking(super::detector::detect_network_state_uncached),
                )
                .await
                else {
                    // Release the single-flight guard, otherwise no further
                    // apply can ever start.
                    is_applying_clone.store(false, Ordering::SeqCst);
                    break;
                };
                current_reason = NetworkChangeReason::Polling;
                active_target = latest;
                continue;
            }

            // Release is_applying first, then re-check pending_rerun to close the
            // lost-wakeup window. A trigger arriving between the swap above and
            // this store would otherwise set pending_rerun with no worker to
            // consume it.
            //
            // If `run_prism_apply_task` panics, this code will NOT execute,
            // but the supervisor task below detects the panic via
            // `JoinHandle::await` returning `Err` and clears `is_applying`.
            is_applying_clone.store(false, Ordering::SeqCst);
            if shutdown_clone.load(Ordering::Acquire)
                || !pending_rerun_clone.swap(false, Ordering::SeqCst)
            {
                return;
            }
            // Re-acquire ownership; if another worker already took it, that
            // worker will handle the rerun.
            if is_applying_clone
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            current_reason = NetworkChangeReason::Polling;
            let Some(Some(latest)) = await_or_shutdown_signal(
                &shutdown_clone,
                &shutdown_notify_clone,
                detect_via_spawn_blocking(super::detector::detect_network_state_uncached),
            )
            .await
            else {
                is_applying_clone.store(false, Ordering::SeqCst);
                return;
            };
            active_target = latest;
        }
    });

    // Supervisor: if the apply worker panics (Tokio catches the panic by
    // default, so the runtime keeps running), `JoinHandle::await` returns
    // `Err`. Clear `is_applying` so the coordinator is not permanently stuck,
    // and increment `consecutive_failures` so the MAX_CONSECUTIVE_FAILURES cap
    // engages.
    let supervisor_is_applying = Arc::clone(&shared.is_applying);
    let supervisor_failures = Arc::clone(&shared.consecutive_failures);
    tauri::async_runtime::spawn(async move {
        if worker_handle.await.is_err() {
            supervisor_is_applying.store(false, Ordering::SeqCst);
            supervisor_failures
                .try_update(SeqCst, SeqCst, |v| Some(v.saturating_add(1)))
                .ok();
        }
    });
}

/// Layer 1: Validate HTTP transport status code (must be 2xx).
#[must_use]
pub fn validate_http_status(http_status: Option<u16>) -> bool {
    http_status.is_some_and(super::is_http_success)
}

/// Layer 2: Validate application payload ACK (must explicitly confirm Some(true)).
#[must_use]
pub fn verify_hot_reload_ack(result_value: &serde_json::Value) -> Option<bool> {
    result_value
        .get("status")
        .and_then(|s| s.get("hot_reload_success"))
        .and_then(serde_json::Value::as_bool)
        .or_else(|| {
            result_value
                .get("hot_reload_success")
                .and_then(serde_json::Value::as_bool)
        })
}

/// Parse a raw JSON response into a strongly-typed `CoreApplyResult` using strictly structured fields.
/// ZERO string heuristics, ZERO fallback status guessing.
#[must_use]
pub fn parse_apply_result(value: &serde_json::Value) -> CoreApplyResult {
    let http_status = value
        .get("status")
        .and_then(|s| s.get("http_status"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|c| u16::try_from(c).ok())
        .or_else(|| {
            value
                .get("http_status")
                .and_then(serde_json::Value::as_u64)
                .and_then(|c| u16::try_from(c).ok())
        });

    let hot_reload_success = verify_hot_reload_ack(value);

    CoreApplyResult {
        http_status,
        hot_reload_success,
    }
}

/// Composite validation: Ensures both Layer 1 (HTTP 2xx) AND Layer 2 (Application ACK)
/// are strictly satisfied with fail-closed semantics.
#[must_use]
pub fn verify_core_apply_success(result: &CoreApplyResult) -> bool {
    result.is_success()
}

/// Outcome of a Prism apply attempt.
enum ApplyOutcome {
    /// Apply succeeded — `applied_state` was updated and the failure counter reset.
    Applied,
    /// Apply failed (compile error, HTTP rejection, timeout) — increment the failure counter.
    Failed,
    /// Core is not running — do NOT increment the failure counter; reconcile later.
    Deferred,
}

/// Executes Prism rule compilation and Mihomo hot-reload.
async fn run_prism_apply_task(
    app: &AppHandle,
    reason: &NetworkChangeReason,
    target_state: &NetworkState,
    shutdown: Arc<AtomicBool>,
) -> ApplyOutcome {
    // Check if Mihomo core is running.
    //
    // 1. If a `Child` handle exists (normal mode), verify liveness via
    //    `try_wait()`. If the process exited, the port is stale — treat as
    //    not running so the apply is deferred instead of counted as a failure.
    // 2. If no `Child` handle exists (macOS TUN mode where the root-owned
    //    process is managed externally), fall back to `last_port().is_some()`.
    //    Known limitation: a stale port after an unexpected TUN exit cannot
    //    be detected here. The frontend mitigates via WS disconnection and
    //    API failure detection.
    let is_core_running = {
        if let Some(core_state) = app.try_state::<crate::CoreState>() {
            if let Ok(mut guard) = core_state.0.lock() {
                if guard.native_session().is_some() {
                    return ApplyOutcome::Deferred;
                }
                match guard.process_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(None) => true,
                        Ok(Some(_)) => false,
                        Err(_) => guard.last_port().is_some(),
                    },
                    None => guard.last_port().is_some(),
                }
            } else {
                emit_warn!(
                    System,
                    SYS_NETWORK_COORDINATOR_ERROR,
                    "CoreState mutex poisoned — cannot verify core running state"
                );
                false
            }
        } else {
            false
        }
    };

    if !is_core_running {
        // Core is not running. Do not mark the state as applied; the
        // coordinator must reconcile once the core is available.
        emit_info!(
            System,
            SYS_NETWORK_STATE_CHANGED,
            "[NetworkCoordinator] Core not running; deferring apply for {reason} transition to {}",
            target_state.masked()
        );
        return ApplyOutcome::Deferred;
    }

    let prism_state = if let Some(s) = app.try_state::<crate::prism::PrismState>() {
        s
    } else {
        emit_warn!(
            System,
            SYS_NETWORK_COORDINATOR_ERROR,
            "[NetworkCoordinator] PrismState is not registered in Tauri state; cannot apply rules for {reason}."
        );
        return ApplyOutcome::Failed;
    };

    match tokio::time::timeout(
        APPLY_TIMEOUT,
        prism_state.apply_internal_cancellable(None, true, Some(Arc::clone(&shutdown))),
    )
    .await
    {
        Ok(Ok((outcome, _))) => {
            let apply_ok = verify_core_apply_success(&outcome);

            if !apply_ok {
                if shutdown.load(Ordering::Acquire) {
                    return ApplyOutcome::Deferred;
                }
                emit_warn!(
                    System,
                    SYS_NETWORK_COORDINATOR_ERROR,
                    "[NetworkCoordinator] Prism rules compiled and saved, but Mihomo hot-reload (PUT /configs) rejected. Scheduling reconciliation retry."
                );
                return ApplyOutcome::Failed;
            }

            emit_info!(
                System,
                SYS_NETWORK_COORDINATOR_APPLIED,
                "[NetworkCoordinator] Prism rules successfully compiled, applied, and verified via Mihomo PUT /configs (HTTP 2xx) following {reason} transition to {}",
                target_state.masked()
            );
            ApplyOutcome::Applied
        }
        Ok(Err(e)) => {
            if shutdown.load(Ordering::Acquire) {
                return ApplyOutcome::Deferred;
            }
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "[NetworkCoordinator] Prism rule re-apply failed ({reason}): {e}"
            );
            ApplyOutcome::Failed
        }
        Err(_) => {
            if shutdown.load(Ordering::Acquire) {
                return ApplyOutcome::Deferred;
            }
            // The timeout drops the future, but `apply_internal` runs inside
            // `spawn_blocking`, which cannot be cancelled. The blocking task
            // continues in the background, holding the Prism mutex.
            // This is safe because:
            // 1. The worker releases `is_applying`, so a new trigger can start.
            // 2. However, the new trigger's `apply_internal` also calls
            //    `lock_critical`, which blocks until the old `spawn_blocking`
            //    releases the Prism mutex. This provides serialization at the
            //    mutex level, preventing true overlap.
            // 3. The abandoned task's result is dropped (the future was timed
            //    out), so it will NOT update `applied_state`. The next polling
            //    tick will detect the mismatch and retry reconciliation.
            emit_warn!(
                System,
                SYS_NETWORK_COORDINATOR_ERROR,
                "[NetworkCoordinator] Prism apply timed out after {}s ({reason}). \
                The blocking task continues holding the Prism mutex; \
                a new apply will block on lock_critical until it completes.",
                APPLY_TIMEOUT.as_secs()
            );
            ApplyOutcome::Failed
        }
    }
}

/// Serialize a `NetworkState` into a JSON value with the SSID masked for privacy.
fn masked_network_state_json(state: &NetworkState) -> serde_json::Value {
    serde_json::json!({
        "interface_type": state.interface_type,
        "is_connected": state.is_connected,
        "ssid": state.ssid.as_deref().map(|_| "***"),
    })
}
