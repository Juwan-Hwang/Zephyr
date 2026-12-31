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
import { followProfileName } from '../ui/active-profile.js';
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
/**
 * Profiles changed before the core was ready (null: the current one), each
 * with the name it has now: one renamed while it waits is still reloaded.
 * One entry per file, matched by the name it has now, not the name it had:
 * a new profile saved under a renamed one's old name is another file.
 * @type {Array<[string | null, (() => string) | null]>}
 */
const _waitingReloads = [];
/**
 * How far back a notice follows renames already noted when it arrives. The
 * scheduler sends the name it saved under after re-reading the file, so a
 * rename can land between the save and the notice. Following one too many
 * (a new file saved under a renamed one's old name) costs at most one
 * in-place rebuild of the running profile, which keeps its connections.
 */
const NOTICE_RENAME_LOOKBACK_MS = 10_000;

/**
 * Bumped by cleanup: a registration retrying in the background stops, and
 * one that lands after cleanup neither stays registered nor reconciles.
 */
let _generation = 0;

/**
 * @param {string | null} name null for the current profile
 * @param {(() => string) | null} savedAs the saved profile's name now,
 *   followed from when the update arrived: a rename while the reload waits
 *   (module load, core start, the lock) still finds it
 */
function reloadProfile(name, savedAs) {
    const generation = _generation;
    void import('../ui/settings/subscriptions.js')
        // Shut down while the module loaded: no reload for an ended session.
        // Shut down while it waits for the lock: leave the core alone.
        .then(({ reloadScheduledProfile }) => (generation === _generation ? reloadScheduledProfile(name, savedAs, () => generation === _generation) : false))
        .catch((/** @type {unknown} */ err) => logger.warn('Reloading the scheduled update failed:', err));
}

/**
 * @param {{ payload?: unknown }} event
 * @returns {void}
 */
function onSubscriptionUpdated(event) {
    // Cleanup has begun and only waits for the unlisten: an event in that
    // window would queue a reload that a startup rebuild finishing later
    // would run during shutdown.
    if (_registration === null) return;
    const payload = /** @type {{ name?: unknown, profileChanged?: unknown, hostManaged?: unknown } | null | undefined} */ (event?.payload);
    const name = typeof payload?.name === 'string' && payload.name ? payload.name : null;
    // A managed refresh belongs to the original run, even if another core
    // is active by the time this notification reaches the webview.
    announce(name, Boolean(name) && payload?.profileChanged === true && payload.hostManaged !== true);
}

/**
 * @param {string | null} name the saved profile, null for any
 * @param {boolean} reload whether the core running it reloads it
 */
function announce(name, reload) {
    // A rename may have landed after the save, before this notice arrived:
    // the saved content has the new name.
    const savedAs = name === null ? null : followProfileName(name, NOTICE_RENAME_LOOKBACK_MS);
    /** @type {Array<[string | null, (() => string) | null]>} */
    const saved = [[name, savedAs]];
    // Or another profile has the name now (b.yaml renamed to a.yaml, or a
    // new one saved under it, which notes no rename) and the save was of
    // that one: which, the notice does not say. Only the running profile
    // reloads, so both are tried; the one not running costs a settings read.
    if (name !== null && savedAs?.() !== name) {
        saved.push([name, followProfileName(name)]);
    }
    // Before the bus: a view redrawing from a listener must read the new list.
    invalidateConfigsCache();
    for (const [n, follow] of saved) Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: follow?.() ?? n });
    if (!reload) return;
    for (const [n, follow] of saved) {
        if (_coreReady) reloadProfile(n, follow);
        // The first notice of a profile follows it from the earliest point.
        else if (!_waitingReloads.some(([w, f]) => (f?.() ?? w) === (follow?.() ?? n))) _waitingReloads.push([n, follow]);
    }
}

/**
 * The listener was registered only after the core had started (a slow
 * registration that startup stopped waiting for): a save in between told no
 * one. Re-read the lists and have the running profile reload in place once.
 * @returns {void}
 */
export function reconcileLateSubscriptionListener() {
    announce(null, true);
}

/**
 * The core has started and can be reloaded: run the reloads that waited for
 * it. Each checks then whether its profile is the one running; one saved
 * before the core read it only repeats the start's own rebuild, in place.
 * @returns {void}
 */
export function subscriptionCoreReady() {
    _coreReady = true;
    // A waiting reload of whatever runs (null) covers a named one: a named
    // profile is either the running one, already reloaded, or not running,
    // so its reload would do nothing. One rebuild, not two in a row.
    if (_waitingReloads.some(([n]) => n === null)) {
        _waitingReloads.length = 0;
        reloadProfile(null, null);
        return;
    }
    // A profile renamed onto another waiting one is the same file now.
    const byName = new Map();
    for (const [name, savedAs] of _waitingReloads) {
        const now = savedAs?.() ?? name;
        if (!byName.has(now)) byName.set(now, [name, savedAs]);
    }
    _waitingReloads.length = 0;
    for (const [name, savedAs] of byName.values()) reloadProfile(name, savedAs);
}

/**
 * Listen for scheduled subscription updates. Safe to call more than once;
 * a failed registration may be retried.
 * @returns {Promise<void>}
 */
export async function initSubscriptionEventListener() {
    if (_registration === null) {
        const registration = listen(SUBSCRIPTION_UPDATED_EVENT, onSubscriptionUpdated);
        _registration = registration;
        registration.catch(() => {
            if (_registration === registration) _registration = null;
        });
    }
    await _registration;
}

/**
 * Listen for scheduled subscription updates, retrying a failed registration
 * a few times with a growing pause, so one failed IPC call does not leave the
 * session without refreshes and reloads.
 * @param {{ attempts?: number, delayMs?: number }} [options]
 * @returns {Promise<boolean>} whether the listener is registered
 */
export async function registerSubscriptionEventListener({ attempts = 4, delayMs = 1000 } = {}) {
    const generation = _generation;
    for (let attempt = 1; ; attempt++) {
        // Shut down meanwhile: no listener for a session that has ended.
        if (generation !== _generation) return false;
        try {
            await initSubscriptionEventListener();
            return generation === _generation;
        } catch (err) {
            logger.warn(`Subscription listener registration failed (attempt ${attempt}/${attempts}):`, err);
            if (attempt >= attempts) return false;
            await new Promise((resolve) => { setTimeout(resolve, delayMs * attempt); });
        }
    }
}

/**
 * Startup registration: waits for the first attempt only, at most `timeoutMs`,
 * so neither a stalled call nor the retry pauses hold the core start. When
 * that attempt failed or ran late, registration goes on in the background,
 * and a listener that lands only then reconciles the saves it may have missed.
 * @param {{ timeoutMs?: number, attempts?: number, delayMs?: number }} [options]
 * @returns {Promise<boolean>} whether the first attempt registered in time
 */
export async function startSubscriptionEventListener({ timeoutMs = 3000, attempts, delayMs } = {}) {
    // Read before the wait: a cleanup during it ends this session, and the
    // background retry below must not register a listener for the next one.
    const generation = _generation;
    const first = initSubscriptionEventListener().then(() => true, (/** @type {unknown} */ err) => {
        logger.warn('Subscription listener registration failed at startup:', err);
        return false;
    });
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    const inTime = await Promise.race([
        first,
        new Promise((resolve) => { timer = setTimeout(() => resolve(false), timeoutMs); }),
    ]);
    clearTimeout(timer);
    if (inTime) return true;
    if (generation !== _generation) return false;
    // A late first attempt is awaited again here; a failed one is retried.
    void registerSubscriptionEventListener({ attempts, delayMs })
        .then((listening) => {
            // Not after shutdown: cleanup already dropped the listener.
            if (listening && generation === _generation) reconcileLateSubscriptionListener();
        });
    return false;
}

/** How long shutdown waits for a registration still in flight to settle. */
const CLEANUP_WAIT_MS = 1000;

/**
 * Stop listening (app shutdown). A registration that has not settled is
 * waited for at most CLEANUP_WAIT_MS, so a stalled IPC call does not hold
 * shutdown; if it lands later, it is unregistered then.
 * @returns {Promise<void>}
 */
export async function cleanupSubscriptionEventListener() {
    _generation++;
    const registration = _registration;
    _registration = null;
    _coreReady = false;
    _waitingReloads.length = 0;
    if (registration === null) return;
    const unlistened = registration
        .then((unlisten) => unlisten?.())
        .catch((/** @type {unknown} */ err) => logger.debug('Subscription listener cleanup:', err));
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    await Promise.race([
        unlistened,
        new Promise((resolve) => { timer = setTimeout(resolve, CLEANUP_WAIT_MS); }),
    ]);
    clearTimeout(timer);
}
