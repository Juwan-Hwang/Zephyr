// @ts-check
/**
 * Lightweight event bus for decoupled module communication.
 * Replaces window.dispatchEvent / window.addEventListener patterns.
 *
 * Features:
 *   - Map<string, Set<Function>> internal storage for O(1) add/remove
 *   - Wildcard '*' listeners receive ALL events
 *   - maxListeners warning (default 50, mirrors Node.js EventEmitter)
 *   - offAll(event) bulk removal
 *   - listenerCount(event) introspection
 *   - Error isolation per handler to prevent cascade failures
 */

const WILDCARD = '*';

import { uiLogger } from '../utils/logger.js';

class EventBus {
    /**
     * @param {number} [maxListeners=50] - Default max listeners per event before warning.
     */
    constructor(maxListeners = 50) {
        /** @type {Map<string, Set<Function>>} */
        this._handlers = new Map();

        /** @type {Set<Function>} */
        this._wildcards = new Set();

        /** @type {number} */
        this._maxListeners = maxListeners;

        /**
         * Tracks which events have already emitted a maxListeners warning,
         * so the warning fires at most once per event (like Node.js).
         * @type {Set<string>}
         * @private
         */
        this._maxListenersWarned = new Set();
    }

    // -----------------------------------------------------------------------
    // Static helpers
    // -----------------------------------------------------------------------

    /**
     * Change the default maxListeners for this instance.
     * Setting to 0 disables the warning entirely.
     * @param {number} n
     */
    setMaxListeners(n) {
        if (typeof n !== 'number' || n < 0) {
            throw new RangeError('maxListeners must be a non-negative number');
        }
        this._maxListeners = n;
        // Reset warning state so new limit takes effect immediately
        this._maxListenersWarned.clear();
    }

    // -----------------------------------------------------------------------
    // Core API
    // -----------------------------------------------------------------------

    /**
     * Subscribe to an event.
     * @param {string} event - Event name, or '*' for wildcard.
     * @param {Function} fn - Handler function
     * @returns {Function} Unsubscribe function
     */
    on(event, fn) {
        if (typeof fn !== 'function') {
            throw new TypeError('Listener must be a function');
        }

        if (event === WILDCARD) {
            this._wildcards.add(fn);
            return () => this._wildcards.delete(fn);
        }

        if (!this._handlers.has(event)) {
            this._handlers.set(event, new Set());
        }
        const handlers = this._handlers.get(event);
        if (!handlers) return () => {};
        handlers.add(fn);

        // maxListeners warning (mirrors Node.js EventEmitter behavior)
        if (
            this._maxListeners > 0 &&
            handlers.size === this._maxListeners + 1 &&
            !this._maxListenersWarned.has(event)
        ) {
            this._maxListenersWarned.add(event);
            uiLogger.warn(
                `Possible EventBus memory leak detected. ` +
                `"${event}" has ${handlers.size} listeners. ` +
                `Use Bus.setMaxListeners() to increase the limit.`
            );
        }

        return () => this.off(event, fn);
    }

    /**
     * Subscribe to an event, but only fire once.
     * @param {string} event
     * @param {Function} fn
     * @returns {Function} Unsubscribe function
     */
    once(event, fn) {
        const wrapper = (/** @type {...*} */ ...args) => {
            this.off(event, wrapper);
            fn(...args);
        };
        return this.on(event, wrapper);
    }

    /**
     * Unsubscribe a specific handler from an event.
     * @param {string} event
     * @param {Function} fn
     */
    off(event, fn) {
        if (event === WILDCARD) {
            this._wildcards.delete(fn);
            return;
        }
        this._handlers.get(event)?.delete(fn);
    }

    /**
     * Remove ALL listeners for a given event.
     * @param {string} event - Event name, or '*' to clear all wildcards.
     */
    offAll(event) {
        if (event === WILDCARD) {
            this._wildcards.clear();
            return;
        }
        this._handlers.delete(event);
        // Allow future warnings if listeners are re-added past the limit
        this._maxListenersWarned.delete(event);
    }

    /**
     * Emit an event to all subscribers (including wildcard listeners).
     * Errors in handlers are caught and logged to prevent cascade failures.
     * @param {string} event
     * @param {*} [data]
     */
    emit(event, data) {
        // Named handlers
        const handlers = this._handlers.get(event);
        if (handlers) {
            for (const fn of handlers) {
                try { fn(data); }
                catch (e) { uiLogger.error(`Error in "${event}" handler`, e); }
            }
        }

        // Wildcard handlers (receive event name as first arg, data as second)
        if (this._wildcards.size > 0) {
            for (const fn of this._wildcards) {
                try { fn(event, data); }
                catch (e) { uiLogger.error(`Error in wildcard handler for "${event}"`, e); }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Introspection
    // -----------------------------------------------------------------------

    /**
     * Check if an event has any subscribers.
     * @param {string} event
     * @returns {boolean}
     */
    hasListeners(event) {
        return (this._handlers.get(event)?.size ?? 0) > 0;
    }

    /**
     * Return the number of active listeners for a given event.
     * Does NOT count wildcard listeners (they are event-agnostic).
     * @param {string} event
     * @returns {number}
     */
    listenerCount(event) {
        return this._handlers.get(event)?.size ?? 0;
    }
}

/** Global event bus singleton */
export const Bus = new EventBus();

// Pre-defined event names for type safety and discoverability
export const Events = Object.freeze({
    THEME_CHANGED: 'theme-changed',
    THEME_MODE_CHANGED: 'theme-mode-changed',
    LANGUAGE_CHANGED: 'language-changed',
    I18N_APPLIED: 'i18n-applied',
    PROXY_SELECTED: 'proxy-selected',
    PROXY_SWITCHED: 'proxy-switched',
    MODE_CHANGED: 'mode-changed',
    TUN_CHANGED: 'tun-changed',
    /** The Windows TUN service was installed or removed. */
    TUN_SERVICE_CHANGED: 'tun-service-changed',
    SYS_PROXY_CHANGED: 'sys-proxy-changed',
    CONFIG_SYNCED: 'config-synced',
    CONFIG_UPDATED: 'config-updated',
    /**
     * The auto-update scheduler saved a subscription (payload: `{ name: string | null }`,
     * the profile's name now). Whether its nodes or rules changed is the native
     * event's `profileChanged`, acted on in modules/subscription-events.js.
     */
    SUBSCRIPTION_UPDATED: 'subscription-updated',
    DIAGNOSTICS_INVALIDATED: 'diagnostics-invalidated',
    DNS_RECONCILE: 'dns-reconcile',
    EXIT_IP_SETTING_CHANGED: 'exit-ip-setting-changed',
    /** The download speed test was turned on or off (payload: boolean). */
    SPEED_TEST_SETTING_CHANGED: 'speed-test-setting-changed',
    CORE_RESTARTED: 'core-restarted',
    KERNEL_INVENTORY_CHANGED: 'kernel-inventory-changed',
    KERNEL_INVENTORY_READY: 'kernel-inventory-ready',
    RULES_CHANGED: 'rules-changed',
    HOME_PAGE_MODE_CHANGED: 'home-page-mode-changed',
    TRAFFIC_UPDATE: 'traffic-update',
    CONNECTIONS_FLUSHED: 'connections-flushed',
    CONNECTIONS_PAGE_LEFT: 'connections-page-left',
    CONNECTION_DETAIL_OPENED: 'connection-detail-opened',
    TRAY_MENU_UPDATE: 'tray-menu-update',
    NOTIFICATION: 'notification',
    PRISM_EVENT: 'prism-event',
    PRISM_APPLIED: 'prism-applied',
    PRISM_FAILED: 'prism-failed',
    FAILOVER_POLICY_CHANGED: 'failover-policy-changed',
    /** The smart engine's `enabled` was read from the engine (fires even when unchanged). */
    SMART_ENABLED_SYNCED: 'smart-enabled-synced',
});

// Connection details load lazily. Retain reload history here so a connection
// that predates a reload is never attributed to a newly matching rule file.
let rulesRevision = 0;
const RULE_CLOCK_MARGIN_MS = 5;
// A fixed offset detects cumulative clock changes as well as a single jump.
// A discontinuity makes timestamp attribution unknown until the old process
// and its connections are gone; no compile identity is inferred from it.
function sampleRuleClock() {
    const before = performance.now();
    const wall = Date.now();
    const after = performance.now();
    return { min: wall - after, max: wall - before, after };
}
let ruleClockOffset = sampleRuleClock();
// This view has no history of reloads that happened while it was absent.
// Treat every pre-existing connection as unknown until a newer one starts.
let rulesChangedAfter = ruleClockOffset.after;
let ruleClockUpperOffset = ruleClockOffset.max + RULE_CLOCK_MARGIN_MS;
let ruleClockUncertain = false;
function checkRuleClock() {
    const offset = sampleRuleClock();
    if (offset.max < ruleClockOffset.min - RULE_CLOCK_MARGIN_MS
        || offset.min > ruleClockOffset.max + RULE_CLOCK_MARGIN_MS) ruleClockUncertain = true;
    return offset;
}
const noteRulesChanged = () => {
    const sample = checkRuleClock();
    rulesRevision += 1;
    rulesChangedAfter = sample.after;
    // A scheduling pause widens this revision's cutoff, not every later one.
    // Keep the baseline tolerance for wall-clock swings and its sticky uncertainty.
    ruleClockUpperOffset = Math.max(ruleClockOffset.max + RULE_CLOCK_MARGIN_MS, sample.max);
};
Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => {
    if (data?.reloaded || data?.restoreRuntime) noteRulesChanged();
});
Bus.on(Events.CORE_RESTARTED, () => {
    ruleClockOffset = sampleRuleClock();
    ruleClockUpperOffset = ruleClockOffset.max + RULE_CLOCK_MARGIN_MS;
    ruleClockUncertain = false;
    noteRulesChanged();
});
Bus.on(Events.DIAGNOSTICS_INVALIDATED, (/** @type {any} */ data) => {
    if (data?.rulesChanged !== false) noteRulesChanged();
});

/** @returns {{ revision: number, changedAt: number, clockUncertain: boolean }} */
export function currentRulesVersion() {
    checkRuleClock();
    return {
        revision: rulesRevision,
        changedAt: rulesChangedAfter + ruleClockUpperOffset,
        clockUncertain: ruleClockUncertain,
    };
}
