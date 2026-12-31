// @ts-check
/**
 * Subscription management submodule for settings.
 *
 * Handles subscription list rendering (renderConfigs), subscription add/update,
 * and the right-click context menu for rule library integration.
 *
 * @module ui/settings/subscriptions
 */

import { invoke, abortLatencyTests } from '../../api.js';
import { inactiveKernelEditor, inactiveKernelRun } from '../kernel/inactive.js';
import { profileEvidence } from '../kernel/profile-evidence.js';
import { getConfig, restartCore } from '../../kernel-client.js';
import { covers } from '../../kernel-client/session.js';
import { switchToConfig, postRestartRecovery, restartedProfile, persistActiveConfig } from '../lifecycle.js';
import { beginProfileRename, currentProfile, followProfileName, isMinimalConfigRunning, noteProfileRenamed, profileRenamesSettled } from '../active-profile.js';
import { noteKnownSelection, renameKnownSelection } from '../known-selection.js';
import { COMMANDS } from '@zephyr/shared';
import { translations, t as tr, getDirection } from '../../i18n.js';
import { rulesLogger } from '../../utils/logger.js';
import { showNotification, showConfirmModal } from '../notifications.js';
import { appStore } from '../state.js';
import { getSettingsCached, getConfigsCached, invalidateSettingsCache, invalidateConfigsCache } from '../cache.js';
import { Bus, Events } from '../events.js';
import { formatFileSize } from '../../utils/format.js';
import { escapeHtml, escapeAttr } from '../../utils/sanitize.js';
import { removeContextMenu, createContextMenuContainer, attachContextMenuCloseHandlers } from '../../utils/context-menu.js';
import { generateDomId } from '../../utils/dom-id.js';
import { SVG_ICONS, svgElement } from '../icons.js';
import { pasteWithFeedback, renderPasteButtonHtml } from '../../utils/clipboard.js';
import { initCustomDropdown } from '../dropdown.js';
import { stopSmoothScrollAround } from '../smooth-scroll.js';
import { createFocusTrap, focusRespectingModality } from '../../utils/focus-trap.js';
import { showLinkDialog } from '../link-dialog.js';
import { validateHttpUrl } from '../../utils/url-validate.js';
import * as prism from '../prism.js';
import { dialogLeave } from '../dialog-motion.js';
import { queueSmartConfigWrite } from './auto-switch.js';
import { subscriptionReport } from './subscription-report.js';
import { subDownloadSlot } from './sub-download-gate.js';
import { classifyRuleBinding, setRuleBinding } from './profile-rule-binding.js';
import { syncTablist } from '../tablist-keys.js';
import { queueRuleWrite } from '../rule-library/write-queue.js';

/** Longest wait for another network operation before giving up on activating a new profile. */
const NETWORK_IDLE_TIMEOUT_MS = 15000;
/** Lock waits a scheduled reload makes (each NETWORK_IDLE_TIMEOUT_MS) before giving up. */
const SCHEDULED_RELOAD_LOCK_ATTEMPTS = 8;
/** How recent a rename a redraw follows to put focus back on the renamed card. */
const RENAME_FOCUS_FOLLOW_MS = 10000;
/** Reads a scheduled reload retries when they fail (settings, the core's port). */
const SCHEDULED_READ_ATTEMPTS = 3;
const SCHEDULED_READ_RETRY_MS = 300;
/**
 * A reload whose new HTTP listener could not be read, or whose system proxy
 * could not be pointed at it: the next reload follows it even when its own
 * port did not move.
 */
let httpFollowPending = false;
/**
 * Waits before following again a listener that could not be read or followed:
 * the next reload may be hours away (an unchanged download reloads nothing),
 * so a few later tries run on their own. Bounded, and any follow cancels them.
 */
const HTTP_FOLLOW_RETRY_DELAYS_MS = [5000, 15000, 45000];
/** @type {ReturnType<typeof setTimeout> | undefined} */
let httpFollowRetryTimer;
/** Whether the pending later try watches a reload whose outcome is unknown. */
let httpFollowRetryUnconfirmed = false;

/**
 * Try the follow again later, unless every retry is spent.
 * @param {number} retry how many later tries already ran
 * @param {number | null} before the listener before the reload
 * @param {boolean} unconfirmed the reload may still land and move the listener
 */
function scheduleHttpFollowRetry(retry, before, unconfirmed) {
    const delay = HTTP_FOLLOW_RETRY_DELAYS_MS[retry];
    if (delay === undefined) return;
    // Two follows that overlap (a later try and a reload) each end here: the
    // earlier timer is replaced, not orphaned where nothing can cancel it,
    // and its watch on an unconfirmed reload carries over.
    const watching = unconfirmed || (httpFollowRetryTimer !== undefined && httpFollowRetryUnconfirmed);
    clearTimeout(httpFollowRetryTimer);
    httpFollowRetryUnconfirmed = watching;
    httpFollowRetryTimer = setTimeout(() => {
        httpFollowRetryTimer = undefined;
        httpFollowRetryUnconfirmed = false;
        // A pending follow follows whatever the port; an unconfirmed reload
        // is looked at again in case it moved the listener since.
        if (httpFollowPending || watching) void followHttpPort(before, retry + 1, watching);
    }, delay);
}

/**
 * Wait until no other subscription/network operation holds isNetworkUpdating,
 * then take it in the same step so nothing can claim it in between.
 * @param {number} [timeoutMs] how long to wait for it
 * @returns {Promise<boolean>} true when this caller now owns the lock; false
 *   when it is still held by someone else after the timeout
 */
async function acquireNetworkLock(timeoutMs = NETWORK_IDLE_TIMEOUT_MS) {
    const until = Date.now() + timeoutMs;
    for (;;) {
        if (!appStore.get('isNetworkUpdating')) {
            appStore.set('isNetworkUpdating', true);
            return true;
        }
        if (Date.now() >= until) return false;
        await new Promise((r) => setTimeout(r, 200));
    }
}

/**
 * Whether two profile names are the same file (the core loaded the requested
 * one; an updated file is the running one). A name given without its
 * extension matches either one, but a.yaml and a.yml are two files, and so
 * are A.yaml and a.yaml (Linux keeps both), or a and A.yaml.
 * @param {string} actual
 * @param {string} requested
 */
const sameProfileFile = (actual, requested = '') => {
    if (actual === requested) return true;
    const hasExt = (/** @type {string} */ n) => /\.ya?ml$/i.test(n);
    if (hasExt(actual) && hasExt(requested)) return false;
    const stem = (/** @type {string} */ n) => n.replace(/\.ya?ml$/i, '');
    return stem(actual) === stem(requested);
};

/**
 * Whether a profile file of that name is in the list (assumed so when the
 * list cannot be read).
 * @param {string} name
 */
async function profileExists(name) {
    try {
        const list = await invoke(COMMANDS.LIST_CONFIGS);
        if (!Array.isArray(list)) return true;
        return list.some((/** @type {any} */ c) => typeof c?.name === 'string' && sameProfileFile(c.name, name));
    } catch {
        return true;
    }
}

/**
 * After the updated profile failed to load and the core fell back to
 * another one, save that one as the active profile (as a switch does), so
 * the next launch does not start on the broken file again. When no profile
 * loaded at all (the minimal config), warn the user as a switch does.
 * @param {any} coreResult what restartCore returned
 * @param {string} requested
 * @returns {Promise<boolean>} whether the user was warned of a fallback
 */
export async function keepFallbackProfile(coreResult, requested) {
    const actual = coreResult?.active_config;
    if (coreResult && actual === null) {
        // No profile loaded: the core runs the minimal config. The saved
        // profile stays (as after a switch), but the user is told, instead of
        // the update reading as a success over an empty proxy list. When the
        // requested file does not exist (no profile added yet), the core also
        // returns null though it rejected nothing: no warning then.
        appStore.set('noSubscription', true);
        if (!(await profileExists(requested))) return false;
        showNotification(tr('configFallbackMinimal', { requested }), 'warning');
        return true;
    }
    if (typeof actual !== 'string' || !actual || sameProfileFile(actual, requested)) return false;
    showNotification(tr('configFallback', { requested, actual }), 'warning');
    const err = await persistActiveConfig(actual);
    invalidateSettingsCache();
    if (err) {
        rulesLogger.warn('[subscriptions] Saving the fallback profile failed:', err);
        showNotification(tr('configPersistFailed', { name: actual }), 'warning');
    }
    // The tray marks the running profile: a restart in the background ends
    // after the page last refreshed it.
    refreshTrayMenu();
    return true;
}

/**
 * Restart the core on a profile whose file just changed, then run recovery,
 * holding isNetworkUpdating like every other restart: a download that ends
 * during a core update or a profile switch waits for it instead of
 * restarting the core underneath it. Whether the profile is still the
 * current one, and its launch arguments, are read once the lock is held, so
 * a switch that finished while this waited is not undone.
 * @param {string | string[]} names the updated file, or the files a batch
 *   updated (the core restarts on whichever of them is current then)
 * @returns {Promise<boolean>} whether the core was restarted
 */
async function restartUpdatedProfile(names) {
    const updated = Array.isArray(names) ? names : [names];
    while (!(await acquireNetworkLock())) { /* keep waiting */ }
    try {
        /** @type {any} */
        const settings = await invoke(COMMANDS.GET_SETTINGS);
        const current = currentProfile(settings, 'config.yaml');
        const name = updated.find((n) => sameProfileFile(current, n));
        if (!name) return false;
        await restartOnProfile(name, settings);
        return true;
    } finally {
        appStore.set('isNetworkUpdating', false);
    }
}

/**
 * Restart the core on `name` and run recovery; the caller holds
 * isNetworkUpdating.
 * @param {string} name
 * @param {any} settings the stored settings
 * @returns {Promise<any>} what restartCore returned
 */
async function restartOnProfile(name, settings) {
    abortLatencyTests();
    const coreResult = await restartCore(name, settings?.custom_args || []);
    await keepFallbackProfile(coreResult, name);
    const recovery = await postRestartRecovery(restartedProfile(coreResult, name));
    if (recovery?.failed) {
        showNotification(tr('restartRecoveryWarn') || 'The core restarted, but some proxy choices, patches or overrides couldn’t be restored.', 'warning');
    }
    return coreResult;
}


/**
 * Whether the settings, read without the lock while no network change is
 * under way, name another profile than the saved one as running. Unread, or
 * a change started meanwhile: false, and the caller takes the lock and reads
 * again there.
 * @param {string | null} name the saved profile, null for whichever is current
 * @param {(() => string) | null} savedAs the saved profile's name now
 * @returns {Promise<boolean>}
 */
async function runsOtherUnlocked(name, savedAs) {
    if (name === null || appStore.get('isNetworkUpdating')) return false;
    try {
        const { settings, names } = await readSettingsWithName(savedAs);
        return !appStore.get('isNetworkUpdating') && !names.some((n) => sameProfileFile(currentProfile(settings, 'config.yaml'), n));
    } catch {
        return false;
    }
}

/**
 * Whether the saved profile is the one the settings name as running.
 * Unread settings count as running: at worst the profile running now is
 * rebuilt from its own stored file, while skipping would lose the update.
 * @param {string | null} name the saved profile, null for whichever is current
 * @param {(() => string) | null} savedAs the saved profile's name now
 * @returns {Promise<boolean>}
 */
async function savedProfileRuns(name, savedAs) {
    if (name === null) return true;
    try {
        const { settings, names } = await readSettingsWithName(savedAs);
        return names.some((n) => sameProfileFile(currentProfile(settings, 'config.yaml'), n));
    } catch {
        return true;
    }
}

/**
 * Put a profile the scheduler re-downloaded with new nodes or rules into the
 * core running it, unnoticed: the core reloads it in place (the same rebuild
 * a rule change uses), so open connections and the listeners stay up and the
 * selected nodes are kept. A restart would drop every connection. Held under
 * isNetworkUpdating like any other change to the running core; whether the
 * profile is still the running one is read once that is held.
 * @param {string | null} name the profile file the scheduler saved; null
 *   for whichever one is current (a save whose notice may have been missed)
 * @param {(() => string) | null} [followed] the saved profile's name now,
 *   followed since its notice arrived; without it, renames are followed
 *   from this call on
 * @param {() => boolean} [stillWanted] false once the window is shutting
 *   down: a reload that waited for the lock then leaves the core alone
 * @returns {Promise<boolean>} whether the running core took the new content
 */
export async function reloadScheduledProfile(name, followed = null, stillWanted = () => true) {
    // A rename while this waits (Edit saves one without the lock) moves the
    // saved content to the new name, which is still the running profile.
    const savedAs = name === null ? null : followed ?? followProfileName(name);
    // A profile no one runs needs no lock: taking it would still count as a
    // network change and refuse a node switch queued meanwhile. Only when no
    // change is under way, since a switch running now may be loading it; one
    // starting after this read loads the file already saved.
    if (await runsOtherUnlocked(name, savedAs)) return false;
    // Another network operation may hold the lock for a while (an update of
    // every subscription); wait for it, but not forever: a reload that never
    // gets it gives up, and the next start or manual update loads the profile.
    const runsSaved = () => savedProfileRuns(name, savedAs);
    let acquired = false;
    for (let i = 0; i < SCHEDULED_RELOAD_LOCK_ATTEMPTS && !acquired; i++) {
        acquired = await acquireNetworkLock();
    }
    if (!acquired) {
        rulesLogger.warn('[subscriptions] Another network operation kept the core busy; the scheduled update was not loaded:', name);
        // A later identical download reloads nothing: say a restart loads it,
        // as a refused reload does. The lock stays with whoever holds it.
        if (stillWanted() && (await runsSaved())) {
            showNotification(tr('requireRestart') || 'Changes saved, restart core to take full effect', 'warning');
        }
        return false;
    }
    // Released while a refused rebuild waits (see rebuildWhenAdmitted).
    const lock = { held: true };
    try {
        if (!stillWanted()) return false;
        /** @type {{ settings: any, names: Array<string> }} */
        let read;
        try {
            read = await readSettingsWithName(savedAs);
        } catch (err) {
            // The notice is spent and a later identical download reloads
            // nothing: say a restart loads it rather than only logging.
            rulesLogger.warn('[subscriptions] Reading the settings failed; the scheduled update was not loaded:', err);
            if (stillWanted()) showNotification(tr('requireRestart') || 'Changes saved, restart core to take full effect', 'warning');
            return false;
        }
        const { settings, names } = read;
        const current = currentProfile(settings, 'config.yaml');
        if (name !== null && !names.some((n) => sameProfileFile(current, n))) return false;
        if (!stillWanted()) return false;
        if (isMinimalConfigRunning()) {
            // A rename between the settings read and its note leaves them
            // naming the file it moved: ask for the followed name, which the
            // file already has, or the restart loads a file that is gone.
            const followedNow = name === null ? null : savedAs?.();
            const target = followedNow && !sameProfileFile(current, followedNow) ? followedNow : current;
            return await restartScheduledFromMinimal(name, target, settings, stillWanted, savedAs);
        }
        // Still the running profile after a wait without the lock: a switch
        // made meanwhile loaded another one, and a manual update or a failed
        // start this one (or the minimal config) already.
        // Unread settings: try the rebuild, which reads the stored profile itself.
        const stillCurrent = async () => !isMinimalConfigRunning() && (await runsSaved());
        return await rebuildScheduledProfile(stillWanted, stillCurrent, lock);
    } finally {
        if (lock.held) appStore.set('isNetworkUpdating', false);
    }
}

/**
 * Read the stored settings together with the names the saved profile had
 * while they were read. Edit saves a rename without the lock, and the
 * backend can answer the read with the new name before the rename is noted
 * here (or with the old one after it is): a rename between its save and its
 * note is waited for on both sides, so the settings match one of the names.
 * @param {(() => string) | null} savedAs
 * @returns {Promise<{ settings: any, names: Array<string> }>}
 */
async function readSettingsWithName(savedAs) {
    await profileRenamesSettled();
    const nameBefore = savedAs?.();
    const settings = await readSettingsRetrying();
    await profileRenamesSettled();
    const nameAfter = savedAs?.();
    const names = [nameBefore, nameAfter].filter((n) => typeof n === 'string');
    return { settings, names };
}

/**
 * The stored settings, read again a few times when the read fails: the
 * scheduler sends one notice per save, so a passing IPC failure would
 * otherwise leave the running core on the old content.
 * @returns {Promise<any>}
 */
async function readSettingsRetrying() {
    for (let attempt = 1; ; attempt++) {
        try {
            return await invoke(COMMANDS.GET_SETTINGS);
        } catch (err) {
            if (attempt >= SCHEDULED_READ_ATTEMPTS) throw err;
            await new Promise((resolve) => setTimeout(resolve, SCHEDULED_READ_RETRY_MS));
        }
    }
}

/**
 * The core runs the minimal config because the profile failed to load: a
 * rebuild would only rebuild the minimal config. Load the profile as a
 * manual update does; nothing runs on the minimal config to keep. The caller
 * holds isNetworkUpdating.
 * @param {string | null} name the saved profile, null for whichever is stored
 * @param {string} target the profile to load: the stored current one, or the
 *   followed name when a rename landed while the settings were read
 * @param {any} settings
 * @param {() => boolean} stillWanted
 * @param {(() => string) | null} savedAs the saved profile's name now
 * @returns {Promise<boolean>} whether the core now runs `target`
 */
async function restartScheduledFromMinimal(name, target, settings, stillWanted, savedAs) {
    let profile = target;
    let stored = settings;
    // null: follow the profile resolved here through renames, as a named
    // notice's follower does, or a rename during the reads below leaves the
    // restart asking for a file that is gone (the backend then falls back
    // to another profile, which would be kept as the active one).
    let follow = name === null ? followProfileName(profile) : savedAs;
    // null (a save whose notice may have been missed): the stored profile,
    // if its file is still there. A rename moves the file before it stores
    // the new name, so a read between the two names a file already gone:
    // read once more before giving up.
    if (name === null && !(await profileExists(profile))) {
        try {
            stored = (await readSettingsWithName(null)).settings;
        } catch (err) {
            // The notice is spent and a later identical download reloads
            // nothing: say a restart loads it, as an unreadable settings
            // read under the lock does.
            rulesLogger.warn('[subscriptions] Reading settings for the scheduled update failed:', err);
            if (stillWanted()) showNotification(tr('requireRestart') || 'Changes saved, restart core to take full effect', 'warning');
            return false;
        }
        profile = currentProfile(stored, 'config.yaml');
        if (sameProfileFile(profile, target) || !(await profileExists(profile))) return false;
        follow = followProfileName(profile);
    }
    const portBefore = await coreHttpPort();
    // A rename saved during the port read but not yet noted here has moved
    // the file while the follower still gives the old name: wait for its note.
    await profileRenamesSettled();
    if (!stillWanted()) return false;
    // A rename during the port read (Edit takes no lock) moves the file:
    // ask for the name it has now, or the restart asks for one that is gone.
    const followedNow = follow?.();
    if (followedNow && !sameProfileFile(profile, followedNow)) profile = followedNow;
    /** @type {any} */
    let coreResult;
    try {
        coreResult = await restartOnProfile(profile, stored);
    } catch (err) {
        // A start that failed before the core answered (the IPC call itself)
        // shows no error of its own, and the notice is spent: say so, as a
        // manual update does. The download itself is saved.
        rulesLogger.warn('[subscriptions] Loading the scheduled update over the minimal config failed:', err);
        if (stillWanted()) showNotification(String(err instanceof Error ? err.message : err), 'warning');
        await followHttpPort(portBefore);
        return false;
    }
    const loaded = typeof coreResult?.active_config === 'string' && sameProfileFile(coreResult.active_config, profile);
    // The tray still lists the minimal config's empty node menu, and a
    // hidden Settings page does not redraw it (a fallback to another
    // profile already redrew it).
    if (loaded) refreshTrayMenu();
    // Whatever the core runs now (the repaired profile, or a fallback the
    // backend chose) may listen elsewhere than the minimal config.
    await followHttpPort(portBefore);
    return loaded;
}

/**
 * Refusals that come before the rebuild writes or reloads anything: a
 * download of another subscription holding the temporary global route, a
 * mode change or its restoration, another writer of the running config, or
 * a core start or settings reload (IPv6, Allow LAN) in progress.
 */
const REBUILD_CONTENTION = /Proxy mode is changing; retry the runtime update|Subscription fallback is active; retry the runtime update|Subscription mode restoration is pending; retry the runtime update|the running config is being updated by another change; nothing was saved, try again|Hot reload refused: a core start or configuration reload is in progress/;
/** How long a refused rebuild is tried again, and how often. */
const REBUILD_CONTENTION_WINDOW_MS = 90000;
const REBUILD_CONTENTION_RETRY_MS = 2000;

/**
 * Rebuild with overrides, trying again while it is refused for contention:
 * the scheduler has already saved the new content, so a later identical
 * download reloads nothing and a refusal here would leave the old content
 * running. Bounded; any other failure is thrown as it came. The network
 * lock is given up while it waits: held, it would refuse a node or profile
 * switch, or a manual update, as busy for the whole window.
 * @param {() => boolean} stillWanted
 * @param {() => Promise<boolean>} stillCurrent whether the saved profile is
 *   still the one to rebuild after a wait
 * @param {{ held: boolean }} lock whether this reload holds isNetworkUpdating
 * @returns {Promise<any>} the rebuild's result, or null once the window is
 *   shutting down, or the profile stopped being the running one, while it waited
 */
async function rebuildWhenAdmitted(stillWanted, stillCurrent, lock) {
    const until = Date.now() + REBUILD_CONTENTION_WINDOW_MS;
    for (;;) {
        /** @type {unknown} */
        let refusal;
        try {
            return await prism.rebuildWithOverrides();
        } catch (err) {
            if (!REBUILD_CONTENTION.test(String(err)) || Date.now() >= until) throw err;
            rulesLogger.warn('[subscriptions] The scheduled update waits for another change to the core:', err);
            refusal = err;
        }
        lock.held = false;
        appStore.set('isNetworkUpdating', false);
        await new Promise((resolve) => setTimeout(resolve, REBUILD_CONTENTION_RETRY_MS));
        // Taking the lock back counts against the same window: an operation
        // that keeps it (an update of every subscription) ends the retries
        // as the first wait for it does, rather than for the whole session.
        for (;;) {
            if (!stillWanted()) return null;
            const left = until - Date.now();
            // The window is over: the last refusal stands, as after a try.
            if (left <= 0) throw refusal;
            if (await acquireNetworkLock(Math.min(left, NETWORK_IDLE_TIMEOUT_MS))) break;
        }
        lock.held = true;
        // A rename during the wait moves the file the rebuild reads.
        await profileRenamesSettled();
        if (!stillWanted() || !(await stillCurrent())) return null;
        // The window may have begun shutting down during that read.
        if (!stillWanted()) return null;
    }
}

/**
 * Rebuild the running profile in place and tell the user what needs them.
 * The caller holds isNetworkUpdating.
 * @param {() => boolean} stillWanted
 * @param {() => Promise<boolean>} stillCurrent
 * @param {{ held: boolean }} lock
 * @returns {Promise<boolean>} whether the running core took the new content
 */
async function rebuildScheduledProfile(stillWanted, stillCurrent, lock) {
    const portBefore = await coreHttpPort();
    // A rename saved during the port read (Edit takes no lock) moves the
    // file before it stores the new name: the rebuild reads the stored name
    // and would open a file that is gone. Wait for its note first.
    await profileRenamesSettled();
    // The window began shutting down during the reads.
    if (!stillWanted()) return false;
    /** @type {any} */
    let result;
    try {
        result = await rebuildWhenAdmitted(stillWanted, stillCurrent, lock);
        if (result === null) return false;
    } catch (err) {
        rulesLogger.warn('[subscriptions] Reloading the scheduled update failed:', err);
        const message = String(err);
        // Refused until the window ran out while another change held the
        // lock: that change may have switched profiles meanwhile, and then
        // nothing of this update needs loading.
        if (REBUILD_CONTENTION.test(message) && !(stillWanted() && (await stillCurrent()))) return false;
        const kept = /^(?:Error: )?BASE_RUNTIME_CONFIRMED:\s*/;
        if (kept.test(message)) {
            // The new content could not be prepared and the old one still
            // runs: a later identical download reloads nothing, so say why.
            showNotification(`${tr('ruleLibrarySavedApplyFailed') || 'Saved, but applying failed'}: ${message.replace(kept, '')}`, 'warning');
        } else {
            // A lost reply does not prove the core kept the old content (the
            // startup rebuild reads it the same way): a restart settles it.
            showNotification(tr('requireRestart') || 'Changes saved, restart core to take full effect', 'warning');
            // What only the running core holds (the DNS rewrite) may be gone
            // with a reload that landed: the DNS page waits for a confirmed
            // one before writing, as after an unconfirmed startup rebuild. A
            // refusal for contention wrote nothing, and may come after the
            // lock went to the change that refused it: leave the core's
            // state to that change.
            if (!REBUILD_CONTENTION.test(message)) {
                Bus.emit(Events.CONFIG_UPDATED, { reloaded: false, restoreRuntime: true });
                // The core may already run the new nodes and listen where the
                // new content says: follow it, and show (tray too) what it runs now.
                await followHttpPort(portBefore, 0, true);
                await syncLiveCoreState();
            }
        }
        return false;
    }
    if (result?.skipped) return false;
    if (result?.core_reload_confirmed === true && result.runtime_restore_success === false) {
        // The new content runs, without the DNS rewrite the user set.
        showNotification(tr('rulesLoadedDnsRestoreFailed') || 'Rules are running, but DNS restoration failed. Check DNS settings and retry.', 'warning');
        await followHttpPort(portBefore);
        await syncLiveCoreState();
        return true;
    }
    if (result?.hot_reload_uncertain === true) {
        // Whether the core runs the new content is unknown: a restart settles it.
        showNotification(tr('requireRestart') || 'Changes saved, restart core to take full effect', 'warning');
        // The core can have taken it (a failed selection restore reports
        // the same): follow the listener and list the nodes it has now.
        await followHttpPort(portBefore, 0, true);
        await syncLiveCoreState();
        return false;
    }
    const reloaded = (result?.status?.hot_reload_success ?? result?.hot_reload_success) === true;
    if (!reloaded) {
        // The core refused the new content and keeps the old one: a later
        // identical download reloads nothing, so only a restart loads it
        // (as a rule toggle the core refuses says).
        rulesLogger.warn('[subscriptions] The running core did not take the scheduled update:', result);
        showNotification(tr('requireRestart') || 'Changes saved, restart core to take full effect', 'warning');
        return false;
    }
    await followHttpPort(portBefore);
    await syncLiveCoreState();
    return true;
}

/**
 * Show what the reloaded core runs, as after a restart: a profile with no
 * saved mode override can change the mode (rule to direct), and the mode
 * buttons and the tray would still show the old one.
 */
async function syncLiveCoreState() {
    const modeBefore = appStore.get('currentOutboundMode');
    const groupBefore = appStore.get('uiGroupName') || null;
    try {
        const { syncCoreConfig } = await import('../proxies.js');
        await syncCoreConfig(undefined, { owningNetworkChange: true });
        followModeGroup(modeBefore, groupBefore);
    } catch (err) {
        rulesLogger.warn('[subscriptions] Reading the reloaded core state failed:', err);
    } finally {
        // Only now: the tray lists the group the reloaded core resolves (a
        // removed one is replaced), not the one selected before the reload.
        refreshTrayMenu();
    }
}

/**
 * A reload that changed the mode leaves the group a mode switch would have
 * opened unset: the tray prefers that group, so after rule to global it
 * would still list the old rule group. Open the group as a mode switch does
 * (GLOBAL for global; leaving global, the resolver's primary group), unless
 * another group was opened meanwhile.
 * @param {unknown} modeBefore
 * @param {string | null} groupBefore
 * @returns {void}
 */
function followModeGroup(modeBefore, groupBefore) {
    const mode = appStore.get('currentOutboundMode');
    const groupNow = appStore.get('uiGroupName') || null;
    if (mode === modeBefore || (groupNow !== null && groupNow !== groupBefore)) return;
    if (mode === 'global') appStore.set('uiGroupName', 'GLOBAL');
    else if (groupNow === 'GLOBAL') appStore.set('uiGroupName', null);
}

/**
 * The HTTP listener the running core reports (mixed-port, else port).
 * @returns {Promise<number | null>} 0 when it has none, null when the core
 *   did not answer
 */
async function coreHttpPort() {
    try {
        /** @type {any} */
        const config = await getConfig();
        return Number(config?.['mixed-port'] || config?.port) || 0;
    } catch {
        return null;
    }
}

/**
 * The reloaded profile moved the HTTP listener (no port override saved, and
 * the subscription changed its own) or dropped it: a system proxy Zephyr
 * turned on still sends every other application to the old port. Point it
 * at the new one, or turn it off when none is left; one another program set
 * stays as is. Also when the port before was not read: following an
 * unchanged port only applies the same proxy again.
 * @param {number | null} before the listener before the reload, null when unknown
 * @param {number} [retry] later tries of a pending follow already run
 * @param {boolean} [unconfirmed] the reload timed out or lost its reply: it may
 *   still land and move the listener, so an unmoved port is looked at again
 * @returns {Promise<void>}
 */
async function followHttpPort(before, retry = 0, unconfirmed = false) {
    // A newer follow does not end the watch on an earlier reload whose
    // outcome is still unknown: it may land after this one looks.
    const watching = unconfirmed || (httpFollowRetryTimer !== undefined && httpFollowRetryUnconfirmed);
    clearTimeout(httpFollowRetryTimer);
    httpFollowRetryTimer = undefined;
    httpFollowRetryUnconfirmed = false;
    let after = await coreHttpPort();
    for (let attempt = 1; after === null && attempt < SCHEDULED_READ_ATTEMPTS; attempt++) {
        await new Promise((resolve) => setTimeout(resolve, SCHEDULED_READ_RETRY_MS));
        after = await coreHttpPort();
    }
    // Not read: kept for the next reload, which follows even when its own
    // before and after match (the system proxy may still name the old port).
    if (after === null) {
        httpFollowPending = true;
        scheduleHttpFollowRetry(retry, before, watching);
        return;
    }
    if (after === before && !httpFollowPending) {
        if (watching) scheduleHttpFollowRetry(retry, before, true);
        return;
    }
    try {
        const { followCoreHttpListener } = await import('../sysproxy.js');
        const outcome = await followCoreHttpListener();
        // 'unchanged' also answers a system proxy that could not be read:
        // keep following, a few times on its own and then on the next
        // reload, until one is moved or turned off.
        httpFollowPending = outcome === 'unchanged';
        // A follow after an unconfirmed reload may have pointed at the old
        // listener: keep looking, now against the port just followed.
        if (httpFollowPending || watching) scheduleHttpFollowRetry(retry, httpFollowPending ? before : after, watching);
        if (outcome === 'disabled') {
            showNotification(tr('sysProxyNoHttpPortError') || 'System proxy not enabled: the core exposes no HTTP proxy port. Enable a mixed or HTTP port in the profile.', 'warning');
        }
    } catch (err) {
        httpFollowPending = true;
        scheduleHttpFollowRetry(retry, before, watching);
        rulesLogger.warn('[subscriptions] Pointing the system proxy at the new port failed:', err);
    }
}

/**
 * Follow the system proxy across a reload run elsewhere: the startup rebuild
 * of a reopened window, which applies a scheduled update the closed window
 * missed and may move the HTTP listener a Zephyr-owned system proxy names.
 * Always followed, even on an unmoved port: a follow the closed window
 * still had pending (and its later tries) went with it.
 * @returns {(unconfirmed?: boolean) => Promise<void>} follows the listener
 *   once the reload has ended; unconfirmed when its outcome is unknown, so a
 *   reload landing later is looked at again
 */
export function trackHttpListener() {
    return (unconfirmed = false) => followHttpPort(null, 0, unconfirmed);
}

/**
 * Redraw the tray menu, which marks the running profile and lists its nodes:
 * a change made in the background (a restart, a scheduled reload) is not
 * redrawn by Settings when it is hidden.
 * @returns {void}
 */
function refreshTrayMenu() {
    import('../tray.js').then(m => m.updateTrayMenu(true)).catch((/** @type {unknown} */ e) => rulesLogger.warn('[subscriptions] Tray refresh failed:', e));
}

/**
 * The CSS reduced-motion rule does not reach Web Animations, so a card drop
 * lands at once when the system asks for less motion.
 * @param {number} ms
 * @returns {number}
 */
function dropMotionMs(ms) {
    return typeof window.matchMedia === 'function' && window.matchMedia('(prefers-reduced-motion: reduce)').matches ? 0 : ms;
}

/**
 * A config file name without its .yaml / .yml extension.
 * @param {string} name
 * @returns {string}
 */
function configStem(name) {
    return String(name || '').trim().replace(/\.ya?ml$/i, '');
}

/**
 * Extract a human-readable name from a subscription URL.
 * @param {string} url
 * @returns {string | null}
 */
function extractNameFromUrl(url) {
    try {
        const u = new URL(url);
        const name = u.searchParams.get('name') || u.searchParams.get('remark');
        if (name) return decodeURIComponent(name);
        if (u.hash) {
            const hash = u.hash.substring(1);
            if (hash.includes('remark=')) {
                return decodeURIComponent(hash.split('remark=')[1].split('&')[0]);
            }
            if (hash.length > 2 && !hash.includes('/')) return decodeURIComponent(hash);
        }
        const pathParts = u.pathname.split('/').filter(p => p.length > 0);
        if (pathParts.length > 0) {
            const last = pathParts[pathParts.length - 1];
            const base = last.split('.')[0];
            if (base.length > 2 && base !== 'config' && base !== 'clash') return base;
        }
        return u.hostname;
    } catch {
        return null;
    }
}

/**
 * Format a Unix timestamp as a relative time string.
 * @param {number | null | undefined} timestamp - Unix timestamp in seconds
 * @param {Record<string, string>} t - Translation object
 * @returns {string}
 */
function formatLastUpdated(timestamp, t) {
    if (!timestamp) return t.lastUpdatedNever || 'Never';
    const now = Math.floor(Date.now() / 1000);
    const diff = now - timestamp;
    if (diff < 60) return t.lastUpdatedJustNow || 'Just now';
    if (diff < 3600) return (t.lastUpdatedMinutesAgo || '{m} min ago').replace('{m}', String(Math.floor(diff / 60)));
    if (diff < 86400) return (t.lastUpdatedHoursAgo || '{h}h ago').replace('{h}', String(Math.floor(diff / 3600)));
    return (t.lastUpdatedDaysAgo || '{d}d ago').replace('{d}', String(Math.floor(diff / 86400)));
}

/**
 * Write a card's "Updated 5 min ago" from its last update (unix seconds).
 * @param {HTMLElement} el
 * @param {number} lastUpdated
 * @param {Record<string, any>} t
 */
function paintSubUpdatedAgo(el, lastUpdated, t) {
    const ago = formatLastUpdated(lastUpdated, t);
    const text = tr('subUpdatedAgo', { time: ago });
    if (el.textContent !== text) el.textContent = text;
    if (t.consoleSubLastUpdate) el.title = `${t.consoleSubLastUpdate}: ${ago}`;
    el.dataset.updatedAt = String(lastUpdated);
}

/**
 * Write a card's "N days left" / "Expired" from the expiry (unix seconds).
 * @param {HTMLElement} el
 * @param {number} expireTs
 * @param {Record<string, any>} t
 */
function paintSubExpiry(el, expireTs, t) {
    const secsLeft = expireTs - Date.now() / 1000;
    // Round up: a subscription with 5 hours left still has "1 day", not "Expired".
    const daysLeft = Math.ceil(secsLeft / 86400);
    let text;
    /** @type {string | undefined} */
    let tone;
    if (secsLeft <= 0) {
        text = t.subExpired || 'Expired';
        tone = 'danger';
    } else {
        text = tr('consoleSubDaysLeft', daysLeft, { d: String(daysLeft) });
        if (daysLeft < 7) tone = 'warning';
    }
    if (el.textContent !== text) el.textContent = text;
    if (tone) el.dataset.tone = tone;
    else delete el.dataset.tone;
    const expDate = new Date(expireTs * 1000).toLocaleDateString(appStore.get('currentLang') || undefined);
    el.title = `${t.consoleSubExpiry || 'Expires'}: ${expDate}`;
    el.dataset.expire = String(expireTs);
}

/**
 * Bring the cards' relative times up to date in place: "Updated 5 min ago"
 * and "N days left" age while the list stays open, with no new data.
 * @param {ParentNode | null | undefined} root
 */
export function refreshSubscriptionAges(root) {
    if (!root) return;
    const t = (/** @type {Record<string, any>} */ (translations))[appStore.get('currentLang')] || {};
    root.querySelectorAll('[data-updated-at]').forEach((el) => {
        paintSubUpdatedAgo(/** @type {HTMLElement} */ (el), Number(/** @type {HTMLElement} */ (el).dataset.updatedAt), t);
    });
    root.querySelectorAll('[data-expire]').forEach((el) => {
        paintSubExpiry(/** @type {HTMLElement} */ (el), Number(/** @type {HTMLElement} */ (el).dataset.expire), t);
    });
}

/** How often the open list's relative times are brought up to date. */
const SUB_AGE_REFRESH_MS = 30_000;

/**
 * "Today 21:40" / "Tomorrow 09:00" / a short date, for the edit panel's next-update line.
 * @param {number} lastUpdated unix seconds @param {number} interval seconds
 * @returns {string} empty when auto-update is off; "soon" when it never ran or is due
 */
export function formatNextUpdate(lastUpdated, interval) {
    if (!interval || interval <= 0) return '';
    const nowSec = Math.floor(Date.now() / 1000);
    const nextSec = (lastUpdated || 0) + interval;
    if (!lastUpdated || nextSec <= nowSec) return tr('nextUpdateSoon');
    const next = new Date(nextSec * 1000);
    const lang = appStore.get('currentLang') || 'en';
    const time = next.toLocaleTimeString(lang, { hour: '2-digit', minute: '2-digit', hour12: false });
    const today = new Date();
    const tomorrow = new Date(today.getFullYear(), today.getMonth(), today.getDate() + 1);
    const sameDay = (/** @type {Date} */ a, /** @type {Date} */ b) => a.toDateString() === b.toDateString();
    const day = sameDay(next, today) ? tr('nextUpdateToday')
        : sameDay(next, tomorrow) ? tr('nextUpdateTomorrow')
        : next.toLocaleDateString(lang, { month: 'short', day: 'numeric' });
    return tr('nextUpdateAt', { time: `${day} ${time}` });
}

/**
 * Read the `expire=` unix timestamp (seconds) from a subscription-userinfo string.
 * @param {string | null | undefined} subInfo
 * @returns {number} 0 when absent
 */
export function parseSubExpire(subInfo) {
    if (!subInfo) return 0;
    for (const part of String(subInfo).split(';')) {
        const s = part.trim();
        if (s.startsWith('expire=')) {
            const v = s.slice(7).trim();
            if (!/^\d+$/.test(v)) return 0;
            const n = Number(v);
            // Reject values no Date can represent (8.64e12 s is far past any real expiry).
            return Number.isSafeInteger(n) && n > 0 && n <= 8640000000000 ? n : 0;
        }
    }
    return 0;
}

// ---- Module-level renderConfigs for use before init ----
// This is set by initSubscriptionSettings and used by showEditPanel
/** @type {any} */
let moduleRenderConfigs = null;

/** Track active edit modal dropdown for proper cleanup. */
/** @type {any} */
let activeEditDropdown = null;

/** UA client options — mirrors the global fake-client dropdown.
 *  `labelKey` entries are resolved via i18n at render time. */
const UA_OPTIONS = [
    { value: '', label: 'Use Global', labelKey: 'uaUseGlobal' },
    { value: 'clash-verge', label: 'Clash Verge Rev' },
    { value: 'mihomo-party', label: 'mihomo-party' },
    { value: 'Flclash', label: 'Flclash' },
    { value: 'Shadowrocket', label: 'Shadowrocket' },
];

/**
 * Resolve the display label for a UA option, using i18n when available.
 * @param {{ value: string, label: string, labelKey?: string }} opt
 * @param {Record<string, string>} t
 */
function uaLabel(opt, t) {
    return (opt.labelKey && t[opt.labelKey]) || opt.label;
}

/** Track active edit modal UA dropdown for proper cleanup. */
/** @type {any} */
let activeEditUADropdown = null;

/**
 * Last update error per config name, shown on its card until an update succeeds,
 * including one the background scheduler makes (a newer last_updated).
 * @type {Map<string, { reason: string, at: number }>}
 */
const _subUpdateErrors = new Map();
/** Subscriptions with an update running: survives card re-renders (language change, refresh). */
const _subUpdating = new Set();

/**
 * A new link saved while that subscription was downloading: fetched once the
 * running download ends, with this user agent.
 * @type {Map<string, string>}
 */
const _subFollowUp = new Map();

/**
 * Downloads waiting for their slot, with the per-subscription user agent they
 * will send: a user agent saved meanwhile replaces it.
 * @type {Map<string, string>}
 */
const _subWaitingUa = new Map();

/** Test hook: the busy set, the queued link downloads and the waiting ones. */
export const _subUpdateStateForTests = { updating: _subUpdating, followUp: _subFollowUp, waitingUa: _subWaitingUa };

/** @param {string} name @param {string} reason */
function setSubUpdateError(name, reason) {
    _subUpdateErrors.set(name, { reason, at: Math.floor(Date.now() / 1000) });
}

/** A click on something already updating: say so instead of doing nothing. */
function notifyAlreadyUpdating() {
    const t = (/** @type {Record<string, any>} */ (translations))[appStore.get('currentLang')] || {};
    showNotification(t.subAlreadyUpdating || 'Already updating.', 'info');
}

/**
 * Note each batch result on its card and count them.
 * @param {Array<{name: string, success: boolean, error?: string}>} results
 */
function recordBatchResults(results) {
    let successCount = 0;
    let failCount = 0;
    /** @type {string[]} */
    const failedNames = [];
    for (const r of results) {
        if (r.success) {
            successCount++;
            _subUpdateErrors.delete(r.name);
        } else {
            failCount++;
            failedNames.push(r.name.replace(/\.(yaml|yml)$/i, ''));
            setSubUpdateError(r.name, r.error || 'unknown');
            rulesLogger.error(`[settings] Failed to update ${r.name}: ${r.error || 'unknown'}`);
        }
    }
    return { successCount, failCount, failedNames };
}

/**
 * After a batch update: restart the core when the running profile was one of
 * the updated files. The files are saved, so a failed restart is its own
 * warning and the batch result is still reported.
 * @param {Array<{name: string, success: boolean}>} results
 */
async function restartIfCurrentUpdated(results) {
    try {
        // Inside the try too: a failed settings read is a missed restart,
        // not a failed batch.
        /** @type {any} */
        const subSettings = await invoke(COMMANDS.GET_SETTINGS);
        const currentConfig = currentProfile(subSettings, 'config.yaml');
        const updated = results.some(r => r.success && sameProfileFile(currentConfig, r.name));
        if (!updated) {
            // As after a single download: a switch to one of these profiles
            // may still be loading it, and settings name it only once the
            // core has started. Checked again once the lock is free.
            const names = results.filter(r => r.success).map(r => r.name);
            if (names.length && appStore.get('isNetworkUpdating')) {
                void restartUpdatedProfile(names).catch((restartErr) => {
                    rulesLogger.warn('[settings] Core restart after updating all subscriptions failed:', restartErr);
                    showNotification(String(restartErr instanceof Error ? restartErr.message : restartErr), 'warning');
                });
            }
            return;
        }
        await restartUpdatedProfile(currentConfig);
    } catch (restartErr) {
        rulesLogger.warn('[settings] Core restart after updating all subscriptions failed:', restartErr);
        showNotification(String(restartErr instanceof Error ? restartErr.message : restartErr), 'warning');
    }
}

/**
 * The batch update's result toast.
 * @param {Array<{name: string, success: boolean, error?: string}>} results
 * @param {number} successCount
 * @param {number} failCount
 * @param {string[]} failedNames
 */
function notifyBatchOutcome(results, successCount, failCount, failedNames) {
    const t = (/** @type {Record<string, any>} */ (translations))[appStore.get('currentLang')] || {};
    if (failCount === 0) {
        showNotification(t.notifUpdateAllComplete.replace('{success}', String(successCount)).replace('{fail}', String(failCount)), 'success');
    } else if (failedNames.length === 1) {
        // Say which one failed and why (the reason used to go only to the log).
        const only = results.find(r => !r.success);
        showNotification(tr('subUpdateFailedOne', { name: failedNames[0], error: String(only?.error || '') }), 'error');
    } else {
        showNotification(tr('subUpdateFailedMany', { count: String(failedNames.length), names: new Intl.ListFormat(appStore.get('currentLang') || 'en').format(failedNames) }), 'error');
    }
}

/**
 * A download of `name` ended: it is no longer busy, and a link saved meanwhile
 * is downloaded now (still shown busy until that ends).
 * @param {string} name
 */
function finishSubUpdate(name) {
    _subUpdating.delete(name);
    const ua = _subFollowUp.get(name);
    if (ua === undefined) return;
    _subFollowUp.delete(name);
    _subUpdating.add(name);
    void (async () => {
        const t = (/** @type {Record<string, any>} */ (translations))[appStore.get('currentLang')] || {};
        moduleRenderConfigs?.(true);
        try {
            await downloadSubscription(name, ua);
            _subUpdateErrors.delete(name);
            showNotification(t.notifUrlUpdatedAndDownloaded || t.notifUrlUpdated || 'Subscription URL updated', 'success');
        } catch (dlErr) {
            setSubUpdateError(name, String(dlErr instanceof Error ? dlErr.message : dlErr));
            showNotification(`${t.notifUrlSavedDownloadFailed || 'Link saved, but the download failed'}: ${dlErr}`, 'error');
        } finally {
            finishSubUpdate(name);
            moduleRenderConfigs?.(true);
        }
    })();
}

/**
 * @param {string} name
 * @param {number|undefined} lastUpdated unix seconds of the last successful update
 * @returns {string|undefined}
 */
function getSubUpdateError(name, lastUpdated) {
    const failure = _subUpdateErrors.get(name);
    if (!failure) return undefined;
    if (lastUpdated && lastUpdated > failure.at) {
        _subUpdateErrors.delete(name);
        return undefined;
    }
    return failure.reason;
}

/** Pencil: edit a subscription. */
/** Six-dot drag handle. */
const GRIP_ICON = '<svg viewBox="0 0 24 24" width="14" height="14" fill="currentColor" aria-hidden="true"><circle cx="9" cy="6" r="1.6"/><circle cx="15" cy="6" r="1.6"/><circle cx="9" cy="12" r="1.6"/><circle cx="15" cy="12" r="1.6"/><circle cx="9" cy="18" r="1.6"/><circle cx="15" cy="18" r="1.6"/></svg>';
const EDIT_ICON = '<svg viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 20h9"/><path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4Z"/></svg>';

export { createDownloadGate } from './sub-download-gate.js';

/**
 * Download (overwrite) one subscription and, when it is the config in use, restart the
 * core on it. Shared by the card's update button and the edit panel after a link change.
 * @param {string} name - config file name
 * @param {string} [userAgent] - per-subscription UA; falls back to the global one
 */
async function downloadSubscription(name, userAgent = '') {
    _subWaitingUa.set(name, userAgent);
    let agent = userAgent;
    try {
        await subDownloadSlot();
    } finally {
        // A user agent saved while this waited is the one sent.
        agent = _subWaitingUa.get(name) ?? userAgent;
        _subWaitingUa.delete(name);
    }
    const ua = agent || getSubscriptionUserAgent();
    /** @type {any} */
    const invokeArgs = { name, overwrite: true };
    if (ua) invokeArgs.userAgent = ua;
    // A link change saved while this waited for its slot is what this download
    // reads: the follow-up download queued for it would only repeat it.
    if (_subFollowUp.has(name)) {
        const queuedUa = _subFollowUp.get(name) || getSubscriptionUserAgent();
        _subFollowUp.delete(name);
        if (queuedUa) invokeArgs.userAgent = queuedUa;
        else delete invokeArgs.userAgent;
    }
    await invoke(COMMANDS.DOWNLOAD_SUB, invokeArgs);
    invalidateConfigsCache();
    const settings = await getSettingsCached();
    // No last_config means the core runs the default config.yaml.
    if (sameProfileFile(currentProfile(settings, 'config.yaml'), name)) {
        // The file is updated at this point: a failed restart is its own warning,
        // not a failed download (the card would otherwise keep "Update failed").
        try {
            await restartUpdatedProfile(name);
        } catch (restartErr) {
            rulesLogger.warn('[settings] Core restart after subscription update failed:', restartErr);
            showNotification(String(restartErr instanceof Error ? restartErr.message : restartErr), 'warning');
        }
    } else if (appStore.get('isNetworkUpdating')) {
        // A switch to this profile may still be loading (settings name it only once
        // the core has started on it, possibly from the file as it was before this
        // download). The restart waits for the lock and checks again then.
        void restartUpdatedProfile(name).catch((restartErr) => {
            rulesLogger.warn('[settings] Core restart after subscription update failed:', restartErr);
            showNotification(String(restartErr instanceof Error ? restartErr.message : restartErr), 'warning');
        });
    }
}

/**
 * The subscription card, and its button, that has focus.
 * @returns {{ list: HTMLElement, name: string, control: string | null } | null}
 */
function openerCardControl() {
    const active = document.activeElement;
    if (!(active instanceof HTMLElement)) return null;
    const card = /** @type {HTMLElement | null} */ (active.closest('[data-config-name]'));
    const name = card?.dataset.configName;
    const list = card?.parentElement;
    if (!card || !list || name === undefined) return null;
    return { list, name, control: active === card ? null : (active.dataset.cardAction ?? null) };
}

/**
 * A dialog opened from a card closed, and a redraw (a scheduled update) has
 * replaced that card meanwhile, so focus had nowhere to go back to: put it on
 * the redrawn card's same button, or the card.
 * @param {{ list: HTMLElement, name: string, control: string | null } | null} opener
 * @param {HTMLElement} dialog the closing dialog, where focus stays when it had nowhere to go
 */
function refocusRedrawnOpener(opener, dialog) {
    if (!opener) return;
    const active = document.activeElement;
    if (active && active !== document.body && !dialog.contains(active)) return;
    const card = /** @type {HTMLElement | null} */ (opener.list.querySelector(`:scope > [data-config-name="${CSS.escape(opener.name)}"]`));
    if (!card) return;
    /** @type {HTMLButtonElement | null} */
    const control = opener.control === null ? null
        : card.querySelector(`button[data-card-action="${CSS.escape(opener.control)}"]`);
    focusRespectingModality(control && !control.disabled ? control : card);
}

/**
 * Show the edit panel for a subscription.
 * @param {{name: string, url_display?: string | null, last_updated?: number | null, auto_update_interval?: number | null, user_agent?: string | null, allow_private_network?: boolean | null, fetch_as?: 'auto' | 'clashOnly' | 'clashAndSingBox'}} configInfo
 */
async function showEditPanel(configInfo) {
    const t = (/** @type {Record<string, any>} */ (translations))[appStore.get('currentLang')] || {};

    const currentStem = configInfo.name.replace(/\.(yaml|yml)$/i, '');

    // Get current auto-update interval for this subscription (stored in metadata)
    let currentInterval = configInfo.auto_update_interval || 0;

    // Per-subscription UA (stored in metadata). Match by prefix to handle versioned values.
    let savedResolvedUA = configInfo.user_agent || '';
    const currentUA = savedResolvedUA;

    /** @type {string} */
    let currentFetchAs = configInfo.fetch_as ?? 'auto';
    // Per-subscription "allow local network addresses" (stored in metadata).
    let currentAllowPrivate = configInfo.allow_private_network === true;

    // Auto-update options
    const autoUpdateOptions = [
        { value: '0', label: t.autoUpdateDisabled || 'Disabled' },
        { value: '43200', label: t.autoUpdate12h || 'Every 12 hours' },
        { value: '86400', label: t.autoUpdate1d || 'Every day' },
        { value: '259200', label: t.autoUpdate3d || 'Every 3 days' },
    ];
    // An interval outside the four presets (older versions, imports) is shown as its own
    // option and kept unless the user picks another one; it used to read as "Off" and be
    // switched off on Save.
    if (currentInterval > 0 && !autoUpdateOptions.some(o => o.value === String(currentInterval))) {
        // Not rounded: 30 minutes must not read as "every 1 h".
        const hours = new Intl.NumberFormat(appStore.get('currentLang') || 'en', { maximumFractionDigits: 2 }).format(currentInterval / 3600);
        autoUpdateOptions.push({ value: String(currentInterval), label: tr('autoUpdateEveryHours', { hours }) });
    }
    const intervalTabs = autoUpdateOptions.map(opt =>
        `<button type="button" role="radio" class="choice-card choice-card-compact" aria-checked="${opt.value === String(currentInterval) ? 'true' : 'false'}" data-value="${opt.value}"><span class="choice-card-title">${escapeHtml(opt.label)}</span></button>`
    ).join('');

    // Determine which UA option is currently selected (prefix match for versioned values)
    const matchedUAOpt = UA_OPTIONS.find(o => {
        if (o.value === '') return currentUA === '';
        return currentUA.startsWith(o.value);
    });
    const currentUALabel = matchedUAOpt ? uaLabel(matchedUAOpt, t) : (t.uaUseGlobal || 'Use Global');
    let currentUAValue = matchedUAOpt?.value ?? '';

    // Build UA dropdown menu items
    const uaMenuItems = UA_OPTIONS.map(opt => {
        const lbl = uaLabel(opt, t);
        return `<button type="button" data-value="${opt.value}" data-label="${escapeAttr(lbl)}" class="dropdown-option w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors">${escapeHtml(lbl)}</button>`;
    }).join('');

    // Remove any existing modal to prevent duplicate IDs
    const existingModal = document.getElementById('edit-subscription-modal');
    if (existingModal) {
        activeEditDropdown?.dispose();
        activeEditDropdown = null;
        activeEditUADropdown?.dispose();
        activeEditUADropdown = null;
        existingModal.remove();
    }

    // Animation duration (ms) — keep in sync with CSS transitions below
    const ANIMATION_DURATION = 300;

    // Create modal overlay (matching smart proxy config style)
    let isClosing = false;
    let isSaving = false;
    const modal = document.createElement('div');
    modal.id = 'edit-subscription-modal';
    modal.className = 'fixed inset-0 z-[var(--z-modal)] flex items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md opacity-0 transition-opacity';
    modal.style.transitionDuration = `${ANIMATION_DURATION}ms`;
    // Escape all translation strings for XSS safety
    // eslint-disable-next-line no-unsanitized/property -- values escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    modal.innerHTML = `
        <div class="glass-card dialog-card w-[440px] max-h-[92vh] overflow-y-auto p-6 space-y-5">
            <div class="flex items-center justify-between">
                <h3 class="dialog-title">${escapeHtml(t.editSubscription || 'Edit Subscription')}</h3>
                <button id="edit-modal-close" class="dialog-close" aria-label="${escapeHtml(t.close || 'Close')}">
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 6L6 18M6 6l12 12"/></svg>
                </button>
            </div>
            <div class="space-y-4">
                <div class="flex flex-col gap-1.5">
                    <label for="edit-name" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.subscriptionName || 'Name')}</label>
                    <input id="edit-name" type="text" value="" class="form-control form-control-md">
                </div>
                <div class="flex flex-col gap-1.5">
                    <label for="edit-url" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.subscriptionUrl || 'Subscription URL')}</label>
                    <div id="edit-url-current" class="edit-url-current${configInfo.url_display ? '' : ' hidden'}">
                        <span id="edit-url-display" class="edit-url-display"></span>
                        <button id="edit-url-change" type="button" class="btn-ghost">${escapeHtml(t.changeSubscriptionUrl || 'Change')}</button>
                    </div>
                    <div id="edit-url-input-wrap" class="input-paste-wrapper${configInfo.url_display ? ' hidden' : ''}">
                        <input id="edit-url" type="text" value="" placeholder="${escapeAttr(t.subscriptionUrlPlaceholder || 'Enter new URL to replace')}" class="form-control form-control-md">
                        ${renderPasteButtonHtml('edit-url-paste-btn', t.paste || 'Paste')}
                    </div>
                </div>
                <div class="flex flex-col gap-1.5">
                    <label class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.editUALabel || t.editUA || 'User-Agent')}</label>
                    <div id="edit-ua-wrap" class="relative">
                        <button id="edit-ua-trigger" type="button" class="select-common edit-select-tall w-full flex items-center justify-between text-xs">
                            <span id="edit-ua-label">${escapeHtml(currentUALabel)}</span>
                            <svg class="w-3.5 h-3.5 text-[var(--text-muted)] transition-transform duration-[var(--zephyr-time-micro)] dropdown-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m6 9 6 6 6-6"></path></svg>
                        </button>
                        <div id="edit-ua-menu" class="hidden absolute inset-inline-0 top-[calc(100%+6px)] rounded-lg border border-[var(--zephyr-border-default)] bg-[var(--zephyr-bg-elevated)] shadow-2xl z-30">
                            <div class="menu-scroll">
                                ${uaMenuItems}
                            </div>
                        </div>
                        <select id="edit-ua-select" class="hidden">
                            ${UA_OPTIONS.map(opt => `<option value="${opt.value}" ${opt.value === currentUAValue ? 'selected' : ''}>${escapeHtml(uaLabel(opt, t))}</option>`).join('')}
                        </select>
                    </div>
                    <p class="edit-field-hint">${escapeHtml(tr('editUAHint'))}</p>
                </div>
                <div class="flex flex-col gap-1.5">
                    <label for="edit-fetch-as" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.subscriptionFetchAs || tr('subscriptionFetchAs'))}</label>
                    <select id="edit-fetch-as" class="form-control form-control-md">
                        <option value="auto">${escapeHtml(t.subscriptionFetchAuto || tr('subscriptionFetchAuto'))}</option>
                        <option value="clashOnly">${escapeHtml(t.subscriptionFetchClashOnly || tr('subscriptionFetchClashOnly'))}</option>
                        <option value="clashAndSingBox">${escapeHtml(t.subscriptionFetchBoth || tr('subscriptionFetchBoth'))}</option>
                    </select>
                </div>
                <div class="flex flex-col gap-1.5">
                    <span id="edit-auto-update-label" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.autoUpdateInterval || 'Auto Update')}</span>
                    <div id="edit-auto-update" class="choice-grid w-full" role="radiogroup" aria-labelledby="edit-auto-update-label" data-value="${String(currentInterval)}">
                        ${intervalTabs}
                    </div>
                    <p id="edit-next-update" class="edit-field-hint"></p>
                </div>
                <div class="edit-switch-row">
                    <div class="flex items-center justify-between gap-4">
                        <div class="min-w-0">
                            <p id="edit-private-network-label" class="text-xs font-semibold text-[var(--text-primary)]">${escapeHtml(t.editAllowPrivateNetwork || 'Allow local network addresses')}</p>
                            <p id="edit-private-network-hint" class="edit-field-hint mt-0.5">${escapeHtml(t.editAllowPrivateNetworkHint || 'Try turning this on if this subscription keeps failing to update.')}</p>
                        </div>
                        <label class="ios-switch shrink-0"><input type="checkbox" id="edit-private-network" aria-labelledby="edit-private-network-label" aria-describedby="edit-private-network-hint edit-private-network-warning"><span class="switch-slider"></span></label>
                    </div>
                    <p id="edit-private-network-warning" class="private-network-warning" role="note" hidden>${escapeHtml(t.allowPrivateNetworkWarning || 'Only turn this on for subscriptions you trust: it lets this subscription\'s address point to devices on your local network.')}</p>
                </div>
            </div>
            <div class="flex justify-end gap-2 pt-1">
                <button id="edit-modal-cancel" type="button" class="btn-ghost">${escapeHtml(t.cancel || 'Cancel')}</button>
                <button id="edit-modal-save" type="button" class="btn-primary">${escapeHtml(t.save || 'Save')}</button>
            </div>
        </div>
    `;

    document.body.appendChild(modal);

    // Cache panel reference for animations
    const panel = /** @type {HTMLElement | null} */ (modal.querySelector('.glass-card'));

    // Fade the overlay in (double rAF so the transparent state paints first);
    // the card plays the shared dialog entrance (.dialog-card) on its own.
    requestAnimationFrame(() => {
        requestAnimationFrame(() => {
            if (!modal.isConnected || isClosing) return;
            modal.classList.remove('opacity-0');
        });
    });

    // Set input value via DOM property (safe from XSS — no innerHTML interpolation)
    const editNameInput = /** @type {HTMLInputElement} */ (modal.querySelector('#edit-name'));
    if (editNameInput) editNameInput.value = currentStem;
    const fetchAsInput = /** @type {HTMLSelectElement | null} */ (modal.querySelector('#edit-fetch-as'));
    if (fetchAsInput) fetchAsInput.value = currentFetchAs;
    const privateNetworkInput = /** @type {HTMLInputElement | null} */ (modal.querySelector('#edit-private-network'));
    const privateNetworkWarning = /** @type {HTMLElement | null} */ (modal.querySelector('#edit-private-network-warning'));
    if (privateNetworkInput) {
        privateNetworkInput.checked = currentAllowPrivate;
        // The risk is shown while the switch is on, so it is read before saving.
        const syncWarning = () => { if (privateNetworkWarning) privateNetworkWarning.hidden = !privateNetworkInput.checked; };
        syncWarning();
        privateNetworkInput.addEventListener('change', syncWarning);
    }

    // Current link, read-only until "Change" (it used to be an empty box, as if the link were lost).
    const urlDisplayEl = modal.querySelector('#edit-url-display');
    if (urlDisplayEl) {
        urlDisplayEl.textContent = configInfo.url_display || '';
        /** @type {HTMLElement} */ (urlDisplayEl).title = configInfo.url_display || '';
    }
    modal.querySelector('#edit-url-change')?.addEventListener('click', () => {
        modal.querySelector('#edit-url-current')?.classList.add('hidden');
        modal.querySelector('#edit-url-input-wrap')?.classList.remove('hidden');
        /** @type {HTMLInputElement|null} */ (modal.querySelector('#edit-url'))?.focus();
    });

    // Auto-update as choice cards: four or more single-choice options use
    // cards, two or three use a segmented control.
    const intervalGroup = /** @type {HTMLElement|null} */ (modal.querySelector('#edit-auto-update'));
    intervalGroup?.style.setProperty('--choice-cols', String(autoUpdateOptions.length));
    intervalGroup?.querySelectorAll('.choice-card').forEach((tab) => {
        tab.addEventListener('click', () => {
            intervalGroup.querySelectorAll('.choice-card').forEach((b) => {
                b.setAttribute('aria-checked', b === tab ? 'true' : 'false');
            });
            intervalGroup.dataset.value = /** @type {HTMLElement} */ (tab).dataset.value || '0';
            syncTablist(intervalGroup);
            renderNextUpdate();
        });
    });
    syncTablist(intervalGroup);
    // A scheduled update made while the panel is open moves it (see below).
    let lastUpdated = configInfo.last_updated || 0;
    // "Next update: today 21:40" under the interval, following the selected tab.
    function renderNextUpdate() {
        const el = modal.querySelector('#edit-next-update');
        if (!el) return;
        const text = formatNextUpdate(lastUpdated, Number.parseInt(intervalGroup?.dataset.value || '0', 10));
        el.textContent = text;
        el.classList.toggle('hidden', !text);
    }
    renderNextUpdate();
    // The line ages while the panel stays open ("today 21:40" becomes "soon",
    // "tomorrow" becomes "today"), and a scheduled update of this
    // subscription made meanwhile moves the next one.
    const nextUpdateTimer = setInterval(() => {
        if (!modal.isConnected) { stopNextUpdate(); return; }
        if (!document.hidden) renderNextUpdate();
    }, SUB_AGE_REFRESH_MS);
    // Each update starts its own read: only the newest one's answer counts,
    // so an older list answering last does not bring back an older time.
    let nextUpdateRead = 0;
    const offNextUpdate = Bus.on(Events.SUBSCRIPTION_UPDATED, (/** @type {{ name?: string | null } | undefined} */ data) => {
        if (!modal.isConnected) { stopNextUpdate(); return; }
        if (data?.name && data.name !== configInfo.name) return;
        const read = ++nextUpdateRead;
        void invoke(COMMANDS.LIST_CONFIGS).then((/** @type {any[]} */ list) => {
            const fresh = Array.isArray(list) ? list.find((c) => c?.name === configInfo.name) : null;
            if (read !== nextUpdateRead || !modal.isConnected || !fresh?.last_updated) return;
            lastUpdated = fresh.last_updated;
            renderNextUpdate();
        }).catch(() => {});
    });
    function stopNextUpdate() {
        clearInterval(nextUpdateTimer);
        offNextUpdate();
    }
    activeEditDropdown = null;

    const uaDropdown = initCustomDropdown({
        wrapId: 'edit-ua-wrap',
        triggerId: 'edit-ua-trigger',
        menuId: 'edit-ua-menu',
        labelId: 'edit-ua-label',
        selectId: 'edit-ua-select',
    });
    activeEditUADropdown = uaDropdown;

    // A delayed callback belongs only to this panel, even if Edit reopens.
    const focusTimer = setTimeout(() => {
        if (editNameInput?.isConnected && !isClosing) editNameInput.focus();
    }, 100);
    const closeModal = () => {
        if (isClosing || isSaving) return;
        isClosing = true;
        clearTimeout(focusTimer);
        stopNextUpdate();
        uaDropdown?.dispose();
        activeEditDropdown = null;
        activeEditUADropdown = null;
        dialogLeave(panel);
        modal.classList.add('opacity-0', 'pointer-events-none');
        trap.deactivate();
        refocusRedrawnOpener(opener, modal);
        setTimeout(() => modal.remove(), ANIMATION_DURATION);
    };
    // Esc closes, Tab stays inside, Enter in a text field saves.
    // Where Edit was opened from, read before the trap moves focus away.
    const opener = openerCardControl();
    const trap = createFocusTrap(modal, {
        onEscape: () => closeModal(),
        // An open User-Agent menu takes Escape itself and closes just the menu.
        passEscape: () => {
            const menu = document.getElementById('edit-ua-menu');
            return !!menu && !menu.classList.contains('hidden');
        },
    });
    // Closed before the first frame: never arm the trap for a removed modal.
    requestAnimationFrame(() => { if (!isClosing && modal.isConnected) trap.activate(); });
    modal.addEventListener('keydown', (e) => {
        const target = /** @type {HTMLElement} */ (e.target);
        if (e.key === 'Enter' && target instanceof HTMLInputElement && target.type !== 'checkbox' && !e.isComposing) {
            e.preventDefault();
            document.getElementById('edit-modal-save')?.click();
        }
    });
    // Close handlers
    document.getElementById('edit-modal-close')?.addEventListener('click', closeModal);
    document.getElementById('edit-modal-cancel')?.addEventListener('click', closeModal);
    modal.addEventListener('click', (e) => { if (e.target === modal) closeModal(); });

    modal.querySelector('#edit-url-paste-btn')?.addEventListener('click', (e) => {
        e.preventDefault();
        const editUrlInput = /** @type {HTMLInputElement | null} */ (modal.querySelector('#edit-url'));
        if (editUrlInput) {
            void pasteWithFeedback(editUrlInput, showNotification, translations, appStore.get('currentLang') || 'en');
        }
    });

    // Save handler
    document.getElementById('edit-modal-save')?.addEventListener('click', async () => {
        if (isClosing || isSaving) return;
        const editNameEl = document.getElementById('edit-name');
        const newName = (editNameEl instanceof HTMLInputElement ? editNameEl.value : '').trim() || '';
        const editUrlEl = document.getElementById('edit-url');
        const newUrl = (editUrlEl instanceof HTMLInputElement ? editUrlEl.value : '').trim() || '';
        const editIntervalEl = document.getElementById('edit-auto-update');
        const newInterval = Number.parseInt(editIntervalEl?.dataset.value || String(currentInterval), 10);

        if (!newName) {
            showNotification(t.subscriptionNameRequired || 'Subscription name is required', 'error');
            return;
        }

        // A running update downloads under the old name: renaming now would let it
        // bring the old file back and leave the renamed card without its busy state.
        if (configStem(newName) !== currentStem && _subUpdating.has(configInfo.name)) {
            showNotification(t.subRenameWhileUpdating || 'This subscription is updating. Rename it once the update finishes.', 'error');
            return;
        }

        const linkCode = newUrl ? validateHttpUrl(newUrl) : '';
        if (linkCode) {
            showNotification(linkCode === 'scheme'
                ? (t.linkErrorScheme || 'Only http:// and https:// links are supported')
                : (t.linkErrorInvalid || 'Not a valid link'), 'error');
            return;
        }

        isSaving = true;
        // Busy while the rename is in flight: an update started during the
        // writes below would download under the old name.
        const renaming = configStem(newName) !== currentStem;
        if (renaming) _subUpdating.add(configInfo.name);
        const saveBtn = document.getElementById('edit-modal-save');
        const cancelBtn = document.getElementById('edit-modal-cancel');
        if (saveBtn) saveBtn.classList.add('opacity-50', 'pointer-events-none');
        if (cancelBtn) cancelBtn.classList.add('opacity-50', 'pointer-events-none');

        let anyWriteCommitted = false;
        try {
            // Update URL, interval, and UA on the current name first.
            // This ensures that if an update fails, the state remains consistent
            // under the original name (more recoverable than a failed rename).
            if (newUrl) {
                await invoke(COMMANDS.UPDATE_CONFIG_URL, { name: configInfo.name, newUrl });
                anyWriteCommitted = true;
            }
            if (newInterval !== currentInterval) {
                await invoke(COMMANDS.UPDATE_SUBSCRIPTION_INTERVAL, { name: configInfo.name, interval: newInterval });
                currentInterval = newInterval;
                anyWriteCommitted = true;
            }
            // Saved before the link download below, which reads it from metadata.
            const newAllowPrivate = privateNetworkInput ? privateNetworkInput.checked : currentAllowPrivate;
            if (newAllowPrivate !== currentAllowPrivate) {
                await invoke(COMMANDS.UPDATE_SUBSCRIPTION_PRIVATE_NETWORK, { name: configInfo.name, allow: newAllowPrivate });
                currentAllowPrivate = newAllowPrivate;
                anyWriteCommitted = true;
            }
            const newFetchAs = fetchAsInput?.value || currentFetchAs;
            if (newFetchAs !== currentFetchAs) {
                await invoke(COMMANDS.UPDATE_SUBSCRIPTION_FETCH_AS, { name: configInfo.name, mode: newFetchAs });
                currentFetchAs = newFetchAs;
                anyWriteCommitted = true;
            }
            // Save per-subscription UA only if the selection actually changed
            const editUAEl = document.getElementById('edit-ua-select');
            const newUAPrefix = (editUAEl instanceof HTMLSelectElement ? editUAEl.value : '');
            // The UA the download below must use: the last successfully saved agent.
            let effectiveUA = savedResolvedUA;
            if (newUAPrefix !== currentUAValue) {
                const resolvedUA = await resolvePerSubUA(newUAPrefix);
                await invoke(COMMANDS.UPDATE_SUBSCRIPTION_UA, { name: configInfo.name, userAgent: resolvedUA });
                currentUAValue = newUAPrefix;
                savedResolvedUA = resolvedUA || '';
                effectiveUA = savedResolvedUA;
                anyWriteCommitted = true;
                // A link download still queued from an earlier edit uses the agent saved now.
                if (_subFollowUp.has(configInfo.name)) _subFollowUp.set(configInfo.name, effectiveUA);
                // So does a download still waiting for its slot.
                if (_subWaitingUa.has(configInfo.name)) _subWaitingUa.set(configInfo.name, effectiveUA);
            }

            // Rename last — if this fails, updates are still applied under the old name
            let finalName = configInfo.name;
            if (renaming) {
                // The backend returns the file name it actually used (extension, sanitising).
                // A scheduled reload reading the settings meanwhile waits for the note.
                const renameNoted = beginProfileRename();
                try {
                    const renamed = await invoke(COMMANDS.RENAME_CONFIG, { oldName: configInfo.name, newName });
                    finalName = typeof renamed === 'string' && renamed ? renamed : finalName;
                    noteProfileRenamed(configInfo.name, finalName);
                } finally {
                    renameNoted();
                }
                _subUpdating.delete(configInfo.name);
                renameKnownSelection(configInfo.name, finalName);
                invalidateSettingsCache();
                // An "update failed" mark follows the subscription to its new name.
                const failure = _subUpdateErrors.get(configInfo.name);
                _subUpdateErrors.delete(configInfo.name);
                if (failure !== undefined && finalName !== configInfo.name) _subUpdateErrors.set(finalName, failure);
            }

            invalidateConfigsCache();

            isSaving = false;
            closeModal();
            if (newUrl && !configInfo.url_display) {
                // A local profile just got a link: keep its contents until the user
                // presses Update, rather than overwriting the hand-written file now.
                showNotification(t.notifUrlUpdated || 'Subscription URL updated', 'success');
            } else if (newUrl) {
                if (_subUpdating.has(finalName)) {
                    // An update of this subscription is already downloading (it may
                    // have read the old link): a second download now would write the
                    // same file at once, so the new link downloads when it ends.
                    _subFollowUp.set(finalName, effectiveUA);
                    showNotification(t.notifUrlUpdated || 'Subscription URL updated', 'success');
                } else {
                    _subUpdating.add(finalName);
                    // Show the saved name and link now, busy: the download (and a
                    // possible core restart) can take a while, and the old card would
                    // act on the old name.
                    moduleRenderConfigs?.(true);
                    // A new link only matters once its nodes are downloaded: do that now.
                    try {
                        await downloadSubscription(finalName, effectiveUA);
                        _subUpdateErrors.delete(finalName);
                        showNotification(t.notifUrlUpdatedAndDownloaded || t.notifUrlUpdated || 'Subscription URL updated', 'success');
                    } catch (dlErr) {
                        setSubUpdateError(finalName, String(dlErr instanceof Error ? dlErr.message : dlErr));
                        showNotification(`${t.notifUrlSavedDownloadFailed || 'Link saved, but the download failed'}: ${dlErr}`, 'error');
                    } finally {
                        finishSubUpdate(finalName);
                    }
                }
            } else {
                showNotification(t.notifSettingsSaved || 'Settings saved', 'success');
            }
            // Force fresh render to get updated metadata
            moduleRenderConfigs?.(true);
        } catch (err) {
            if (renaming) _subUpdating.delete(configInfo.name);
            isSaving = false;
            if (saveBtn) saveBtn.classList.remove('opacity-50', 'pointer-events-none');
            if (cancelBtn) cancelBtn.classList.remove('opacity-50', 'pointer-events-none');
            if (anyWriteCommitted) {
                // Earlier writes in this save already committed: refresh the cached
                // config list so reopening Edit reflects the persisted values.
                invalidateConfigsCache();
                moduleRenderConfigs?.(true);
            }
            showNotification(String(err), 'error');
        }
    });
}

/**
 * @returns {string | null}
 */
function getFakeClientUA() {
    const storedEnabled = localStorage.getItem('fakeClientEnabled');
    const enabled = storedEnabled === 'true';
    if (!enabled) return null;
    const type = localStorage.getItem('fakeClientType');
    if (type === 'custom') {
        const custom = localStorage.getItem('fakeClientCustom');
        return custom ? custom : null;
    }
    return type || null;
}

/**
 * Resolve a UA prefix (from the per-subscription dropdown) to a full versioned UA string.
 * Uses latest client versions from the backend to build the full UA.
 * @param {string} prefix - e.g. 'clash-verge', 'mihomo-party', 'Flclash', 'Shadowrocket', or ''
 * @returns {Promise<string | null>} Full versioned UA or null for 'Use Global'
 */
async function resolvePerSubUA(prefix) {
    if (!prefix) return null;
    // Shadowrocket uses plain UA string (no version suffix)
    if (prefix === 'Shadowrocket') return 'Shadowrocket';
    try {
        /** @type {{verge: string, mihomo_party: string, flclash: string}} */
        const versions = await invoke(COMMANDS.GET_LATEST_CLIENT_VERSIONS);
        if (versions) {
            if (prefix === 'clash-verge') return versions.verge || prefix;
            if (prefix === 'mihomo-party') return versions.mihomo_party || prefix;
            if (prefix === 'Flclash') return versions.flclash || prefix;
        }
    } catch {
        // Fallback: return prefix as-is if version fetch fails
        return prefix;
    }
    return prefix;
}

/** @returns {string | null} */
function getSubscriptionUserAgent() {
    return getFakeClientUA();
}

let latestSubscriptionMenuRequest = 0;

/**
 * Initialize subscription management controls.
 *
 * @param {object} opts
 * @param {HTMLElement|null} opts.subAddBtn - The "Add Subscription" button.
 * @param {HTMLElement|null} opts.updateAllSubBtn - The "Update All Subscriptions" button.
 * @param {HTMLElement|null} opts.configsList - The configs list container.
 */
export function initSubscriptionSettings({
    subAddBtn,
    updateAllSubBtn,
    configsList,
}) {
    let subscriptionMenuRequest = 0;
    let disposed = false;
    // Document/window listeners the card drag binds; destroy() removes them so
    // a later mount's drag is not also handled by this one's.
    const dragListeners = new AbortController();
    /** Puts back a card held mid-drag; set once the drag listeners are bound. */
    /** @type {(() => void)|null} */
    let cancelActiveDrag = null;
    /** The floating copy still landing after a drop, and its animation. */
    /** @type {{ clone: HTMLElement, animation: Animation } | null} */
    let dropSettling = null;
    /** @type {(() => void)|null} */
    let disposePendingMenu = null;
    /** @type {string|null} */
    let pendingMenuProfile = null;
    /** @type {HTMLElement|null} */
    let mountedMenu = null;
    /** @type {string|null} */
    let mountedMenuProfile = null;
    /** @type {any[]} Latest accepted subscription metadata for retained menus. */
    let renderedConfigs = [];
    /** @type {Set<() => void>} */
    const menuFocusCleanups = new Set();
    /** @type {Map<string, (unconfirmed?: boolean) => Promise<void> | undefined>} Refresh callbacks owned by the current menu's rows. */
    const bindingRefreshes = new Map();
    let menuRemovalObserver = /** @type {MutationObserver|null} */ (null);
    const cleanupMountedMenu = () => {
        menuFocusCleanups.forEach((cleanup) => cleanup());
        menuFocusCleanups.clear();
        bindingRefreshes.clear();
        menuRemovalObserver?.disconnect();
        menuRemovalObserver = null;
        mountedMenu = null;
        mountedMenuProfile = null;
    };

    // ---- Subscription add ----
    if (subAddBtn) {
        subAddBtn.onclick = async () => {
            /** @type {any} */
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
            const picked = await showLinkDialog({
                title: t.addSubscription || 'Add Subscription',
                confirmText: t.add || 'Add',
                urlLabel: t.subscriptionUrl || 'Subscription URL',
                withName: true,
                nameLabel: t.subscriptionName || 'Name',
                suggestName: extractNameFromUrl,
                withPrivateNetwork: true,
            });
            if (!picked) return;
            const url = picked.url;
            /** @type {any} */
            const t2 = /** @type {any} */ (translations)[appStore.get('currentLang')];
            // A placeholder card shows the download is under way (it used to be a lone toast).
            const pending = document.createElement('div');
            pending.className = 'glass-card sub-card-pending p-4 flex items-center gap-3';
            const spin = document.createElement('span');
            spin.className = 'inline-flex shrink-0 text-accent';
            spin.appendChild(svgElement(SVG_ICONS.loadingSmall2));
            const pendingText = document.createElement('span');
            pendingText.className = 'text-xs text-[var(--text-secondary)]';
            pendingText.textContent = t2.notifDownloadingSub || 'Downloading subscription...';
            pending.append(spin, pendingText);
            configsList?.appendChild(pending);
            stopSmoothScrollAround(pending);
            pending.scrollIntoView({ block: 'nearest' });
            let downloaded = false;
            try {
                const userAgent = getSubscriptionUserAgent();
                const name = picked.name || extractNameFromUrl(url) || 'subscription';
                /** @type {any} */
                const invokeArgs = { url, name, overwrite: false };
                if (picked.allowPrivateNetwork) {
                    invokeArgs.allowPrivateNetwork = true;
                }
                if (userAgent) {
                    invokeArgs.userAgent = userAgent;
                }
                await subDownloadSlot();
                /** @type {{name: string, message?: string}} */
                const savedConfig = await invoke(COMMANDS.DOWNLOAD_SUB, invokeArgs);
                downloaded = true;
                let savedConfigName = savedConfig.name;
                // A new download may be named from the provider's filename or rules;
                // a name the user typed wins.
                const wanted = (picked.name || '').trim();
                if (wanted && configStem(savedConfigName) !== configStem(wanted)) {
                    try {
                        const renamed = await invoke(COMMANDS.RENAME_CONFIG, { oldName: savedConfigName, newName: wanted });
                        if (typeof renamed === 'string' && renamed) savedConfigName = renamed;
                    } catch (e) {
                        rulesLogger.warn('Could not apply the chosen subscription name', e);
                        if (!/same as the current name/i.test(String(e instanceof Error ? e.message : e))) showNotification(`${t.rename || 'Rename'}: ${String(e instanceof Error ? e.message : e)}`, 'warning');
                    }
                }

                invalidateConfigsCache();
                // A fresh download: no failure from an older subscription of the same name.
                _subUpdateErrors.delete(savedConfigName);

                /** @type {any} */
                const subSettings = await invoke(COMMANDS.GET_SETTINGS);
                const currentConfig = currentProfile(subSettings, 'config.yaml');
                if (sameProfileFile(currentConfig, savedConfigName)) {
                    // The download succeeded: report it now and restart once the
                    // network lock is free (a core update can hold it for minutes).
                    // A failed restart is a warning, not a failed add.
                    void restartUpdatedProfile(savedConfigName).catch((restartErr) => {
                        rulesLogger.warn('[settings] Core restart after adding the current profile failed:', restartErr);
                        showNotification(String(restartErr instanceof Error ? restartErr.message : restartErr), 'warning');
                    });
                } else if (appStore.get('noSubscription')) {
                    // The first subscription: nothing is loaded yet, so start using it
                    // (otherwise the empty state stays up after adding it). It is saved
                    // either way, so a failed switch is a warning, not a failed add.
                    const activate = async () => {
                        try {
                            if (appStore.get('noSubscription')) {
                                // Read under the lock: launch arguments saved while
                                // this waited for it are the ones to start with.
                                /** @type {any} */
                                const lockedSettings = await invoke(COMMANDS.GET_SETTINGS);
                                await switchToConfig(savedConfigName, lockedSettings?.custom_args || []);
                            }
                        } finally {
                            appStore.set('isNetworkUpdating', false);
                        }
                    };
                    // The download already succeeded: report it now and activate in the
                    // background, since waiting for the lock can take up to 15 s.
                    void (async () => {
                        if (!(await acquireNetworkLock())) {
                            // Another operation still holds the lock: say so, and activate
                            // the saved profile once it is released instead of dropping it.
                            /** @type {any} */
                            const tBusy = /** @type {any} */ (translations)[appStore.get('currentLang')] || translations.en;
                            showNotification(tBusy.consoleSubUpdateBusy || 'Update in progress, please wait', 'warning');
                            while (!(await acquireNetworkLock())) { /* keep waiting */ }
                        }
                        await activate();
                        void renderConfigs();
                    })().catch((switchErr) => {
                        rulesLogger.warn('[settings] Activating the first subscription failed:', switchErr);
                        showNotification(String(switchErr instanceof Error ? switchErr.message : switchErr), 'warning');
                    });
                }

                /** @type {any} */
                const t3 = /** @type {any} */ (translations)[appStore.get('currentLang')];
                showNotification(t3.notifSubSuccess, 'success');
                pending.remove();
                await renderConfigs();
                const fresh = configsList?.querySelector(`[data-config-name="${CSS.escape(savedConfigName)}"]`);
                fresh?.classList.add('sub-card-flash');
                setTimeout(() => fresh?.classList.remove('sub-card-flash'), 1200);
            } catch (err) {
                pending.remove();
                const error = /** @type {Error} */ (err instanceof Error ? err : new Error(String(err)));
                /** @type {any} */
                const t4 = /** @type {any} */ (translations)[appStore.get('currentLang')];
                showNotification(`${t4.notifSubFailed}: ${error}`, 'error');
                // The file is already saved (a later restart failed): show it, so a retry
                // with the same name does not collide with a card the list hides.
                if (downloaded) {
                    invalidateConfigsCache();
                    await renderConfigs().catch((e) => rulesLogger.warn('Refresh after failed add', e));
                }
            }
        };
    }

    // ---- Update all subscriptions ----
    if (updateAllSubBtn) {
        updateAllSubBtn.onclick = async () => {
            /** @type {any} */
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
            /** @type {any} */
            const configs = await invoke(COMMANDS.LIST_CONFIGS);
            const allSubs = configs.filter(/** @param {any} c */ (c) => c.url_display);
            // One already downloading (its card's Update or a new link) is left
            // out: a second download would write the same file at once.
            const subConfigs = allSubs.filter(/** @param {any} c */ (c) => !_subUpdating.has(c.name));

            if (allSubs.length === 0) {
                showNotification(t.notifNoSubToUpdate, 'info');
                return;
            }
            if (subConfigs.length === 0) {
                notifyAlreadyUpdating();
                return;
            }

            const icon = updateAllSubBtn.querySelector('svg');
            if (icon) icon.classList.add('animate-spin');
            updateAllSubBtn.classList.add('opacity-50', 'pointer-events-none');
            /** @type {string[]} */
            let marked = [];

            try {
                showNotification(t.notifUpdateCount.replace('{count}', String(subConfigs.length)));

                // Build batch items: only names needed, URLs resolved internally by backend
                const userAgent = getSubscriptionUserAgent();
                const batchItems = subConfigs.map(/** @param {any} c */ (c) => ({ name: c.name }));

                // Busy like a card's own update, until the core restart below is
                // done too: no rename or second download meanwhile. The cards
                // show it.
                marked = batchItems.map((/** @type {{name: string}} */ i) => i.name);
                for (const n of marked) _subUpdating.add(n);
                void renderConfigs();
                // Single batch call — no per-item rate limiting
                /** @type {Array<{name: string, success: boolean, error?: string}>} */
                const results = await invoke(COMMANDS.DOWNLOAD_SUB_BATCH, {
                    items: batchItems,
                    userAgent: userAgent || null,
                });

                const { successCount, failCount, failedNames } = recordBatchResults(results);

                invalidateConfigsCache();

                // The files are saved: report them now. The restart may wait
                // minutes for the network lock (a core update holds it).
                notifyBatchOutcome(results, successCount, failCount, failedNames);
                await restartIfCurrentUpdated(results);
            } catch (err) {
                const error = /** @type {Error} */ (err instanceof Error ? err : new Error(String(err)));
                showNotification(error.toString(), 'error');
            } finally {
                if (icon) icon.classList.remove('animate-spin');
                updateAllSubBtn.classList.remove('opacity-50', 'pointer-events-none');
                // Also after a failed batch or restart: no card keeps spinning.
                for (const n of marked) finishSubUpdate(n);
                if (marked.length) void renderConfigs();
            }
        };
    }

    // ---- Subscription card right-click context menu (rule library integration) ----

    /**
     * Show a context menu anchored at (x, y) for the given subscription card.
     *
     * @param {MouseEvent} e
     * @param {{ name: string, url_display?: string | null, last_updated?: number | null, auto_update_interval?: number | null, user_agent?: string | null, allow_private_network?: boolean | null, fetch_as?: 'auto' | 'clashOnly' | 'clashAndSingBox' }} configInfo
     * @param {HTMLElement|null} [keyboardSource]
     */
    const showSubscriptionContextMenu = async (e, configInfo, keyboardSource = null) => {
        if (disposed) return;
        e.preventDefault();
        e.stopPropagation();
        disposePendingMenu?.();
        mountedMenu?.remove();
        cleanupMountedMenu();
        const request = ++subscriptionMenuRequest;
        const sharedRequest = ++latestSubscriptionMenuRequest;
        pendingMenuProfile = configInfo.name;
        const origin = e.currentTarget instanceof HTMLElement ? e.currentTarget : null;
        const currentCard = () => [...(configsList?.querySelectorAll('[data-config-name]') || [])]
            .find((card) => /** @type {HTMLElement} */ (card).dataset.configName === configInfo.name);
        const ownsRequest = () => sharedRequest === latestSubscriptionMenuRequest && request === subscriptionMenuRequest && !!currentCard()?.isConnected;
        let focusMoved = false;
        /** @param {FocusEvent} event */
        const noteFocus = (event) => {
            if (keyboardAnchor && event.target !== keyboardAnchor && (event.target !== document.body || keyboardAnchor.isConnected)) focusMoved = true;
        };
        const cancelPending = () => {
            if (request === subscriptionMenuRequest) subscriptionMenuRequest++;
            dispose();
        };
        /** @param {KeyboardEvent} event */
        const cancelOnEscape = (event) => {
            if (event.key !== 'Escape') return;
            const restoreFocus = !focusMoved && keyboardAnchor && !keyboardAnchor.isConnected && document.activeElement === document.body;
            cancelPending();
            if (restoreFocus) resolveFocusTarget()?.focus({ preventScroll: true });
        };
        const dispose = () => {
            document.removeEventListener('click', cancelPending, true);
            document.removeEventListener('keydown', cancelOnEscape, true);
            document.removeEventListener('focusin', noteFocus);
            if (disposePendingMenu === dispose) { disposePendingMenu = null; pendingMenuProfile = null; }
        };
        disposePendingMenu = dispose;
        document.addEventListener('click', cancelPending, { once: true, capture: true });
        document.addEventListener('keydown', cancelOnEscape, true);

        const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[appStore.get('currentLang')]);
        const name = configInfo.name;
        // Stem name for __when__.profile matching (must match get_current_profile() which uses file_stem)
        const profileStem = name.replace(/\.(yaml|yml)$/i, '');
        const touch = 'pointerType' in e && e.pointerType === 'touch';
        const keyboardAnchor = keyboardSource ?? (e.clientX === 0 && e.clientY === 0 && !e.ctrlKey && !touch && document.activeElement instanceof HTMLElement
            && document.activeElement !== document.body && origin?.contains(document.activeElement)
            ? document.activeElement : null);
        if (keyboardAnchor) document.addEventListener('focusin', noteFocus);
        const { menu, scroll: menuScroll } = createContextMenuContainer(e);
        // --- "Edit" item ---
        const resolveFocusTarget = () => {
            if (!keyboardAnchor) return null;
            if (keyboardAnchor.isConnected) return keyboardAnchor;
            const current = currentCard();
            return current instanceof HTMLElement ? current : null;
        };
        const editItem = document.createElement('button');
        editItem.type = 'button';
        editItem.className = 'flex items-center gap-2 w-full text-start px-3 py-2 text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] hover:text-[var(--text-primary)] cursor-pointer transition-colors';
        // eslint-disable-next-line no-unsanitized/property -- static SVG + values escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        editItem.innerHTML = `<svg class="w-3.5 h-3.5 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M17 3a2.85 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/><path d="m15 5 4 4"/></svg><span>${escapeHtml(t.edit || 'Edit')}</span>`;
        editItem.addEventListener('click', async (ev) => {
            ev.stopPropagation();
            const current = renderedConfigs.find((config) => config.name === name);
            if (!current) return;
            removeContextMenu();
            resolveFocusTarget()?.focus({ preventScroll: true });
            void showEditPanel({ name, url_display: current.url_display, last_updated: current.last_updated, auto_update_interval: current.auto_update_interval, user_agent: current.user_agent, allow_private_network: current.allow_private_network, fetch_as: current.fetch_as });
        });
        menuScroll.appendChild(editItem);

        // --- Separator ---
        const renameSep = document.createElement('div');
        renameSep.className = 'my-1 border-t border-[var(--zephyr-border-subtle)]';
        menuScroll.appendChild(renameSep);

        // --- "Extract Rules to Library" item ---
        const extractItem = document.createElement('button');
        extractItem.type = 'button';
        extractItem.className = 'flex items-center gap-2 w-full text-start px-3 py-2 text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] hover:text-[var(--text-primary)] cursor-pointer transition-colors';
        // eslint-disable-next-line no-unsanitized/property -- static SVG + values escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        extractItem.innerHTML = `<svg class="w-3.5 h-3.5 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg><span>${escapeHtml(t.ruleLibrarySubscriptionExtract || 'Extract Rules to Library')}</span>`;
        extractItem.addEventListener('click', async (ev) => {
            ev.stopPropagation();
            removeContextMenu();
            resolveFocusTarget()?.focus({ preventScroll: true });
            try {
                const createdFile = await invoke(COMMANDS.RULE_EXTRACT_FROM_PROFILE, {
                    profileId: name,
                    name: name,
                });
                showNotification(`${t.ruleLibraryExtracted || 'Extracted'}: ${createdFile || name}`, 'success');
            } catch (err) {
                showNotification(String(err), 'error');
            }
        });
        menuScroll.appendChild(extractItem);

        // --- Separator ---
        const separator = document.createElement('div');
        separator.className = 'my-1 border-t border-[var(--zephyr-border-subtle)]';
        menuScroll.appendChild(separator);

        // --- "Extension Rules" submenu ---
        try {
            const [ruleFilesData, groupData] = await Promise.all([
                invoke(COMMANDS.RULE_LIST).catch(() => []),
                invoke(COMMANDS.RULE_GROUP_LIST).catch(() => ({ groups: [] })),
            ]);
            if (!ownsRequest()) return;

            // Files switched off in the rule library are parked as .disabled and cannot be read; leave them out.
            const files = /** @type {{filename: string, rule_count: number, source: string, enabled?: boolean, read_only?: boolean}[]} */ (ruleFilesData || [])
                .filter((f) => f.enabled !== false && !f.read_only);
            const groupsList = /** @type {{name: string, files: string[]}[]} */ ((groupData?.groups) || []);

            if (files.length === 0) {
                const emptyItem = document.createElement('div');
                emptyItem.className = 'px-3 py-2 text-2xs text-[var(--text-tertiary)] italic';
                emptyItem.textContent = t.ruleLibraryNoRules || 'No rule files';
                menuScroll.appendChild(emptyItem);
            } else {
                // Section label: these checkboxes enable rule files on this subscription.
                const header = document.createElement('div');
                header.className = 'px-3 pt-2 pb-1 text-2xs font-medium text-[var(--text-tertiary)]';
                header.textContent = t.ctxEnabledRulesHeader || 'Rule files on this subscription';
                menuScroll.appendChild(header);

                // Build a map: filename -> group name (if any)
                const fileGroupMap = /** @type {Map<string, string>} */ (new Map());
                for (const g of groupsList) {
                    for (const f of g.files || []) {
                        fileGroupMap.set(f, g.name);
                    }
                }

                // Group files by their group
                const grouped = /** @type {Map<string, typeof files>} */ (new Map());
                const ungrouped = [];
                for (const f of files) {
                    const groupName = fileGroupMap.get(f.filename);
                    if (groupName) {
                        if (!grouped.has(groupName)) grouped.set(groupName, []);
                        grouped.get(groupName)?.push(f);
                    } else {
                        ungrouped.push(f);
                    }
                }

                // Helper: create a checkbox item for a rule file
                const createRuleItem = (/** @type {{filename: string, rule_count: number}} */ file) => {
                    const item = document.createElement('div');
                    item.className = 'flex items-center gap-2 px-3 py-1.5 text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] hover:text-[var(--text-primary)] transition-colors';
                    const bindingLabel = document.createElement('label');
                    bindingLabel.className = 'flex items-center gap-2 flex-1 min-w-0 cursor-pointer';

                    const checkbox = document.createElement('input');
                    checkbox.type = 'checkbox';
                    checkbox.className = 'w-3 h-3 rounded border-[var(--zephyr-border-default)] bg-[var(--zephyr-bg-input)] text-accent focus:ring-accent/50 shrink-0';
                    checkbox.checked = false;
                    // A default unchecked value is not the saved binding. Do
                    // not let a click race the read that establishes it.
                    checkbox.disabled = true;
                    checkbox.dataset.filename = file.filename;
                    let savedBinding = false;
                    let bindingLoaded = false;
                    let bindingChanged = false;
                    let bindingWritePending = false;
                    let bindingReadSeq = 0;
                    const retryBinding = document.createElement('button');
                    retryBinding.type = 'button';
                    retryBinding.className = 'btn-ghost text-xs hidden';
                    retryBinding.textContent = t.retry || 'Retry';
                    const patternNote = document.createElement('span');
                    patternNote.className = 'text-2xs text-[var(--text-tertiary)] max-w-48 whitespace-normal hidden focus-visible:outline focus-visible:outline-2 focus-visible:outline-accent';
                    patternNote.tabIndex = -1;
                    patternNote.title = t.ruleBindingPatternHint || 'Profile patterns must be edited in the rule file’s YAML editor.';
                    patternNote.textContent = patternNote.title;

                    // Check binding by parsing __when__ block from rule file.
                    // - __when__.enabled === false → unchecked (explicitly disabled)
                    // - __when__.profile contains current profile → checked
                    // - no __when__ → global rule, checked (assumes already applied)
                    const readBinding = () => {
                        const read = ++bindingReadSeq;
                        const hadRetryFocus = document.activeElement === retryBinding;
                        let focusMoved = false;
                        /** @param {FocusEvent} event */
                        const noteFocus = (event) => {
                            if (event.target !== retryBinding && event.target !== document.body) focusMoved = true;
                        };
                        const cleanupFocus = () => {
                            document.removeEventListener('focusin', noteFocus);
                            menuFocusCleanups.delete(cleanupFocus);
                        };
                        if (hadRetryFocus) {
                            document.addEventListener('focusin', noteFocus);
                            menuFocusCleanups.add(cleanupFocus);
                        }
                        bindingLoaded = false;
                        checkbox.disabled = true;
                        retryBinding.disabled = true;
                        return invoke(COMMANDS.RULE_READ, { filename: file.filename })
                        .then((content) => {
                            if (read !== bindingReadSeq || bindingWritePending) return;
                            const str = /** @type {string} */ (content || '');
                            const { checked: binding, patterned } = classifyRuleBinding(str, profileStem);
                            patternNote.classList.toggle('hidden', !patterned);
                            checkbox.indeterminate = binding === null;
                            checkbox.title = patterned ? patternNote.title : '';
                            if (patterned) {
                                checkbox.checked = binding === true;
                                retryBinding.classList.add('hidden');
                                return;
                            }
                            savedBinding = binding === true;
                            bindingLoaded = true;
                            if (!bindingChanged) {
                                checkbox.checked = savedBinding;
                                checkbox.disabled = false;
                                retryBinding.classList.add('hidden');
                            }
                        })
                        .catch((error) => {
                            if (read !== bindingReadSeq || bindingWritePending) return;
                            if (request !== subscriptionMenuRequest || mountedMenu !== menu || !menu.isConnected) return;
                            showNotification(String(error), 'error');
                            retryBinding.classList.remove('hidden');
                        })
                        .finally(() => {
                            cleanupFocus();
                            if (read !== bindingReadSeq || bindingWritePending) return;
                            retryBinding.disabled = false;
                            if (!hadRetryFocus || focusMoved || request !== subscriptionMenuRequest || mountedMenu !== menu || !menu.isConnected) return;
                            if (document.activeElement !== retryBinding && document.activeElement !== document.body) return;
                            if (!checkbox.disabled) checkbox.focus();
                            else if (!retryBinding.classList.contains('hidden')) retryBinding.focus();
                            else if (!patternNote.classList.contains('hidden')) patternNote.focus();
                        });
                    };
                    bindingRefreshes.set(file.filename, (unconfirmed = false) => {
                        if (request !== subscriptionMenuRequest || mountedMenu !== menu || !menu.isConnected || bindingWritePending) return;
                        bindingChanged = false;
                        if (unconfirmed) {
                            bindingReadSeq++;
                            bindingLoaded = false;
                            checkbox.disabled = true;
                            retryBinding.disabled = false;
                            retryBinding.classList.remove('hidden');
                            return;
                        }
                        return readBinding();
                    });
                    retryBinding.addEventListener('click', (event) => {
                        event.preventDefault();
                        event.stopPropagation();
                        void readBinding();
                    });
                    void readBinding();

                    checkbox.addEventListener('change', async (ev) => {
                        ev.stopPropagation();
                        if (!bindingLoaded) { checkbox.checked = savedBinding; return; }
                        bindingWritePending = true;
                        bindingReadSeq++;
                        bindingChanged = true;
                        // Remember target state and revert immediately to avoid false state
                        const targetChecked = checkbox.checked;
                        checkbox.checked = savedBinding;

                        // Show spinner while processing
                        const spinner = document.createElement('span');
                        spinner.className = 'inline-flex animate-spin ms-1 text-[var(--text-muted)]'; // inline-flex: a plain inline span does not rotate
                        spinner.innerHTML = '<svg class="w-3 h-3" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round"><path d="M12 2a10 10 0 0 1 10 10"/></svg>'; // nosemgrep: js-innerhtml-assignment — static HTML
                        item.appendChild(spinner);
                        checkbox.disabled = true;
                        let bindingSaved = false;
                        bindingLoaded = false;

                        try {
                            const wrote = await queueRuleWrite(async () => {
                                const currentContent = /** @type {string} */ (await invoke(COMMANDS.RULE_READ, { filename: file.filename }));
                                const { checked: currentBinding, patterned, global } = classifyRuleBinding(currentContent, profileStem);
                                savedBinding = currentBinding === true;
                                bindingLoaded = currentBinding !== null && !patterned;
                                const profiles = await invoke(COMMANDS.LIST_CONFIGS);
                                if (!Array.isArray(profiles)) throw new Error('Could not list profiles. Reopen the menu and retry.');
                                if (!profiles.some((profile) => profile.name === name)) return false;
                                let allProfileStems = null;
                                if (!targetChecked && global) {
                                    allProfileStems = profiles.map((c) => c.name.replace(/\.(yaml|yml)$/i, ''));
                                }
                                const newContent = setRuleBinding(currentContent, profileStem, targetChecked, allProfileStems);
                                if (newContent === currentContent) {
                                    checkbox.checked = savedBinding;
                                    bindingChanged = false;
                                    return false;
                                }
                                await invoke(COMMANDS.RULE_UPDATE, { filename: file.filename, content: newContent, expectedContent: currentContent });
                                return true;
                            });
                            if (!wrote) {
                                bindingWritePending = false;
                                await bindingRefreshes.get(file.filename)?.();
                                return;
                            }
                            bindingSaved = true;
                            savedBinding = targetChecked;
                            checkbox.checked = targetChecked;
                            void bindingRefreshes.get(file.filename)?.();
                            rulesLogger.info(`[rule-toggle] RULE_UPDATE done, calling prism.rebuild() ...`);
                            // Use rebuild instead of apply to ensure a clean base config.
                            // A plain apply() reads the existing run_config.yaml (which may
                            // contain rules from previously-enabled patches) and only appends
                            // new rules — it never removes stale ones. rebuild() resets the
                            // base to the original subscription profile first, so skipped/
                            // disabled patches produce no residual rules.
                            /** @type {any} */
                            const rebuildResult = await prism.rebuildWithOverrides();
                            // The checkbox reflects the saved binding even if reload fails.
                            if (rebuildResult?.core_reload_confirmed === true && rebuildResult.runtime_restore_success === false) {
                                showNotification(t.rulesLoadedDnsRestoreFailed || 'Rules are running, but DNS restoration failed. Check DNS settings and retry.', 'warning');
                                return;
                            }
                            if (rebuildResult?.hot_reload_uncertain === true) {
                                showNotification(t.connRuleActivationUnconfirmed || 'Rule saved. Could not confirm this rule in the active configuration.', 'warning');
                                return;
                            }
                            if (rebuildResult?.hot_reload_success === false) {
                                // The rule file is saved and the config rebuilt, but the
                                // core refused the reload: it is not running yet.
                                rulesLogger.warn(`[rule-toggle] prism.rebuild(): the core rejected the reload`, rebuildResult);
                                showNotification(t.requireRestart || 'Changes saved. Restart the core to take effect.', 'warning');
                                return;
                            }
                            rulesLogger.info(`[rule-toggle] prism.rebuild() OK`, rebuildResult);
                            showNotification(
                                targetChecked
                                    ? `${t.ruleLibraryApplied || 'Applied'}: ${file.filename}`
                                    : `${t.ruleLibraryRemoved || 'Removed'}: ${file.filename}`,
                                'success',
                            );
                        } catch (err) {
                            rulesLogger.error(`[rule-toggle] FAILED`, err);
                            checkbox.checked = savedBinding;
                            if (!bindingLoaded) {
                                bindingChanged = false;
                                retryBinding.classList.remove('hidden');
                            }
                            showNotification(bindingSaved
                                ? `${t.requireRestart || 'Changes saved. Restart the core to take effect.'}\n${String(err)}`
                                : String(err), bindingSaved ? 'warning' : 'error');
                            if (!bindingSaved) {
                                bindingWritePending = false;
                                bindingChanged = false;
                                await bindingRefreshes.get(file.filename)?.(!bindingLoaded);
                            }
                        } finally {
                            bindingWritePending = false;
                            if (bindingSaved) await bindingRefreshes.get(file.filename)?.();
                            checkbox.disabled = !bindingLoaded;
                            spinner.remove();
                        }
                    });

                    const label = document.createElement('span');
                    label.className = 'truncate';
                    label.textContent = file.filename.replace(/\.yaml\.prism\.yaml$/i, '').replace(/\.(yaml|yml)$/i, '');
                    retryBinding.setAttribute('aria-label', `${t.retry || 'Retry'}: ${label.textContent}`);

                    const count = document.createElement('span');
                    count.className = 'ms-auto text-2xs text-[var(--text-tertiary)] shrink-0';
                    count.textContent = String(file.rule_count || 0);

                    bindingLabel.appendChild(checkbox);
                    bindingLabel.appendChild(label);
                    item.appendChild(bindingLabel);
                    item.appendChild(count);
                    item.appendChild(patternNote);
                    item.appendChild(retryBinding);
                    return item;
                };

                // Render groups
                for (const [groupName, groupFiles] of grouped) {
                    const groupHeader = document.createElement('div');
                    groupHeader.className = 'flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium text-[var(--text-muted)] font-bold';
                    // eslint-disable-next-line no-unsanitized/property -- values escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
                    groupHeader.innerHTML = `<svg class="w-3 h-3 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"/></svg>${escapeHtml(groupName)}`;
                    menuScroll.appendChild(groupHeader);

                    for (const f of groupFiles) {
                        menuScroll.appendChild(createRuleItem(f));
                    }
                }

                // Render ungrouped files
                if (ungrouped.length > 0 && grouped.size > 0) {
                    const sep = document.createElement('div');
                    sep.className = 'my-1 border-t border-[var(--zephyr-border-subtle)]';
                    menuScroll.appendChild(sep);
                }
                for (const f of ungrouped) {
                    menuScroll.appendChild(createRuleItem(f));
                }
            }
        } catch {
            // Silently skip rule list on error
        } finally {
            dispose();
        }

        if (!ownsRequest() || focusMoved) return;
        if (keyboardAnchor && document.activeElement !== keyboardAnchor
            && !(document.activeElement === document.body && !keyboardAnchor.isConnected)) return;
        const positionAnchor = keyboardAnchor ? resolveFocusTarget() : !origin?.isConnected ? currentCard() : null;
        if (positionAnchor) {
            const scale = parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--ui-scale')) || 1;
            const rect = positionAnchor.getBoundingClientRect();
            const start = getDirection() === 'rtl' ? window.innerWidth - rect.right : rect.left;
            menu.style.insetInlineStart = `${start / scale}px`;
            menu.style.top = `${rect.bottom / scale}px`;
        }
        document.body.appendChild(menu);
        mountedMenu = menu;
        mountedMenuProfile = name;
        menuRemovalObserver = new MutationObserver(() => {
            if (mountedMenu === menu && !menu.isConnected) cleanupMountedMenu();
        });
        menuRemovalObserver.observe(document.body, { childList: true });
        attachContextMenuCloseHandlers(menu, keyboardAnchor ? resolveFocusTarget : null);
        if (keyboardAnchor && (document.activeElement === keyboardAnchor
            || (!keyboardAnchor.isConnected && document.activeElement === document.body))) editItem.focus();
    };

    // ---- Config management (renderConfigs) ----
    /** @type {number} Render revision — incremented to invalidate stale in-flight renders */
    let _renderRev = 0;
    const evidence = profileEvidence();

    /** @type {Promise<void>} Order saves run one after another (Alt+arrow repeats). */
    let _orderSaveQueue = Promise.resolve();
    /**
     * A card is held for a drag. A redraw now would replace the card the drag
     * moves and later drop it beside its own replacement, so redraws wait
     * (`_renderAfterDrag`: null, or whether the waiting one reads afresh).
     */
    let _dragging = false;
    /** @type {boolean | null} */
    let _renderAfterDrag = null;

    function endCardDrag() {
        _dragging = false;
        const forceFresh = _renderAfterDrag;
        _renderAfterDrag = null;
        // A drop animation can finish after the page was torn down.
        if (forceFresh !== null && !disposed) void renderConfigs(forceFresh);
    }

    /** Revision of the newest queued order: only its failure resets the list. */
    let _orderSaveRev = 0;
    /** @type {string[]|null} The newest order still waiting to be saved: list refreshes show it. */
    let _pendingOrder = null;
    /** Card orders saved so far, and the last one: a redraw reading meanwhile shows it. */
    let _orderSaves = 0;
    /** @type {string[]|null} */
    let _lastSavedOrder = null;

    /**
     * Queue a save of the card order. The order is taken when the user moves a
     * card, so a list refresh while the save waits cannot replace it; saves run
     * one after another, so a burst of moves ends with the latest order.
     */
    function saveOrderFromDom() {
        if (!configsList) return Promise.resolve();
        const cards = /** @type {HTMLElement[]} */ ([...configsList.querySelectorAll('[data-config-name]')]);
        const order = cards.map(c => c.dataset.configName).filter((/** @type {string|undefined} */ n) => n !== undefined);
        const revision = ++_orderSaveRev;
        _pendingOrder = /** @type {string[]} */ (order);
        const run = _orderSaveQueue.then(() => persistOrder(/** @type {string[]} */ (order), revision));
        _orderSaveQueue = run.catch(() => {});
        return run;
    }

    /**
     * Persist a card order. If saving fails and no newer move is queued, re-render
     * from settings; a newer move keeps the list as the user left it and saves it next.
     * @param {string[]} newOrder
     * @param {number} revision
     */
    async function persistOrder(newOrder, revision) {
        try {
            // A full settings save: in the switches' write queue, so this snapshot
            // can't write back an auto-switch value saved between its read and save.
            await queueSmartConfigWrite(async () => {
                const s = await invoke(COMMANDS.GET_SETTINGS);
                s.config_order = newOrder;
                await invoke(COMMANDS.SAVE_SETTINGS, { settings: s });
            });
            invalidateSettingsCache();
            _lastSavedOrder = newOrder;
            _orderSaves++;
            if (revision === _orderSaveRev) _pendingOrder = null;
        } catch (err) {
            showNotification(String(err), 'error');
            if (revision === _orderSaveRev) {
                _pendingOrder = null;
                await renderConfigs(true);
            }
        }
    }

    /**
     * Keyboard reorder: move a card one place up or down, keep focus on it, save.
     * @param {HTMLElement} card
     * @param {-1 | 1} delta
     */
    async function moveCardBy(card, delta) {
        if (!configsList) return;
        const cards = /** @type {HTMLElement[]} */ ([...configsList.querySelectorAll('[data-config-name]')]);
        const from = cards.indexOf(card);
        const to = from + delta;
        if (from < 0 || to < 0 || to >= cards.length) return;
        if (delta < 0) configsList.insertBefore(card, cards[to]);
        else configsList.insertBefore(card, cards[to].nextSibling);
        card.focus();
        announceMove(to + 1);
        await saveOrderFromDom();
    }

    /** @param {number} pos 1-based */
    function announceMove(pos) {
        let live = document.getElementById('sub-order-live');
        if (!live) {
            live = document.createElement('div');
            live.id = 'sub-order-live';
            live.className = 'sr-only';
            live.setAttribute('aria-live', 'polite');
            document.body.appendChild(live);
        }
        live.textContent = tr('subMoved', { pos: String(pos) });
    }

    /**
     * The card and the control on it that has focus, if focus is in the list.
     * @returns {{ name: string, renamed: () => string, control: string | null } | null} `control` is
     *   the focused button's `data-card-action`, or null for the card itself.
     *   Not its position: a redraw can add or drop the Update button.
     */
    function focusedCardControl() {
        // A keyboard menu still loading follows its anchor across the redraw
        // itself (it opens on, and returns focus to, the replacement card).
        if (disposePendingMenu) return null;
        const active = document.activeElement;
        if (!configsList || !(active instanceof HTMLElement) || !configsList.contains(active)) return null;
        const card = /** @type {HTMLElement | null} */ (active.closest('[data-config-name]'));
        const name = card?.dataset.configName;
        if (!card || name === undefined) return null;
        // The card still drawn under a name just renamed (Edit refocuses it,
        // then redraws) comes back under the new one.
        return { name, renamed: followProfileName(name, RENAME_FOCUS_FOLLOW_MS), control: active === card ? null : (active.dataset.cardAction ?? null) };
    }

    /**
     * Put focus back on the redrawn card's same control, unless focus has
     * since gone somewhere else than the page itself. A control the redrawn
     * card no longer has, or can no longer take (Delete on the profile now in
     * use), leaves focus on the card.
     * @param {{ name: string, renamed: () => string, control: string | null } | null} focused
     */
    function restoreCardControlFocus(focused) {
        if (!focused || !configsList) return;
        if (document.activeElement && document.activeElement !== document.body) return;
        /** @param {string} name */
        const cardNamed = (name) => /** @type {HTMLElement | null} */ (configsList.querySelector(`[data-config-name="${CSS.escape(name)}"]`));
        const card = cardNamed(focused.renamed()) ?? cardNamed(focused.name);
        if (!card) return;
        /** @type {HTMLButtonElement | null} */
        const control = focused.control === null ? null
            : card.querySelector(`button[data-card-action="${CSS.escape(focused.control)}"]`);
        // A background redraw after a click must not paint a keyboard focus ring.
        focusRespectingModality(control && !control.disabled ? control : card, { preventScroll: true });
    }

    /**
     * Render the subscription list. Callers fire this and forget it, so it
     * never rejects: any load or render failure is logged here.
     * @param {boolean} [forceFresh]
     * @returns {Promise<void>}
     */
    function renderConfigs(forceFresh = false) {
        return renderConfigsUnguarded(forceFresh).catch((err) => {
            rulesLogger.warn('[settings] renderConfigs failed', err);
        });
    }

    async function renderConfigsUnguarded(/** @type {boolean} */ forceFresh) {
        if (!configsList || disposed) return;

        const rev = ++_renderRev;
        // A move saved while this reads clears the pending order, and the
        // settings read here may predate the save: that order is used then.
        const orderSavesAtStart = _orderSaves;

        /** @type {any} */
        const cfgSettings = forceFresh
            ? await invoke(COMMANDS.GET_SETTINGS)
            : await getSettingsCached();
        /** @type {any[]} */
        const configs = forceFresh
            ? await invoke(COMMANDS.LIST_CONFIGS)
            : await getConfigsCached();

        // A newer render or destroy() has superseded this call — bail out.
        if (rev !== _renderRev) return;
        if (_dragging) {
            _renderAfterDrag = Boolean(_renderAfterDrag) || forceFresh;
            return;
        }
        renderedConfigs = configs;
        if (pendingMenuProfile !== null && !configs.some((config) => config.name === pendingMenuProfile)) {
            subscriptionMenuRequest++;
            disposePendingMenu?.();
        }
        if (mountedMenuProfile !== null && !configs.some((config) => config.name === mountedMenuProfile)) {
            subscriptionMenuRequest++;
            mountedMenu?.remove();
            cleanupMountedMenu();
        }

        const currentConfig = currentProfile(cfgSettings, 'config.yaml');
        // The last selection stays marked even when no profile is running.
        const stopped = inactiveKernelRun(appStore.get('kernelInfo')) === null;
        const customArgs = cfgSettings.custom_args || [];
        // A move still being saved wins over the order on disk.
        const configOrder = _pendingOrder || (_orderSaves === orderSavesAtStart ? null : _lastSavedOrder) || cfgSettings.config_order || [];
        /** @type {any} */
        const t = /** @type {any} */ (translations)[appStore.get('currentLang')];

        // Sort configs by saved order; new configs appear at the end
        const sortedConfigs = [...configs].sort((a, b) => {
            const idxA = configOrder.indexOf(a.name);
            const idxB = configOrder.indexOf(b.name);
            if (idxA === -1 && idxB === -1) return 0;
            if (idxA === -1) return 1;
            if (idxB === -1) return -1;
            return idxA - idxB;
        });

        // Redraws also come from the background (a scheduled update): keep a
        // keyboard user's place on the card or button they were on.
        const focusedBefore = focusedCardControl();
        // An Add still downloading keeps its placeholder below the cards.
        const pendingAdds = [...configsList.querySelectorAll(':scope > .sub-card-pending')];
        evidence.reset();
        configsList.replaceChildren();

        // Mouse-based drag reorder (HTML5 DnD unreliable in Tauri WebView)
        // Keyboard: focus a card, Alt+↑/↓ moves it (see the card's keydown handler).
        // Bind document-level listeners only once
        if (!(/** @type {HTMLElement & {_dragBound?: boolean}} */ (configsList))._dragBound) {
            /** @type {HTMLElement & {_dragBound?: boolean}} */ (configsList)._dragBound = true;
            /** @type {any} */
            let dragState = null;
            const { signal } = dragListeners;

            // Pointer events, so a pen or a touchscreen drags the same way a
            // mouse does; a pointer the system takes back (pointercancel) or
            // whose capture is lost drops the drag like a lost button release.
            configsList.addEventListener('pointerdown', (e) => {
                if (!(e.target instanceof Element)) return;
                // Drag starts from the handle only, so a click on the card still just switches to it.
                if (!e.target.closest('.sub-drag-handle')) return;
                const card = /** @type {HTMLElement} */ (e.target.closest('[data-config-name]'));
                if (!card || e.button !== 0) return;
                // A second finger on another handle is not a new drag.
                if (dragState) return;
                // A drop still settling owns the list: a second drag now would
                // be redrawn away under the hand and dropped as a duplicate.
                if (_dragging) return;
                e.preventDefault();
                dragState = { el: card, name: card.dataset.configName, startY: e.clientY, moved: false, pointerId: e.pointerId };
                _dragging = true;
            }, { signal });

            /**
             * Drop a drag that lost its release (the button was released in
             * another window, or the window lost focus mid-drag): the card goes
             * back where it was and waiting redraws run.
             */
            const cancelCardDrag = () => {
                if (!dragState) return;
                const { el, clone, pointerId } = dragState;
                dragState = null;
                try {
                    if (configsList.hasPointerCapture?.(pointerId)) configsList.releasePointerCapture(pointerId);
                } catch {
                    // Capture already gone with the pointer.
                }
                clone?.remove();
                el.style.opacity = '';
                el.style.pointerEvents = '';
                configsList.querySelectorAll('[data-config-name]').forEach((/** @type {Element} */ c) => {
                    const card = /** @type {HTMLElement} */ (c);
                    card.style.transform = '';
                    card.style.transition = '';
                });
                endCardDrag();
            };
            cancelActiveDrag = cancelCardDrag;
            window.addEventListener('blur', cancelCardDrag, { signal });
            /** @param {PointerEvent} e */
            const cancelOwnPointer = (e) => {
                if (!dragState) return;
                if (dragState.pointerId === e.pointerId) cancelCardDrag();
            };
            document.addEventListener('pointercancel', cancelOwnPointer, { capture: true, signal });
            // A press that leaves the window before it moved far enough to
            // take the pointer: its release out there never reaches this page.
            document.addEventListener('pointerout', (e) => {
                if (!dragState || dragState.moved || e.relatedTarget !== null) return;
                cancelOwnPointer(e);
            }, { capture: true, signal });
            // Only the list's own capture: a touch or pen press is captured
            // by the handle implicitly, and the list taking it over on the
            // first move takes it from the handle, which is no cancel.
            document.addEventListener('lostpointercapture', (e) => {
                if (e.target === configsList) cancelOwnPointer(e);
            }, { capture: true, signal });

            // iOS-style live reorder: cards slide to make room
            const gap = 12;

            document.addEventListener('pointermove', (e) => {
                // No drag in progress: an event without a pointerId must not
                // match the null state (undefined === undefined).
                if (!dragState) return;
                if (dragState.pointerId !== e.pointerId) return;
                // No button held: its release happened where this page could not see it.
                if ((e.buttons & 1) === 0) {
                    cancelCardDrag();
                    return;
                }
                if (!dragState.moved && Math.abs(e.clientY - dragState.startY) < 5) return;

                // First move - create floating clone and placeholder
                if (!dragState.moved) {
                    dragState.moved = true;
                    // Keep receiving this pointer when it is released outside
                    // the window, so the drop or its cancel always arrives.
                    // Taken only once it moves: a plain click on the handle
                    // still reaches the card.
                    try {
                        configsList.setPointerCapture?.(e.pointerId);
                    } catch {
                        // Pointer already gone: pointercancel / blur clean up.
                    }
                    const rect = dragState.el.getBoundingClientRect();
                    dragState.elHeight = rect.height;
                    dragState.el.style.opacity = '0';
                    dragState.el.style.pointerEvents = 'none';

                    // Create floating clone that follows mouse exactly
                    const clone = dragState.el.cloneNode(true);
                    clone.style.cssText = `
                        position: fixed;
                        left: ${rect.left}px;
                        top: ${rect.top}px;
                        width: ${rect.width}px;
                        pointer-events: none;
                        z-index: 1000;
                        opacity: 0.95;
                        transform: scale(1.05);
                        box-shadow: 0 20px 40px rgba(0,0,0,0.3), 0 0 0 1px rgba(124,139,160,0.2);
                        transition: transform 0.1s ease;
                    `;
                    document.body.appendChild(clone);
                    dragState.clone = clone;
                    dragState.offsetY = e.clientY - rect.top;
                    dragState.currentIndex = [...configsList.children].indexOf(dragState.el);
                }

                // Move clone with mouse (no spring - direct follow for responsiveness)
                const cloneY = e.clientY - dragState.offsetY;
                dragState.clone.style.top = cloneY + 'px';

                // Calculate which position we're hovering over
                const cards = /** @type {HTMLElement[]} */ ([...configsList.querySelectorAll('[data-config-name]')]);
                const listRect = configsList.getBoundingClientRect();
                const relativeY = e.clientY - listRect.top + configsList.scrollTop;

                let newIndex = 0;
                for (let i = 0; i < cards.length; i++) {
                    const card = cards[i];
                    if (card === dragState.el) continue;
                    const cardRect = card.getBoundingClientRect();
                    const cardMid = cardRect.top + cardRect.height / 2 - listRect.top + configsList.scrollTop;
                    if (relativeY > cardMid) {
                        newIndex = i + (cards.indexOf(card) < dragState.currentIndex ? 1 : 0);
                    }
                }
                dragState.targetIndex = newIndex;

                // Animate all cards to their new positions
                cards.forEach((card, i) => {
                    if (card === dragState.el) return;

                    // Calculate visual offset based on placeholder position
                    let offset = 0;
                    if (dragState.currentIndex < i && i <= newIndex) {
                        // Card is above placeholder, needs to slide up
                        offset = -(dragState.elHeight + gap);
                    } else if (newIndex <= i && i < dragState.currentIndex) {
                        // Card is below placeholder, needs to slide down
                        offset = dragState.elHeight + gap;
                    }

                    card.style.transform = `translateY(${offset}px)`;
                    card.style.transition = 'transform 0.2s cubic-bezier(0.2, 0, 0.2, 1)';
                });

                dragState.targetIndex = newIndex;
            }, { signal });

            document.addEventListener('pointerup', async (e) => {
                if (!dragState) return;
                if (dragState.pointerId !== e.pointerId) return;
                const { el, moved, clone, targetIndex, currentIndex } = dragState;
                dragState = null;

                if (!moved) {
                    // Just a click, restore and exit
                    el.style.opacity = '';
                    el.style.pointerEvents = '';
                    endCardDrag();
                    return;
                }

                e.stopImmediatePropagation();

                if (clone) {
                    const cards = /** @type {HTMLElement[]} */ ([...configsList.querySelectorAll('[data-config-name]')]);
                    const targetCard = cards[targetIndex];

                    if (targetCard && targetCard !== el) {
                        // 1. First, clear all transforms so cards are at their natural positions
                        //    (clone still covers the visual gap)
                        cards.forEach(c => {
                            c.style.transition = 'none';
                            c.style.transform = '';
                        });

                        // 2. Now move DOM (cards are at natural positions)
                        const insertBeforeEl = targetIndex > currentIndex
                            ? targetCard.nextSibling
                            : targetCard;
                        if (insertBeforeEl) {
                            configsList.insertBefore(el, insertBeforeEl);
                        } else {
                            configsList.appendChild(el);
                        }

                        // 3. Animate clone to el's new natural position
                        const elFinalRect = el.getBoundingClientRect();
                        const cloneRect = clone.getBoundingClientRect();
                        const deltaY = elFinalRect.top - cloneRect.top;

                        const animation = clone.animate([
                            { transform: 'translateY(0) scale(1.05)', opacity: 0.95 },
                            { transform: `translateY(${deltaY}px) scale(1)`, opacity: 1 }
                        ], {
                            duration: dropMotionMs(150),
                            easing: 'cubic-bezier(0.25, 0.1, 0.25, 1)',
                            fill: 'forwards'
                        });

                        dropSettling = { clone, animation };
                        // A cancelled animation (the clone left the page) still hands the card back.
                        animation.oncancel = animation.onfinish = async () => {
                            if (dropSettling?.clone === clone) dropSettling = null;
                            // 4. Clone arrived at el's position — instant handoff
                            el.style.opacity = '';
                            el.style.pointerEvents = '';
                            clone.remove();

                            // 5. Save order (with error handling). The order is
                            // taken now, so a waiting redraw already shows it.
                            const saved = saveOrderFromDom();
                            endCardDrag();
                            await saved;
                        };
                    } else {
                        // No valid target - snap back
                        const startRect = el.getBoundingClientRect();
                        const cloneRect = clone.getBoundingClientRect();
                        const deltaY = startRect.top - cloneRect.top;

                        const snapBack = clone.animate([
                            { transform: 'translateY(0) scale(1.05)' },
                            { transform: `translateY(${deltaY}px) scale(1)` }
                        ], {
                            duration: dropMotionMs(200),
                            easing: 'cubic-bezier(0.2, 0, 0.2, 1)'
                        });
                        dropSettling = { clone, animation: snapBack };
                        snapBack.oncancel = snapBack.onfinish = () => {
                            if (dropSettling?.clone === clone) dropSettling = null;
                            clone.remove();
                            el.style.opacity = '';
                            el.style.pointerEvents = '';
                            cards.forEach(c => {
                                c.style.transform = '';
                                c.style.transition = '';
                            });
                            endCardDrag();
                        };
                    }
                } else {
                    endCardDrag();
                }
            }, { capture: true, signal });
        }

        sortedConfigs.forEach((/** @type {any} */ configInfo) => {
            const name = configInfo.name;
            const isCurrent = name === currentConfig;

            const item = document.createElement('div');
            item.className = `glass-card flex flex-col p-4 transition-all group cursor-pointer relative ${isCurrent ? 'ring-1 ring-accent/50 shadow-[0_0_20px_rgba(var(--accent-rgb),0.2)]' : 'hover:shadow-lg'}`;
            item.dataset.configName = name;
            item.tabIndex = 0;

            const row = document.createElement('div');
            row.className = "flex items-center justify-between gap-3";

            // Long names end in an ellipsis; the dot, the in-use tag and the actions never shrink.
            const left = document.createElement('div');
            left.className = 'flex flex-1 min-w-0 items-center gap-3 pointer-events-none';

            const dot = document.createElement('div');
            dot.className = `w-2 h-2 shrink-0 rounded-full ${isCurrent ? 'bg-accent shadow-[0_0_8px_var(--accent-glow)]' : 'bg-[var(--text-tertiary)]'}`;

            const label = document.createElement('span');
            label.className = `sub-card-name min-w-0 truncate transition-colors ${isCurrent ? 'font-bold text-[var(--text-primary)]' : 'text-[var(--text-secondary)]'}`;
            const displayName = name.replace(/\.(yaml|yml)$/i, '');
            label.textContent = displayName;
            // The card shows the full name on hover (the label sits under pointer-events-none).
            item.title = displayName;

            const handle = document.createElement('span');
            handle.className = 'sub-drag-handle shrink-0';
            // eslint-disable-next-line no-unsanitized/property -- static SVG constant
            handle.innerHTML = GRIP_ICON; // nosemgrep: js-innerhtml-assignment — static markup
            handle.title = t.subDragHandle || 'Drag to reorder (Alt+↑/↓)';
            handle.setAttribute('aria-hidden', 'true');
            handle.addEventListener('click', (e) => e.stopPropagation());

            left.appendChild(handle);
            left.appendChild(dot);
            left.appendChild(label);
            if (isCurrent) {
                const inUse = document.createElement('span');
                inUse.className = 'sub-in-use shrink-0';
                inUse.textContent = t.subInUse || 'In use';
                left.appendChild(inUse);
            }

            const actions = document.createElement('div');
            // Edit / update / delete always visible at full strength (they used to sit at 40%
            // and read as disabled; edit was only reachable through the context menu).
            actions.className = 'sub-actions flex shrink-0 items-center gap-1';

            const editBtn = document.createElement('button');
            editBtn.type = 'button';
            editBtn.className = 'sub-action-btn';
            editBtn.dataset.cardAction = 'edit';
            // eslint-disable-next-line no-unsanitized/property -- static SVG constant
            editBtn.innerHTML = EDIT_ICON; // nosemgrep: js-innerhtml-assignment — static markup
            editBtn.title = t.editSubscription || 'Edit';
            editBtn.setAttribute('aria-label', `${t.editSubscription || 'Edit'}: ${displayName}`);
            editBtn.onclick = (e) => {
                e.stopPropagation();
                void showEditPanel({ name, url_display: configInfo.url_display, last_updated: configInfo.last_updated, auto_update_interval: configInfo.auto_update_interval, user_agent: configInfo.user_agent, allow_private_network: configInfo.allow_private_network, fetch_as: configInfo.fetch_as });
            };
            // Local files get the pencil too (rename, or attach a link); the context menu already offered it.
            actions.appendChild(editBtn);

            // Delete button (disabled on the subscription in use)
            const delBtn = document.createElement('button');
            delBtn.type = 'button';
            delBtn.className = 'sub-action-btn is-danger';
            delBtn.dataset.cardAction = 'delete';
            // eslint-disable-next-line no-unsanitized/property -- static SVG constant
            delBtn.innerHTML = SVG_ICONS.trash; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
            delBtn.title = isCurrent ? (t.cannotDeleteActive || 'Cannot delete the active configuration') : t.delete;
            delBtn.setAttribute('aria-label', `${t.delete || 'Delete'}: ${displayName}`);
            if (isCurrent) delBtn.disabled = true;
            delBtn.onclick = async (e) => {
                e.stopPropagation();
                e.preventDefault();

                if (isCurrent) return;
                // A download still running (or a link change queued after it)
                // would write the subscription back after the delete.
                const busy = () => _subUpdating.has(name) || _subFollowUp.has(name);
                const refuseBusy = () => showNotification(t.subDeleteWhileUpdating || 'Wait for the update to finish before deleting.', 'info');
                if (busy()) { refuseBusy(); return; }

                // Where Delete was opened from, read before the dialog takes focus.
                const opener = openerCardControl();
                const confirmed = await showConfirmModal(
                    tr('deleteSubscriptionTitle', { name: displayName }),
                    t.deleteSubscriptionDesc || 'The subscription file and its settings are removed.',
                    { danger: true, confirmText: t.delete || 'Delete' }
                );
                if (!confirmed || busy()) {
                    // A scheduled redraw may have replaced this card meanwhile.
                    const dialog = document.getElementById('modal-bg');
                    if (dialog) refocusRedrawnOpener(opener, dialog);
                    if (confirmed) refuseBusy();
                    return;
                }

                // Busy while it deletes: an update started meanwhile could read
                // the link first and write the file back afterwards.
                _subUpdating.add(name);
                let deleted = false;
                try {
                    await invoke(COMMANDS.DELETE_CONFIG, { name });
                    deleted = true;
                    _subUpdateErrors.delete(name);
                    // A later profile of the same name is a different file.
                    noteKnownSelection(name, {});
                    invalidateConfigsCache();
                    showNotification(t.notifDeleteSuccess, 'success');
                } catch (err) {
                    const error = /** @type {Error} */ (err instanceof Error ? err : new Error(String(err)));
                    showNotification(`${t.notifDeleteFailed}: ${error}`, 'error');
                } finally {
                    if (deleted) {
                        _subUpdating.delete(name);
                        // A link saved meanwhile queued a download for it:
                        // nothing runs that queue now, and a later
                        // subscription with the same name must not inherit it.
                        _subFollowUp.delete(name);
                    } else {
                        // Still there: a link saved meanwhile downloads now.
                        finishSubUpdate(name);
                    }
                    const redrawn = renderConfigs();
                    if (!deleted) {
                        // A scheduled redraw may have replaced this card
                        // while the dialog was open: focus goes back to it.
                        void redrawn.then(() => {
                            const dialog = document.getElementById('modal-bg');
                            // Shown again: a newer confirmation (another
                            // card's Delete, opened while this delete ran)
                            // keeps its focus.
                            if (dialog?.classList.contains('hidden')) refocusRedrawnOpener(opener, dialog);
                        });
                    }
                }
            };

            // Update button (only if has URL)
            if (configInfo.url_display) {
                const updateBtn = document.createElement('button');
                updateBtn.type = 'button';
                updateBtn.className = 'sub-action-btn';
                updateBtn.dataset.cardAction = 'update';
                // eslint-disable-next-line no-unsanitized/property -- static SVG constant
                updateBtn.innerHTML = SVG_ICONS.refresh; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
                updateBtn.title = t.update;
                updateBtn.setAttribute('aria-label', `${t?.update || 'Update'}: ${displayName}`);
                // Spin the icon only: the button's hover background stays put.
                const icon = updateBtn.querySelector('svg');
                if (_subUpdating.has(configInfo.name)) {
                    icon?.classList.add('animate-spin');
                    updateBtn.setAttribute('aria-busy', 'true');
                }
                updateBtn.onclick = async (e) => {
                    e.stopPropagation();
                    // A second click while this one is running would download twice,
                    // also from a card rendered again meanwhile.
                    if (_subUpdating.has(configInfo.name)) {
                        notifyAlreadyUpdating();
                        return;
                    }
                    _subUpdating.add(configInfo.name);
                    icon?.classList.add('animate-spin');
                    updateBtn.setAttribute('aria-busy', 'true');
                    try {
                        // Prefer per-subscription UA, fall back to global fake-client UA
                        await downloadSubscription(configInfo.name, configInfo.user_agent || '');
                        _subUpdateErrors.delete(configInfo.name);
                        showNotification(t.notifSubUpdateSuccess || t.notifSubSuccess, 'success');
                    } catch (err) {
                        const error = /** @type {Error} */ (err instanceof Error ? err : new Error(String(err)));
                        // Same card status as a failed "Update all".
                        setSubUpdateError(configInfo.name, error.message || String(err));
                        showNotification(`${t.notifSubFailed}: ${error}`, 'error');
                    } finally {
                        finishSubUpdate(configInfo.name);
                        icon?.classList.remove('animate-spin');
                        updateBtn.removeAttribute('aria-busy');
                    }
                    void renderConfigs();
                };
                actions.appendChild(updateBtn);
            }

            actions.appendChild(delBtn);

            const switchConfig = async () => {
                if (isCurrent || appStore.get('isNetworkUpdating')) return;
                if (configInfo.metadata_unavailable) {
                    showNotification(t.subMetadataUnavailable, 'error');
                    return;
                }

                appStore.set('isNetworkUpdating', true);
                item.classList.add('opacity-50', 'pointer-events-none');

                try {
                    const result = await switchToConfig(name, customArgs);
                    // 只在没有回退时显示成功通知（回退时已显示警告）
                    if (!result.fallbackOccurred) {
                        showNotification(t.configSuccess, 'success');
                    }
                    await renderConfigs();
                } catch (err) {
                    const error = /** @type {Error} */ (err instanceof Error ? err : new Error(String(err)));
                    showNotification(error.toString(), 'error');
                } finally {
                    appStore.set('isNetworkUpdating', false);
                    item.classList.remove('opacity-50', 'pointer-events-none');
                }
            };

            item.onclick = switchConfig;
            item.setAttribute('aria-keyshortcuts', 'Alt+ArrowUp Alt+ArrowDown');
            item.addEventListener('keydown', (e) => {
                if (e.target !== item) return;
                if ((e.key === 'Enter' || e.key === ' ') && !e.altKey) {
                    e.preventDefault();
                    void switchConfig();
                    return;
                }
                if (e.altKey && (e.key === 'ArrowUp' || e.key === 'ArrowDown')) {
                    e.preventDefault();
                    void moveCardBy(item, e.key === 'ArrowUp' ? -1 : 1);
                }
            });

            // Right-click context menu for rule library integration
            item.addEventListener('contextmenu', (e) => {
                void showSubscriptionContextMenu(e, configInfo);
            });
            item.addEventListener('keydown', (e) => {
                if (e.key !== 'ContextMenu' && !(e.key === 'F10' && e.shiftKey)) return;
                const anchor = document.activeElement;
                if (!(anchor instanceof HTMLElement) || !item.contains(anchor)) return;
                e.preventDefault();
                e.stopPropagation();
                void showSubscriptionContextMenu(new MouseEvent('contextmenu', { cancelable: true }), configInfo, anchor);
            });

            row.appendChild(left);
            row.appendChild(actions);
            item.appendChild(row);

            if (configInfo.metadata_unavailable) {
                const warning = document.createElement('p');
                warning.className = 'sub-metadata-warning mt-2 text-xs text-amber-500';
                warning.textContent = t.subMetadataUnavailable;
                item.appendChild(warning);
            } else if (configInfo.url_display && configInfo.graft) {
                const report = subscriptionReport(configInfo.graft);
                if (report) item.appendChild(report);
            }

            if (!configInfo.metadata_unavailable) {
                const editor = isCurrent && !stopped ? null : inactiveKernelEditor(name, configInfo.kernel ?? null, () => {
                    invalidateConfigsCache();
                    void renderConfigs(true);
                });
                evidence.add(item, configInfo, editor);
                if (editor) item.appendChild(editor);
            }

            // SubInfo (Traffic usage)
            if (configInfo.sub_info) {
                const parts = configInfo.sub_info.split(';').map(/** @param {string} s */ (s) => s.trim());
                let upload = 0, download = 0, total = 0;
                parts.forEach(/** @param {string} p */ (p) => {
                    if (p.startsWith('upload=')) upload = parseInt(p.split('=')[1], 10) || 0;
                    if (p.startsWith('download=')) download = parseInt(p.split('=')[1], 10) || 0;
                    if (p.startsWith('total=')) total = parseInt(p.split('=')[1], 10) || 0;
                });

                if (total > 0) {
                    const used = upload + download;
                    const percentage = Math.min(100, Math.max(0, (used / total) * 100));

                    const usageContainer = document.createElement('div');
                    usageContainer.className = 'mt-3 mb-1 w-full';

                    const textRow = document.createElement('div');
                    const labelId = generateDomId('sub-usage-label');
                    textRow.id = labelId;
                    textRow.className = 'flex justify-between gap-3 text-xs font-medium tabular-nums text-[var(--text-muted)] mb-1.5 px-0.5';
                    // eslint-disable-next-line no-unsanitized/property -- values from internal formatFileSize() + i18n keys
                    textRow.innerHTML = '<span>' + formatFileSize(used) + ' ' + (t?.usedSpace || 'used') + '</span><span>' + formatFileSize(total) + ' ' + (t?.totalSpace || 'total') + '</span>'; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above

                    const barBg = document.createElement('div');
                    barBg.className = 'h-1.5 w-full bg-[var(--zephyr-bg-input)] rounded-full overflow-hidden border border-[var(--zephyr-border-subtle)]';

                    const barFill = document.createElement('div');
                    const clampedPercentage = isNaN(percentage) || !isFinite(percentage) ? 0 : Math.max(0, Math.min(100, percentage));
                    let usageTone = 'bg-accent';
                    if (clampedPercentage >= 90) usageTone = 'bg-danger';
                    else if (clampedPercentage >= 75) usageTone = 'bg-warning';
                    barFill.className = `h-full rounded-full transition-[width] duration-[var(--zephyr-time-page)] ${usageTone}`;
                    barFill.style.width = `${clampedPercentage}%`;

                    barBg.setAttribute('role', 'progressbar');
                    barBg.setAttribute('aria-labelledby', labelId);
                    barBg.setAttribute('aria-valuenow', String(Math.round(clampedPercentage)));
                    barBg.setAttribute('aria-valuemin', '0');
                    barBg.setAttribute('aria-valuemax', '100');
                    barBg.appendChild(barFill);
                    usageContainer.appendChild(textRow);
                    usageContainer.appendChild(barBg);
                    item.appendChild(usageContainer);
                }
            }

            // URL and last updated time in same row
            const t3 = (/** @type {Record<string, any>} */ (translations))[appStore.get('currentLang')] || {};
            const lastUpdatedText = formatLastUpdated(configInfo.last_updated, t3);
            const hasUrl = !!configInfo.url_display;
            const hasTime = lastUpdatedText !== (t3.lastUpdatedNever || 'Never');
            const expireTs = parseSubExpire(configInfo.sub_info);
            const hasExpiry = expireTs > 0;

            // A failed update shows even when the subscription has never updated.
            const failure = getSubUpdateError(name, configInfo.last_updated);
            const showTime = hasTime || !!failure;
            if (hasUrl || showTime || hasExpiry) {
                const infoRow = document.createElement('div');
                infoRow.className = 'flex items-center justify-between mt-1 gap-2';

                if (hasUrl) {
                    const urlLabel = document.createElement('div');
                    urlLabel.className = 'text-2xs text-[var(--text-tertiary)] truncate flex-1';
                    urlLabel.textContent = configInfo.url_display;
                    infoRow.appendChild(urlLabel);
                }

                if (showTime || hasExpiry) {
                    const metaEl = document.createElement('div');
                    metaEl.className = 'flex items-center gap-1.5 text-2xs text-[var(--text-tertiary)] shrink-0 ms-auto';
                    if (showTime) {
                        const timeEl = document.createElement('span');
                        if (failure) {
                            // Hover gives the reason, not the last-update time.
                            timeEl.textContent = t3.subUpdateFailedShort || 'Update failed';
                            timeEl.className = 'text-[var(--zephyr-color-danger)]';
                            timeEl.title = failure;
                        } else {
                            paintSubUpdatedAgo(timeEl, configInfo.last_updated, t3);
                        }
                        metaEl.appendChild(timeEl);
                    }
                    if (hasExpiry) {
                        if (showTime) {
                            const sep = document.createElement('span');
                            sep.setAttribute('aria-hidden', 'true');
                            sep.textContent = '·';
                            metaEl.appendChild(sep);
                        }
                        const expEl = document.createElement('span');
                        expEl.className = 'sub-expiry';
                        paintSubExpiry(expEl, expireTs, t3);
                        metaEl.appendChild(expEl);
                    }
                    infoRow.appendChild(metaEl);
                }

                item.appendChild(infoRow);
            } else if (!hasUrl) {
                // Local file: say what it is instead of leaving the card blank.
                const localRow = document.createElement('div');
                localRow.className = 'mt-1 text-2xs text-[var(--text-tertiary)]';
                localRow.textContent = t3.subLocalFile || 'Local file · not auto-updated';
                item.appendChild(localRow);
            }

            configsList.appendChild(item);
        });
        configsList.append(...pendingAdds);
        restoreCardControlFocus(focusedBefore);

        // Sync tray menu after rendering configs
        try {
            const { updateTrayMenu } = await import('../tray.js');
            updateTrayMenu(true).catch(() => {});
        } catch {}
    }

    // Initial render
    void renderConfigs();

    // A change the list must show: redraw now when it is in view. A hidden
    // list skips the redraw and is redrawn when its page is shown again; the
    // in-flight render is dropped either way, since it may have read the
    // state from before the change.
    let _staleWhileHidden = false;
    const listInView = () => Boolean(configsList && !configsList.closest('.hidden'));
    /** @param {boolean} forceFresh */
    function redrawForChange(forceFresh) {
        if (listInView()) {
            void renderConfigs(forceFresh);
            return;
        }
        _renderRev++;
        _staleWhileHidden = true;
    }
    // Pages are shown and hidden by their `hidden` class.
    const listPage = configsList?.closest('[data-page]') ?? configsList?.parentElement ?? null;
    const _pageShownObserver = listPage ? new MutationObserver(() => {
        if (!listInView()) return;
        // Shown again with nothing new: only the relative times moved on.
        if (!_staleWhileHidden) { refreshSubscriptionAges(configsList); return; }
        _staleWhileHidden = false;
        void renderConfigs(true);
    }) : null;
    if (listPage) _pageShownObserver?.observe(listPage, { attributes: true, attributeFilter: ['class'] });

    // "Updated 5 min ago" and "N days left" age while the list is open: bring
    // them up to date in place (no read, no redraw) while it can be seen.
    const _ageTimer = setInterval(() => {
        if (document.hidden || !listInView()) return;
        refreshSubscriptionAges(configsList);
    }, SUB_AGE_REFRESH_MS);
    const _onVisible = () => { if (!document.hidden && listInView()) refreshSubscriptionAges(configsList); };
    document.addEventListener('visibilitychange', _onVisible);

    // A scheduled update changed a card's traffic, expiry and update times.
    const _subscriptionUpdatedUnsub = Bus.on(Events.SUBSCRIPTION_UPDATED, () => {
        redrawForChange(true);
    });

    // Auto-refresh when config changes (e.g. subscription switch from console).
    const _configUpdatedUnsub = Bus.on(Events.CONFIG_UPDATED, () => {
        invalidateSettingsCache();
        invalidateConfigsCache();
        redrawForChange(false);
    });

    // An override can keep the current run unchanged across a default edit.
    let lastDefault = appStore.get('kernelInfo')?.default;
    let lastRun = inactiveKernelRun(appStore.get('kernelInfo'));
    const stopWatchingKernel = appStore.watchEach('kernelInfo', info => {
        const next = info?.default;
        const run = inactiveKernelRun(info);
        const sameRun = run === lastRun || (run && lastRun && covers(run, lastRun) && covers(lastRun, run));
        const defaultChanged = next?.kind && (next.kind !== lastDefault?.kind || next.flavor !== lastDefault?.flavor);
        if (!defaultChanged && sameRun) return;
        lastRun = run;
        if (next?.kind) lastDefault = next;
        evidence.reset();
        configsList?.querySelectorAll('[data-kernel-evidence]').forEach(row => row.remove());
        invalidateSettingsCache();
        invalidateConfigsCache();
        redrawForChange(true);
    });

    // Set module-level reference for use by showEditPanel
    moduleRenderConfigs = renderConfigs;

    return {
        renderConfigs,
        destroy: () => {
            disposed = true;
            _renderRev++; // Invalidate any in-flight render.
            _renderAfterDrag = null;
            subscriptionMenuRequest++;
            disposePendingMenu?.();
            mountedMenu?.remove();
            cleanupMountedMenu();
            _configUpdatedUnsub();
            _subscriptionUpdatedUnsub();
            stopWatchingKernel();
            clearInterval(_ageTimer);
            document.removeEventListener('visibilitychange', _onVisible);
            _pageShownObserver?.disconnect();
            evidence.reset();
            // A card held mid-drag goes back and its floating copy goes away:
            // the listeners that would end the drag are removed next.
            cancelActiveDrag?.();
            // A card dropped just before: its copy lands now, not over the
            // next page (the drop's order is still saved, as the user chose).
            if (dropSettling) {
                const { clone, animation } = dropSettling;
                clone.remove();
                try {
                    animation.finish();
                } catch {
                    // Nothing left to finish.
                }
            }
            dragListeners.abort();
            if (configsList) /** @type {HTMLElement & {_dragBound?: boolean}} */ (configsList)._dragBound = false;
        },
    };
}
