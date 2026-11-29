// @ts-check
// ═══════════════════════════════════════════════════════════════════════════════
//  backend-events.js — Global Backend Event Listener
// ═══════════════════════════════════════════════════════════════════════════════
//  Registers backend-event and prism-event listeners at app startup.
//  Events are accumulated in _extLogEvents for the logs page to render.
//  Fatal/Error events trigger immediate Toast notifications.
// ═══════════════════════════════════════════════════════════════════════════════

import { listen, clearProviderCache, isIpcAvailable, runtimeDnsReady, speedTestReadyGeneration } from '../api.js';
import { Bus, Events } from '../ui/events.js';
import { showNotification } from '../ui/notifications.js';
import { createLogger } from '../utils/logger.js';

const logger = createLogger('backend-events');

// ── State ─────────────────────────────────────────────────────────────────────

/** @type {Array<{ type: string, message: string, timestamp: string, source?: string, data?: any }>} */
let _extLogEvents = [];

/** @type {Set<string>} */
const _recentErrors = new Set();

/** @type {(() => Promise<void>) | null} */
let _prismEventUnlisten = null;

/** @type {(() => Promise<void>) | null} */
let _backendEventUnlisten = null;
/** @type {(() => Promise<void>) | null} */
let _diagnosticsUnlisten = null;
let _diagnosticsEpoch = 0;
let _diagnosticsEvents = 0;
let _diagnosticsNotifications = 0;
let _diagnosticsRegistrationFailed = false;
/** @type {ReturnType<typeof setTimeout> | null} */
let _diagnosticsRetry = null;
/** @type {Promise<void> | null} */
let _diagnosticsRegistration = null;
const DIAGNOSTICS_REGISTRATION_TIMEOUT_MS = 5000;
/** @type {ReturnType<typeof setTimeout> | null} */
let _dnsReadinessRetry = null;
/** @type {(() => void)|null} */
let _stopDiagnosticsFallback = null;

/** Poll while the one bridge registration is unresolved or keeps failing.
 * @param {number} epoch @param {number|null|undefined} initialGeneration @returns {() => void}
 */
function startDiagnosticsFallback(epoch, initialGeneration) {
    let stopped = false;
    /** @type {ReturnType<typeof setTimeout>|null} */
    let timer = null;
    /** @type {number|null|undefined} */
    let previousGeneration = Number.isSafeInteger(initialGeneration) ? initialGeneration : undefined;
    /** @type {boolean|null|undefined} */
    let previousReady;
    const current = () => !stopped && epoch === _diagnosticsEpoch;
    const poll = async () => {
        if (!current()) return;
        const notifications = _diagnosticsNotifications;
        const before = await speedTestReadyGeneration().catch(() => null);
        if (!current()) return;
        const ready = await runtimeDnsReady().catch(() => null);
        if (!current()) return;
        const after = await speedTestReadyGeneration().catch(() => null);
        if (!current()) return;
        if (previousGeneration !== after) {
            previousGeneration = after;
            clearProviderCache();
            Bus.emit(Events.DIAGNOSTICS_INVALIDATED);
        }
        const stable = Number.isSafeInteger(before) && before === after && notifications === _diagnosticsNotifications;
        const observedReady = stable && typeof ready === 'boolean' ? ready : null;
        // A generation change alone cannot distinguish a reload from our DNS
        // overlay write. Do not turn a stable-ready poll into a write loop.
        if (typeof observedReady === 'boolean' && previousReady !== observedReady) Bus.emit(Events.DNS_RECONCILE, { ready: observedReady });
        previousReady = observedReady;
        if (current()) timer = setTimeout(() => { timer = null; void poll(); }, 3000);
    };
    void poll();
    return () => { stopped = true; if (timer !== null) clearTimeout(timer); timer = null; };
}

/** Keep one catch-up pending until the bridge can report runtime readiness.
 * @param {number} epoch @param {number} events
 */
function scheduleDnsReadinessRetry(epoch, events) {
    if (_dnsReadinessRetry !== null || epoch !== _diagnosticsEpoch || events !== _diagnosticsEvents) return;
    _dnsReadinessRetry = setTimeout(async () => {
        _dnsReadinessRetry = null;
        if (epoch !== _diagnosticsEpoch || events !== _diagnosticsEvents) return;
        const notifications = _diagnosticsNotifications;
        const ready = await runtimeDnsReady().catch(() => null);
        if (epoch !== _diagnosticsEpoch || events !== _diagnosticsEvents) return;
        if (notifications !== _diagnosticsNotifications || typeof ready !== 'boolean') {
            scheduleDnsReadinessRetry(epoch, events);
            return;
        }
        Bus.emit(Events.DNS_RECONCILE, { ready });
    }, 3000);
}

function ensureDiagnosticsListener() {
    if (!isIpcAvailable()) return null;
    if (_diagnosticsUnlisten !== null || _diagnosticsRegistration !== null) return _diagnosticsRegistration;
    if (_diagnosticsRetry !== null) clearTimeout(_diagnosticsRetry);
    _diagnosticsRetry = null;
    const epoch = _diagnosticsEpoch;
    const notificationsAtRegistration = _diagnosticsNotifications;
    /** @type {Map<number, number>} Proven selection-preserving transition ranges observed during registration. */
    const preservedTransitions = new Map();
    let catchingUp = true;
    /** @type {number|null|undefined} */
    let initialGeneration;
    const generationBeforeRegistration = speedTestReadyGeneration().catch(() => null).then((generation) => {
        initialGeneration = generation;
        return generation;
    });
    const ensureFallback = () => {
        if (epoch === _diagnosticsEpoch && !_stopDiagnosticsFallback) {
            _stopDiagnosticsFallback = startDiagnosticsFallback(epoch, initialGeneration);
        }
    };
    const attempt = (async () => {
        const registration = listen('diagnostics-invalidated', (event) => {
            if (epoch !== _diagnosticsEpoch) return;
            _diagnosticsNotifications++;
            if (event?.payload?.restoreRuntime === true || event?.payload?.reloadUnconfirmed === true) _diagnosticsEvents++;
            if (event?.payload?.selectionsPreserved === true
                && event?.payload?.restoreRuntime !== true && event?.payload?.reloadUnconfirmed !== true) {
                const previous = event.payload.previousGeneration;
                const generation = event.payload.generation;
                if (catchingUp && Number.isSafeInteger(previous) && Number.isSafeInteger(generation) && generation > previous) {
                    preservedTransitions.set(previous, generation);
                }
                clearProviderCache({ selectionsPreserved: true });
            } else { preservedTransitions.clear(); clearProviderCache(); }
            Bus.emit(Events.DIAGNOSTICS_INVALIDATED, event?.payload);
            // Only confirmed background config replacement requests DNS
            // restoration. The DNS overlay's own invalidation must not loop.
            if (event?.payload?.restoreRuntime === true) Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
            else if (event?.payload?.reloadUnconfirmed === true) Bus.emit(Events.CONFIG_UPDATED, { reloaded: false, restoreRuntime: true });
        });
        /** @type {ReturnType<typeof setTimeout> | undefined} */
        let timer;
        let registrationSettled = false;
        const stopFallback = () => {
            registrationSettled = true;
            _stopDiagnosticsFallback?.();
            _stopDiagnosticsFallback = null;
        };
        try {
            // The bridge cannot cancel a pending registration. Warn once but
            // keep its slot until it settles, rather than leaking callbacks on retries.
            timer = setTimeout(() => {
                if (epoch !== _diagnosticsEpoch || registrationSettled) return;
                logger.warn('Diagnostic listener registration is still pending');
                ensureFallback();
            }, DIAGNOSTICS_REGISTRATION_TIMEOUT_MS);
            const unlisten = await registration;
            clearTimeout(timer);
            if (epoch === _diagnosticsEpoch) stopFallback();
            if (epoch !== _diagnosticsEpoch) { await unlisten?.(); return; }
            _diagnosticsUnlisten = unlisten;
            // Reload notifications may have been emitted before registration
            // completed, including a successful first attempt.
            const [before, after] = await Promise.all([generationBeforeRegistration, speedTestReadyGeneration().catch(() => null)]);
            if (epoch !== _diagnosticsEpoch) return;
            let covered = before;
            while (covered !== null && covered !== after && preservedTransitions.has(covered)) covered = preservedTransitions.get(covered) ?? null;
            catchingUp = false;
            preservedTransitions.clear();
            const unchanged = !_diagnosticsRegistrationFailed && before !== null && before === after
                && notificationsAtRegistration === _diagnosticsNotifications;
            if (unchanged) {
                // No missed transition: preserve an active latency/download pass.
            } else if (!_diagnosticsRegistrationFailed && before !== null && covered === after) {
                clearProviderCache({ selectionsPreserved: true });
                Bus.emit(Events.DIAGNOSTICS_INVALIDATED, { rulesChanged: false, selectionsPreserved: true });
            } else {
                clearProviderCache();
                Bus.emit(Events.DIAGNOSTICS_INVALIDATED);
            }
            const eventsBeforeRead = _diagnosticsEvents;
            let notificationsBeforeRead = _diagnosticsNotifications;
            let ready = await runtimeDnsReady().catch(() => null);
            if (epoch === _diagnosticsEpoch && eventsBeforeRead === _diagnosticsEvents
                && notificationsBeforeRead !== _diagnosticsNotifications) {
                notificationsBeforeRead = _diagnosticsNotifications;
                ready = await runtimeDnsReady().catch(() => null);
                if (notificationsBeforeRead !== _diagnosticsNotifications) ready = null;
            }
            for (let retry = 0; ready === null && retry < 3
                && epoch === _diagnosticsEpoch && eventsBeforeRead === _diagnosticsEvents; retry++) {
                await new Promise((resolve) => setTimeout(resolve, 250 * (retry + 1)));
                if (epoch !== _diagnosticsEpoch || eventsBeforeRead !== _diagnosticsEvents) break;
                notificationsBeforeRead = _diagnosticsNotifications;
                ready = await runtimeDnsReady().catch(() => null);
                if (notificationsBeforeRead !== _diagnosticsNotifications) ready = null;
            }
            if (epoch === _diagnosticsEpoch && eventsBeforeRead === _diagnosticsEvents
                && notificationsBeforeRead === _diagnosticsNotifications && typeof ready === 'boolean') {
                Bus.emit(Events.DNS_RECONCILE, { ready });
            } else scheduleDnsReadinessRetry(epoch, eventsBeforeRead);
        } catch (error) {
            registrationSettled = true;
            logger.warn('Diagnostic reload listener could not be registered', error);
            if (epoch === _diagnosticsEpoch) {
                ensureFallback();
                // A reload could have been missed before this retry began.
                _diagnosticsRegistrationFailed = true;
                _diagnosticsRetry = setTimeout(() => {
                    _diagnosticsRetry = null;
                    if (epoch === _diagnosticsEpoch) void ensureDiagnosticsListener();
                }, 3000);
            }
        } finally {
            clearTimeout(timer);
        }
    })();
    _diagnosticsRegistration = attempt;
    void attempt.finally(() => {
        if (_diagnosticsRegistration === attempt) _diagnosticsRegistration = null;
    });
    return attempt;
}

/** @type {Set<(entry: { type: string, message: string, timestamp: string, source?: string, data?: any }) => void>} */
const _eventSubscribers = new Set();

// ── Internal Helpers ─────────────────────────────────────────────────────────

/**
 * Format a timestamp for log display.
 * Uses the provided epoch-ms timestamp, or falls back to current time.
 * @param {number} [timestampMs]
 * @returns {string}
 */
function _formatTimestamp(timestampMs) {
    return (timestampMs && timestampMs > 0)
        ? new Date(timestampMs).toLocaleTimeString('en-US', { hour12: false, hour: '2-digit', minute: '2-digit', second: '2-digit' })
        : new Date().toLocaleTimeString('en-US', { hour12: false, hour: '2-digit', minute: '2-digit', second: '2-digit' });
}

/**
 * Push an event into the accumulated buffer and notify the logs page subscriber.
 * Shared by both the backend-event and prism-event handlers.
 * @param {{ type: string, message: string, timestamp: string, source?: string, data?: any }} entry
 */
function _pushEvent(entry) {
    _extLogEvents.push(entry);
    if (_extLogEvents.length > 500) {
        _extLogEvents = _extLogEvents.slice(-500);
    }
    for (const cb of _eventSubscribers) {
        try {
            cb(entry);
        } catch (e) {
            // Subscriber failure should not block event ingestion or toast handling
            logger.warn('Event subscriber threw', e);
        }
    }
}

// ── Event Handlers ───────────────────────────────────────────────────────────

/** PrismEvent variant names for tagged-enum payload detection. */
const PRISM_VARIANTS = ['ConfigReloaded', 'PatchFailed', 'PatchApplied', 'WatcherEvent', 'WatcherStatus', 'RulesChanged'];

/**
 * Normalize a PrismEvent payload into { type, data }.
 * Handles both flattened and tagged-enum formats.
 * @param {any} payload
 * @returns {{ type: string, data: any }}
 */
function _normalizePrismPayload(payload) {
    if (payload.type && typeof payload.type === 'string') {
        // Flattened format: { "type": "ConfigReloaded", ... }
        return { type: payload.type, data: payload };
    }
    // Tagged enum format: { "ConfigReloaded": { ... } }
    for (const v of PRISM_VARIANTS) {
        if (payload[v] !== undefined) {
            return { type: v, data: payload[v] };
        }
    }
    return { type: 'Unknown', data: payload };
}

/**
 * Extract added/removed/modified counts from a PrismEvent data object.
 * @param {any} data
 * @returns {{ added: number, removed: number, modified: number }}
 */
function _extractChanges(data) {
    return {
        added: data.added || data.added_count || 0,
        removed: data.removed || data.removed_count || 0,
        modified: data.modified || data.modified_count || 0,
    };
}

/**
 * Format added/removed/modified stat parts from a PrismEvent data object.
 * @param {any} data
 * @param {boolean} [labels=false] - when true, include descriptive labels
 *   (e.g. `+3 added` instead of `+3`).
 * @returns {string[]}
 */
function _formatStatParts(data, labels = false) {
    const { added, removed, modified } = _extractChanges(data);
    const parts = [];
    if (added) parts.push(labels ? `+${added} added` : `+${added}`);
    if (removed) parts.push(labels ? `-${removed} removed` : `-${removed}`);
    if (modified) parts.push(labels ? `~${modified} modified` : `~${modified}`);
    return parts;
}

/**
 * Type-to-formatter map for PrismEvent types.
 * Each formatter receives the `data` object and returns a display string.
 * @type {Record<string, (data: any) => string>}
 */
const PRISM_FORMATTERS = {
    WatcherStatus: (d) => (d.running ? `Watching ${d.watching_count} dir(s)` : 'Watch stopped'),

    PatchApplied: (d) => {
        const stats = _formatStatParts(d);
        const pid = d.patch_id || d.id || '';
        const statsStr = stats.length ? ` [${stats.join(' ')}]` : '';
        const elapsed = d.duration || d.elapsed;
        const dur = elapsed ? ` in ${elapsed}` : '';
        return `${pid}${statsStr}${dur}`.trim() || 'patch applied';
    },

    RulesChanged: (d) => {
        const parts = _formatStatParts(d, true);
        return parts.length ? parts.join(', ') : 'no changes';
    },
};

/**
 * Format a human-readable message for a PrismEvent.
 * @param {string} type
 * @param {any} data
 * @returns {string}
 */
function _formatPrismMessage(type, data) {
    if (typeof data !== 'object' || data === null) {
        return String(data);
    }

    if (data.message) return String(data.message);
    if (data.error) return String(data.error);
    if (data.file) return `${data.change_type || 'changed'}: ${data.file}`;

    // Object.hasOwn() requires Safari 15.4+; this codebase supports
    // pre-Safari 14 (see replaceChildren polyfill in main.js).
    const formatter = Object.prototype.hasOwnProperty.call(PRISM_FORMATTERS, type) // NOSONAR
        ? PRISM_FORMATTERS[type]
        : null;
    return (formatter ?? JSON.stringify)(data);
}

/**
 * Handler for `backend-event` — structured log events from the Rust backend.
 * Covers all BackendModule variants (Core, Prism, Frontend, …).
 * Fatal/Error events from non-frontend modules trigger Toast notifications.
 * @param {{ payload: any }} event
 */
function _handleBackendEvent(event) {
    const payload = event?.payload;
    if (!payload || typeof payload !== 'object') return;
    const { level, module, code, message, timestamp } = payload;
    if (!level || !module) return;

    // Normalize code/message — defensive against malformed payloads.
    const text = message ?? '';
    const codePart = (code !== undefined && code !== null) ? `#${code} ` : '';
    const formatted = `[${module}] ${codePart}${text}`.trimEnd();

    _pushEvent({
        type: level,
        message: formatted,
        timestamp: _formatTimestamp(timestamp),
        source: 'backend',
    });

    // Fatal/Error → Toast notification (dedup by module:code, 10s window)
    // Skip frontend-originated events to prevent feedback loops:
    // frontend error → backend → frontend toast → backend log → …
    if ((level === 'fatal' || level === 'error') && module !== 'frontend') {
        const key = (code !== undefined && code !== null)
            ? `${module}:${code}`
            : `${module}:${text}`;
        if (_recentErrors.has(key)) return;
        _recentErrors.add(key);
        setTimeout(() => _recentErrors.delete(key), 10_000);
        showNotification(
            `[${module}] ${text}`,
            level === 'fatal' ? 'error' : 'warning',
            null,
            { log: false }, // Already logged via emit_backend_event
        );
    }
}

/**
 * Handler for `prism-event` — Prism engine lifecycle events.
 * Supports both flattened and tagged-enum payload formats.
 * @param {{ payload: any }} event
 */
function _handlePrismEvent(event) {
    const payload = event?.payload;
    if (!payload || payload.__diag) return;

    const { type, data } = _normalizePrismPayload(payload);
    const message = _formatPrismMessage(type, data);

    _pushEvent({
        type,
        message,
        timestamp: _formatTimestamp(),
        // Raw payload: the logs page formats it in the UI language.
        data: (data && typeof data === 'object') ? data : undefined,
    });
}

// ── Public API ────────────────────────────────────────────────────────────────

/**
 * Subscribe to new events. Multiple subscribers can coexist.
 * Returns an unsubscribe function for clean teardown.
 * @param {(entry: { type: string, message: string, timestamp: string, source?: string, data?: any }) => void} callback
 * @returns {() => void}
 */
export function subscribeToEvents(callback) {
    _eventSubscribers.add(callback);
    return () => { _eventSubscribers.delete(callback); };
}

/**
 * Unsubscribe a specific callback from new events.
 * @param {(entry: { type: string, message: string, timestamp: string, source?: string, data?: any }) => void} callback
 */
export function unsubscribeFromEvents(callback) {
    _eventSubscribers.delete(callback);
}

/**
 * Get accumulated events (for logs page to render).
 * @returns {Array<{ type: string, message: string, timestamp: string, source?: string, data?: any }>}
 */
export function getExtLogEvents() {
    return _extLogEvents;
}

/**
 * Clear all accumulated events.
 */
export function clearExtLogEvents() {
    _extLogEvents = [];
}

/**
 * Register global backend-event and prism-event listeners.
 *
 * The `backend-event` listener is registered first and its failure
 * **propagates** to the caller — without it, all frontend log forwarding
 * is silently lost (the backend dispatches via `eval()` with zero
 * buffering). The caller's `.catch()` handler will fire if this fails,
 * allowing a fallback to console-only logging.
 *
 * The `prism-event` listener is registered second; its failure is
 * silently swallowed (non-critical — Prism events are informational).
 *
 * **Must be awaited before any `forwardToBackend()` calls** to guarantee no
 * events are lost.
 *
 * Call once at app startup.
 * @returns {Promise<void>}
 * @throws {Error} If the `backend-event` listener cannot be registered
 *   (e.g. Tauri IPC unavailable in browser dev mode).
 */
export async function initBackendEventListeners() {
    // Already initialized
    if (_backendEventUnlisten && _prismEventUnlisten && _diagnosticsUnlisten) return;
    // Diagnostic recovery must not depend on logging listener availability.
    void ensureDiagnosticsListener();

    // backend-event listener — awaited directly so failures reach the caller.
    //
    // This is the critical path: without it, all frontend logs forwarded
    // via forwardToBackend() are permanently lost (emit_to_main() dispatches
    // via eval() with zero buffering). If this fails, the caller must know
    // so it can fall back to console-only logging.
    //
    // We do NOT swallow this error — let it propagate so the caller's
    // .catch() handler actually fires.
    if (!_backendEventUnlisten) {
        _backendEventUnlisten = await listen('backend-event', _handleBackendEvent);
    }

    // prism-event listener — non-critical, failure is silently ignored.
    // Prism events (rule changes, watcher status) are informational; the
    // app functions normally without them.
    if (!_prismEventUnlisten) {
        try {
            _prismEventUnlisten = await listen('prism-event', _handlePrismEvent);
        } catch {
            // Tauri event API not available (e.g. browser dev mode)
        }
    }
}

/**
 * Cleanup function for app shutdown.
 * @returns {void}
 */
export function cleanupBackendEventListeners() {
    _diagnosticsEpoch++;
    _stopDiagnosticsFallback?.();
    _stopDiagnosticsFallback = null;
    _diagnosticsRegistrationFailed = false;
    if (_diagnosticsRetry !== null) clearTimeout(_diagnosticsRetry);
    _diagnosticsRetry = null;
    if (_dnsReadinessRetry !== null) clearTimeout(_dnsReadinessRetry);
    _dnsReadinessRetry = null;
    _diagnosticsRegistration = null;
    for (const unlisten of [_prismEventUnlisten, _backendEventUnlisten, _diagnosticsUnlisten]) {
        unlisten?.().catch((/** @type {unknown} */ err) => {
            logger.warn('unlisten failed:', err);
        });
    }
    _prismEventUnlisten = null;
    _backendEventUnlisten = null;
    _diagnosticsUnlisten = null;
}
