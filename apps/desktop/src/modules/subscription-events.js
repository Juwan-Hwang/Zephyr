// @ts-check
// ═══════════════════════════════════════════════════════════════════════════════
//  subscription-events.js — Background subscription updates reach the UI
// ═══════════════════════════════════════════════════════════════════════════════
//  The auto-update scheduler saves a subscription with no caller waiting on it,
//  so no view would otherwise re-read the profile list: the traffic used, the
//  expiry and the last/next update times would keep the figures read before
//  the update, and a running profile would keep its old nodes. The backend
//  announces each save; this module drops the cached profile list, emits
//  `Events.SUBSCRIPTION_UPDATED` for the views and, when the profile itself
//  changed, has the core running it reload it in place.
// ═══════════════════════════════════════════════════════════════════════════════

import { listen } from '../api.js';
import { invalidateConfigsCache } from '../ui/cache.js';
import { Bus, Events } from '../ui/events.js';
import { createLogger } from '../utils/logger.js';

const logger = createLogger('subscription-events');

/**
 * Tauri event the scheduler sends after it saves a subscription, with
 * `{ name, profileChanged }`. Must match `SUBSCRIPTION_UPDATED_EVENT` in
 * `src-tauri/src/core/subscription_scheduler.rs`.
 */
export const SUBSCRIPTION_UPDATED_EVENT = 'subscription-updated';

/** @type {Promise<() => Promise<void>> | null} */
let _registration = null;

/**
 * Whether the core has started and its address is known, so a reload can
 * reach it. The listener is registered before the core starts, so a profile
 * saved while it starts is not missed; its reload waits here until then.
 */
let _coreReady = false;
/** @type {Set<string>} Profiles changed before the core was ready. */
const _waitingReloads = new Set();

/** @param {string} name */
function reloadProfile(name) {
    void import('../ui/settings/subscriptions.js')
        .then(({ reloadScheduledProfile }) => reloadScheduledProfile(name))
        .catch((/** @type {unknown} */ err) => logger.warn('Reloading the scheduled update failed:', err));
}

/**
 * @param {{ payload?: unknown }} event
 * @returns {void}
 */
function onSubscriptionUpdated(event) {
    const payload = /** @type {{ name?: unknown, profileChanged?: unknown } | null | undefined} */ (event?.payload);
    const name = typeof payload?.name === 'string' && payload.name ? payload.name : null;
    // Before the bus: a view redrawing from a listener must read the new list.
    invalidateConfigsCache();
    Bus.emit(Events.SUBSCRIPTION_UPDATED, { name });
    // Usage figures alone leave the running core as it is.
    if (name && payload?.profileChanged === true) {
        if (_coreReady) reloadProfile(name);
        else _waitingReloads.add(name);
    }
}

/**
 * The core has started and can be reloaded: run the reloads that waited for
 * it. Each checks then whether its profile is the one running; one saved
 * before the core read it only repeats the start's own rebuild, in place.
 * @returns {void}
 */
export function subscriptionCoreReady() {
    _coreReady = true;
    const waiting = [..._waitingReloads];
    _waitingReloads.clear();
    for (const name of waiting) reloadProfile(name);
}

/**
 * Listen for scheduled subscription updates. Safe to call more than once;
 * a failed registration may be retried.
 * @returns {Promise<void>}
 */
export async function initSubscriptionEventListener() {
    if (!_registration) {
        const registration = listen(SUBSCRIPTION_UPDATED_EVENT, onSubscriptionUpdated);
        _registration = registration;
        registration.catch(() => {
            if (_registration === registration) _registration = null;
        });
    }
    await _registration;
}

/**
 * Stop listening (app shutdown).
 * @returns {Promise<void>}
 */
export async function cleanupSubscriptionEventListener() {
    const registration = _registration;
    _registration = null;
    _coreReady = false;
    _waitingReloads.clear();
    if (!registration) return;
    const unlisten = await registration.catch(() => null);
    await unlisten?.();
}
