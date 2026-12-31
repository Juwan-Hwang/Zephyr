// @ts-check
/**
 * Settings page module.
 * Extracted from ui.js -- contains the entire settings initialization,
 * theme handling, config/subscription/tunnel management, fake client,
 * UWP exemption, DNS config, and advanced settings navigation.
 *
 * All dependencies are explicitly imported; no reliance on window globals
 * for cross-module state (except where the original code intentionally
 * uses window for Tauri event unlisten handles).
 */

import {
    invoke,
    listen,
    openUrl,
    abortLatencyTests,
    readAutoStartEnabled,
    enableAutoStart,
    disableAutoStart,
    openConfigFolder,
    openPrismFolder,
    attachStartedCore,
    bundledWriteRun,
    ownsWriteRun,
    coreReplacements,
    speedTestReadyGeneration,
} from '../api.js';
import { restartCore, getConfig, resetHostedTun } from '../kernel-client.js';
import { translations, setLanguage } from '../i18n.js';
import { escapeHtml } from '../utils/sanitize.js';
import { debounce } from '../utils/debounce.js';
import { createSerialQueue } from '../utils/sequential.js';
import { settingsLogger } from '../utils/logger.js';
import { showNotification, showConfirmModal } from './notifications.js';
import { applyTheme, DEFAULT_THEME } from './theme.js';
import { appStore } from './state.js';
import { Bus, Events } from './events.js';
import { nextClipboardSeq, getLatestLandedSeq } from './tray.js';
import { pasteWithFeedback } from '../utils/clipboard.js';
import { checkConsoleWidthNotification } from './console-width.js';
import { invalidateSettingsCache } from './cache.js';
import { postRestartRecovery, restartedProfile, withPageBusy } from './lifecycle.js';
import { currentProfile } from './active-profile.js';
import { inSettingsSaveQueue, loadedToggleState, portPatchError, saveSettingChecked, saveSettingsChecked } from './settings-helpers.js';
import { applyCoreToggle, noteCoreToggleApplied, noteCoreToggleUnconfirmed, noteCoreTogglePersisted, coreToggleApplied, pauseCoreToggles, coreToggleMark, coreToggleChangedSince, coreToggleShownBeforeHeld, coreToggleClickedDuringReset } from './settings/core-toggle.js';
import { confirmCoreToggleCurrent } from './settings/core-toggle-runtime.js';
import { initNetworkOptim } from './network-optim.js';
import { noNetworkChangeSince } from './network-change.js';
import {
    DEFAULT_DNS_CONFIG,
    isValidIPv6,
    isValidDns,
    getDnsConfig,
    buildDnsRewritePayload,
    applyDnsRewrite,
    resetDnsDefaults,
    initDnsRewriteToggle,
} from './dns-shared.js';
import { toError } from '../types/guards.js';
import { COMMANDS } from '@zephyr/shared';
import { createFocusTrap } from '../utils/focus-trap.js';

/** Focus trap of each open settings dialog, so a reopen can release the old one. */
const _modalTraps = new WeakMap();
/** Shortest automatic latency-test interval the smart settings accept (seconds). */
const SMART_MIN_TEST_INTERVAL_SECS = 60;
/** Bumped by each click on the smart settings button; only the newest builds its dialog. */
let smartConfigOpenSeq = 0;
/** Remove a still-open dialog by id, releasing its focus trap first. @param {string} id */
function dropOpenModal(id) {
    const el = document.getElementById(id);
    if (!el) return;
    _modalTraps.get(el)?.deactivate();
    el.remove();
}
import { initSettingsNav } from './settings-nav.js';
import { initSysProxyBypassSetting } from './settings/sys-proxy-bypass.js';
import { initWebrtcLeakProtection, resetWebrtcLeakProtection } from './settings/webrtc-protection.js';
import { reapplySysProxyBypass } from './sysproxy.js';
import { createStatusRing } from './status-ring.js';
import * as prism from './prism.js';

// The following modules have not yet been extracted from ui.js.
// We import them from ui.js for now; when they are extracted, these
// imports will be updated to point to their own files.
import { navigateTo } from './navigation.js';
import { initCustomDropdown } from './dropdown.js';
import { registerCleanup } from '../utils/cleanup-registry.js';
import { syncCoreConfig, startSmartAutoTest, stopSmartAutoTest } from './proxies.js';
import { updateModeUI } from './modes.js';

// Settings submodules
import { initThemeSettings } from './settings/theme.js';
import { initKernelStatus } from './kernel/status.js';
import { initKernelDiagnostics } from './kernel/diagnostics.js';
import { initKernelRefresh } from './kernel/refresh.js';
import { initNativeKernelAction } from './kernel/native.js';
import { initKernelPreferences } from './kernel/preferences.js';
import { initRoutedGroups } from './kernel/routed.js';
import { initKernelExtensions } from './kernel/extensions.js';
import { initSpeedSettings, afterSpeedSettingsReset, speedSettingsResetToken } from './settings/speed-settings.js';
import { initTunnelSettings } from './settings/tunnels.js';
import { applyFailover, applySmart, applyAutoTest, readSmartState, readAutoTestEnabled, shownFailover, queueSmartConfigWrite, smartEnabledOf } from './settings/auto-switch.js';
import { initSubscriptionSettings, keepFallbackProfile } from './settings/subscriptions.js';
import { applyFlatpakUpdateUi } from './settings/flatpak-updates.js';
import { resetChangesPatch } from './settings/reset-merge.js';
import { selectSegment } from './seg-control.js';
import { openUpdateDialog, showPendingUpdateNote } from './update-dialog.js';
import { createClientVersionFetcher, DEFAULT_MAX_ATTEMPTS, isValidClientVersions } from './settings/client-version-fetch.js';
import { uaTripleFromBackendUA, createUaEditTracker, trimLikeRust } from './settings/ua-triple.js';
import { configUpdateOutcome, configUpdateIsCurrent, configUpdateRevision, updateConfigThenSync } from './config-update.js';
import { readRunningProfile } from './running-profile.js';
import { dialogEnter, dialogLeave } from './dialog-motion.js';

/** The privacy policy (Settings › About). */
export const PRIVACY_POLICY_URL = 'https://github.com/Juwan-Hwang/Zephyr/blob/main/PRIVACY.md';

/** @type {ReturnType<typeof initCustomDropdown> | null} */
let __langDropdown = null;
/** @type {(() => Promise<void>) | null} */
let _dropUnlisten = null;

/**
 * Release a Tauri event listener; a failed unlisten is logged, never thrown.
 * @param {() => Promise<void>} unlisten
 */
function dropListener(unlisten) {
    unlisten().catch(e => settingsLogger.warn('Failed to remove event listener', e));
}

// ---------------------------------------------------------------------------
//  Utility: extract a human-readable name from a subscription URL
// ---------------------------------------------------------------------------
/**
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

// ---------------------------------------------------------------------------
//  Fake client helpers
// ---------------------------------------------------------------------------
/** @returns {string | null} */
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

/** @returns {string | null} */
function getSubscriptionUserAgent() {
    return getFakeClientUA();
}

/** Monotonic generation for UA syncs: a stale catch must not roll back a newer edit. */
let uaSyncSeq = 0;

/**
 * Tracks user edits to the fake-client triple (see `createUaEditTracker`):
 * a backup import captures the generation when its queue task starts and
 * only restores the imported triple when no edit landed in between.
 */
const uaEditTracker = createUaEditTracker();

/**
 * Record a user edit to the fake-client controls: bump the edit
 * generation (so an import in flight recognizes it instead of restoring
 * over it) and clear the stale-import marker (an explicit edit is the
 * user's choice even if the value happens to equal the pre-import one,
 * so its sync is sent instead of skipped as stale). Only user edits
 * use this — the programmatic version refresh must not: it refreshes
 * the marker instead of clearing it.
 */
function noteUaUserEdit() {
    uaEditTracker.noteEdit();
    sessionStorage.removeItem('zephyr-stale-import-ua');
}

/**
 * The last UA triple the backend accepted. A validation rejection must roll
 * back to this — never to a snapshot taken inside the sync itself: by then
 * the input listener has already overwritten localStorage with the rejected
 * draft, so such a snapshot IS the bad value and the "revert" restores
 * nothing. It is set only by a successful sync, never seeded from the values
 * loaded at init: a previous session can end with an unsynced draft in
 * localStorage, and seeding from that would "restore" the very draft that
 * was just rejected.
 * @type {{ enabled: string|null, type: string|null, custom: string|null }|null}
 */
let lastAcceptedUA = null;

/**
 * Refresh the fake-client controls from a restored triple. Registered by
 * initFakeClient, which owns the toggle, the custom dropdown and the
 * visibility rules; without it the rollback below could only restore
 * storage and the custom input, leaving the other controls showing the
 * rejected edit.
 * @type {((triple: { enabled: string|null, type: string|null, custom: string|null }) => void)|null}
 */
let uaRollbackUI = null;

/** Read the current UA triple from localStorage. */
function readUATriple() {
    return {
        enabled: localStorage.getItem('fakeClientEnabled'),
        type: localStorage.getItem('fakeClientType'),
        custom: localStorage.getItem('fakeClientCustom'),
    };
}

/**
 * Write a UA triple back to storage and refresh the fake-client controls
 * from it. Restoring storage alone would leave the toggle and the preset
 * select showing the rejected edit.
 * @param {{ enabled: string|null, type: string|null, custom: string|null }} triple
 */
function restoreUATriple(triple) {
    const { enabled, type, custom } = triple;
    if (enabled === null) localStorage.removeItem('fakeClientEnabled');
    else localStorage.setItem('fakeClientEnabled', enabled);
    if (type === null) localStorage.removeItem('fakeClientType');
    else localStorage.setItem('fakeClientType', type);
    if (custom === null) localStorage.removeItem('fakeClientCustom');
    else localStorage.setItem('fakeClientCustom', custom);
    if (uaRollbackUI) {
        uaRollbackUI({ enabled, type, custom });
    } else {
        const customInput = /** @type {HTMLInputElement} */ (document.getElementById('fake-client-custom'));
        if (customInput) customInput.value = custom ?? '';
    }
}

/**
 * Read the UA the backend last accepted, as a triple the rollback can
 * restore. Only used when no sync has succeeded this session, so there
 * is no in-memory snapshot yet. A preset UA maps back to its preset;
 * anything else is a custom text value. Returns null when the backend
 * holds nothing, when the read fails, or when the user has already typed
 * a newer value while the read was in flight (restoring then would
 * clobber the newer draft).
 * @param {string|null} sentUa the UA this sync just tried to send
 * @returns {Promise<{ enabled: string|null, type: string|null, custom: string|null }|null>}
 */
async function readBackendAcceptedUA(sentUa) {
    try {
        const settings = await invoke(COMMANDS.GET_SETTINGS);
        if (getSubscriptionUserAgent() !== sentUa) return null;
        return uaTripleFromBackendUA(settings?.subscription_user_agent);
    } catch (readErr) {
        settingsLogger.error('[fake-client] Failed to read the accepted User-Agent:', readErr);
        return null;
    }
}

/**
 * Serializes UA syncs in call order: overlapping syncs used to commit
 * out of order, so a success could be discarded as superseded while its
 * value was live on the backend, and a later validation rejection would
 * roll back to an older value the backend no longer holds. Each link
 * runs even if the previous settled with an error, so one failure
 * cannot stall later syncs; a stalled sync can still delay later ones,
 * but syncs are debounced and IPC resolves quickly in practice.
 * @type {Promise<unknown>}
 */
let uaSyncQueue = Promise.resolve();

/**
 * Run `task` on the UA sync queue, behind every sync enqueued so far.
 * The backup import uses this so its publish and capture cannot
 * interleave with a pending UA write (see the import handler). The
 * queue itself never rejects, so one failure cannot stall later work;
 * the task's own result (or rejection) is returned to the caller.
 * @template T
 * @param {() => Promise<T>} task
 * @returns {Promise<T>}
 */
function runAfterUaSyncs(task) {
    const result = uaSyncQueue.then(task, task);
    uaSyncQueue = result.catch(() => {});
    return result;
}

/**
 * After a backup import whose UA could not be read back, the stored
 * triple is the pre-import one and a stale-import marker blocks syncs
 * of it — so the controls keep showing the pre-import UA while the
 * backend already holds the imported one. Read the backend value back
 * now and restore it, then clear the marker. Returns false (and leaves
 * the marker and the stored triple alone) when there is no marker, the
 * read fails, the backend value is still unknown, or a user edit landed
 * while the read was in flight — that edit's own sync carries the
 * current value.
 * @param {((triple: { enabled: string|null, type: string|null, custom: string|null }) => void)|undefined} [onRestored] Called with the restored triple after a successful restore, so the caller can re-apply state the restore may have lost (a version lookup that already ran).
 * @returns {Promise<boolean>} Whether the marker was consumed.
 */
async function reconcileStaleImportUa(onRestored) {
    if (sessionStorage.getItem('zephyr-stale-import-ua') === null) return false;
    const editGenBefore = uaEditTracker.capture();
    try {
        const settings = await invoke(COMMANDS.GET_SETTINGS) || {};
        if (!uaEditTracker.unchangedSince(editGenBefore)) return false;
        const triple = uaTripleFromBackendUA(settings.subscription_user_agent);
        if (!triple) return false;
        // A null backend value reads back as the disabled triple — but
        // it is also what a backup without the field (or with a stripped
        // invalid value) reads back as, and this path cannot tell them
        // apart (see the import handler's `importedUaMissing` rule).
        // Restoring it would switch the feature off and drop the user's
        // preset for a backup that says nothing about it. Leave the
        // local triple alone instead: clear the marker and push the
        // local value back, exactly as the successful-read import path
        // does. Clear the marker first, or the sync guard would skip
        // this sync as stale.
        if (triple.enabled === 'false' && triple.type === null) {
            sessionStorage.removeItem('zephyr-stale-import-ua');
            lastAcceptedUA = null;
            void syncUserAgentToBackend();
            return true;
        }
        lastAcceptedUA = triple;
        restoreUATriple(triple);
        sessionStorage.removeItem('zephyr-stale-import-ua');
        onRestored?.(triple);
        return true;
    } catch (err) {
        settingsLogger.error('[fake-client] Failed to read settings to reconcile the imported User-Agent:', err);
        return false;
    }
}

/**
 * Whether the stored UA is the stale-import marker's preset at a newer
 * version of the same family (e.g. clash-verge/1.6.0 vs
 * clash-verge/2.3.0). The marker is a JSON-encoded UA string; a null UA
 * (feature off) is never a refresh, and unparseable content is not
 * either.
 * @param {string|null} ua
 * @param {string} markerJson
 * @returns {boolean}
 */
function isSamePresetFamilyRefresh(ua, markerJson) {
    if (typeof ua !== 'string') return false;
    let marker;
    try {
        marker = JSON.parse(markerJson);
    } catch (_) {
        return false;
    }
    if (typeof marker !== 'string' || marker === ua) return false;
    const familyOf = (/** @type {string} */ value) => {
        if (value.startsWith('clash-verge/')) return 'clash-verge';
        if (value.startsWith('mihomo-party/')) return 'mihomo-party';
        if (value.startsWith('Flclash/')) return 'Flclash';
        return null;
    };
    const family = familyOf(ua);
    return family !== null && family === familyOf(marker);
}

/**
 * Sync the current fake client UA to backend settings
 * so the subscription scheduler can use it for auto-updates.
 * Uses atomic field-level update to avoid Read-Modify-Write race.
 * Runs serialized through `syncUserAgentToBackend`.
 * @param {{ silent?: boolean, ignoreStaleImport?: boolean, clearCustomBaseline?: boolean }} [options] When silent, failures are only
 * logged, not toasted: callers that report the failure themselves (like
 * Restore Defaults, which lists failed steps in its own summary) would
 * otherwise show the same failure twice. `ignoreStaleImport` bypasses
 * the stale-import guard below; only an explicit overwrite (Restore
 * Defaults) may use it. `clearCustomBaseline` drops the previously
 * accepted custom text from the rollback snapshot when this sync lands:
 * only Restore Defaults uses it, so a later validation rejection cannot
 * revive the custom text the reset cleared.
 * @returns {Promise<'ok' | 'superseded' | 'failed'>} 'ok' when the backend
 * now holds the sent value (including when there was nothing to send
 * because the stored triple is a stale pre-import one — see below);
 * 'superseded' when a newer sync carries the current value instead, so
 * this one did not land and the caller must not count it as a success;
 * 'failed' when the sync failed and the backend still holds the
 * previous value.
 */
async function syncUserAgentToBackendNow(options) {
    const ua = getSubscriptionUserAgent();
    // A backup import replaces the backend settings, but its UA could
    // not be read back (see the import handler): the stored triple is
    // the pre-import one, and sending it now would undo the import.
    // Skip syncs that would send exactly that stale value; the marker
    // survives a reload in sessionStorage, so it covers the reloaded
    // page's init sync too. A version refresh moves the stored preset
    // to a newer version — still the pre-import preset, so
    // `applyLatestVersions` refreshes the marker to the new value
    // instead of syncing. Any different value — a user edit, a reset —
    // sends normally and clears the marker. 'ok', not 'failed':
    // nothing failed, there is simply nothing this sync should send.
    const staleImportUa = sessionStorage.getItem('zephyr-stale-import-ua');
    if (staleImportUa !== null) {
        if (JSON.stringify(ua) === staleImportUa && !options?.ignoreStaleImport) {
            return 'ok';
        }
        // A version refresh moves the stored preset to a newer version
        // of the same family — still the pre-import preset, so the
        // marker (set before the refresh, holding the older version)
        // no longer matches exactly. Treat same-family as the same
        // stale value: refresh the marker to the stored value and skip
        // the sync. A user edit cannot produce this: every edit clears
        // the marker, so same-family-different-version is necessarily
        // a programmatic refresh.
        if (!options?.ignoreStaleImport && isSamePresetFamilyRefresh(ua, staleImportUa)) {
            sessionStorage.setItem('zephyr-stale-import-ua', JSON.stringify(ua));
            return 'ok';
        }
        sessionStorage.removeItem('zephyr-stale-import-ua');
    }
    // The triple being sent: on success this is what the backend now holds.
    // Custom text is only actually sent (and validated) while custom mode
    // is on: when a preset is selected or the toggle is off, the stored
    // custom text is an unsent draft, and saving it as "accepted" would
    // let a later rejection restore a value that was never validated.
    // Keep the previously accepted custom text in that case instead.
    const current = readUATriple();
    const sent = {
        ...current,
        custom:
            current.enabled === 'true' && current.type === 'custom'
                ? (current.custom == null ? null : trimLikeRust(current.custom))
                : (lastAcceptedUA?.custom ?? null),
    };
    const seq = ++uaSyncSeq;
    try {
        await invoke(COMMANDS.UPDATE_SUBSCRIPTION_USER_AGENT, { userAgent: ua });
        // Only the newest sync may set the rollback snapshot. Syncs run
        // one at a time through the queue, so no newer sync can start
        // while this one is in flight and the seq check always holds
        // here; it stays as a backstop in case syncs ever run in
        // parallel again.
        if (seq === uaSyncSeq) {
            // An explicit reset clears the custom text: its preset sync
            // must also clear the rollback baseline, or a later
            // validation rejection would restore the pre-reset custom
            // text and undo that part of the reset. Only for the reset's
            // own sync — an ordinary preset change keeps the previously
            // accepted custom text as the baseline for a draft the user
            // has not sent yet. And only when this sync sent a preset:
            // a custom send's baseline is its own (trimmed) text.
            const clearCustomBaseline = options?.clearCustomBaseline
                && !(current.enabled === 'true' && current.type === 'custom');
            lastAcceptedUA = clearCustomBaseline ? { ...sent, custom: null } : sent;
            // The backend stores the trimmed value: when the custom
            // text had padding, the snapshot above is already trimmed,
            // but storage and the input still hold the padded original
            // — a later rejection would then restore a value that
            // differs from the backend's. Write the trimmed value back
            // so snapshot, storage, input and backend agree. Only when
            // nothing changed under us: the input listener writes
            // storage synchronously, so a different stored value means
            // the user typed meanwhile, and their newer text must not
            // be clobbered. And never while the user is still typing:
            // they paused long enough for the debounced sync to fire,
            // but the box still has focus — trimming the input now
            // would delete a space they just typed and move the caret
            // to the end, so the next keystroke joins the words. The
            // snapshot above already holds the trimmed value, so
            // rollback still restores it; the next keystroke's sync (or
            // the init sync after a reload) re-trims storage.
            if (
                current.enabled === 'true' && current.type === 'custom'
                && sent.custom !== null && sent.custom !== current.custom
                && localStorage.getItem('fakeClientCustom') === current.custom
            ) {
                const customInput = /** @type {HTMLInputElement} */ (document.getElementById('fake-client-custom'));
                if (!customInput || document.activeElement !== customInput) {
                    localStorage.setItem('fakeClientCustom', sent.custom);
                    if (customInput && customInput.value === current.custom) customInput.value = sent.custom;
                }
            }
        }
        return 'ok';
    } catch (err) {
        // The user has already typed a newer value (the input listener
        // writes localStorage synchronously): the stale failure must not
        // clobber the newer draft. A newer sync cannot have started
        // while this one was in flight — syncs run one at a time
        // through the queue — so the seq half of the check below is a
        // backstop only; the live half is the typed-newer-value check.
        // The newer value will be carried by the next sync, so there is
        // no failure to report — but the caller must not count this sync
        // as landed either: it reports 'superseded', and callers that
        // need a landed value (Restore Defaults) follow up with a sync
        // of the current value and report that result instead.
        if (seq !== uaSyncSeq || getSubscriptionUserAgent() !== ua) return 'superseded';
        const message = toError(err).message || '';
        const t = /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};
        // Only a validation rejection means "revert to the saved value".
        // Any other failure (IPC, settings persist) leaves the user's edit
        // in place so the next edit retries it, instead of discarding a
        // valid edit behind a misleading "rejected" notice.
        const isValidationRejection =
            message.includes('User-Agent string too long') ||
            message.includes('User-Agent contains invalid control characters');
        // The failure report for a sync that did not land and did not
        // revert: log it, and tell the user the edit is kept (unless the
        // caller reports failures itself — see `silent`). Shared by the
        // non-validation path and the no-snapshot path below, which used
        // to write the same two lines twice.
        /** @returns {'failed'} */
        const keepEdit = () => {
            settingsLogger.error('[fake-client] Failed to sync User-Agent:', err);
            if (!options?.silent) showNotification(t.userAgentSyncFailed || 'Failed to sync User-Agent; your edit is kept and will retry on the next change.', 'error');
            return 'failed';
        };
        if (!isValidationRejection) return keepEdit();
        // Validation can only reject a custom text value: preset UAs are
        // short and clean, and null always passes. Restore the last
        // accepted triple to storage and refresh all three controls from
        // it — restoring storage alone would leave the toggle and the
        // preset select showing the rejected edit.
        // (No accepted triple yet means no sync has ever succeeded this
        // session — but the backend still holds the value it last
        // accepted, from an earlier session. A saved draft rejected on
        // the first sync of the session must roll back to that, or the
        // UI keeps showing the draft while the backend keeps its own
        // value: manual downloads send the frontend value and fall back
        // to the default when it is invalid, while scheduled downloads
        // use the backend value, so the two would silently disagree.
        // When the backend holds nothing, the disabled triple is the
        // restore (the backend uses its default UA exactly then). Only
        // when the read itself fails, or the stored value is not
        // trustworthy, is there nothing to restore: then keep the edit
        // and say so instead of claiming a revert that did not happen.)
        // The rollback target: the snapshot when one exists, else the
        // backend value (see the comment above — no snapshot yet this
        // session means the backend still holds the last accepted value
        // from an earlier session). No target means the read itself
        // failed or the stored value is not trustworthy: keep the edit
        // instead of claiming a revert that did not happen.
        const target = lastAcceptedUA ?? await readBackendAcceptedUA(ua);
        if (!target) {
            // The rejection is about a value the user has already
            // replaced while the read was in flight: the new value's
            // own sync will validate it, so do not show the rule
            // notice for the stale one.
            if (getSubscriptionUserAgent() !== ua) return 'superseded';
            // No rollback target: do not claim the edit "will retry"
            // (a retry of the same value fails the same way) — say
            // plainly that nothing could be restored, and show the
            // rule the value broke.
            settingsLogger.error('[fake-client] Failed to sync User-Agent:', err);
            if (!options?.silent) showNotification(t.userAgentRejectedNoSaved || 'Custom User-Agent was rejected, and no saved value could be restored. Use at most 512 bytes and no control characters.', 'error');
            return 'failed';
        }
        lastAcceptedUA = target;
        restoreUATriple(target);
        // The restore may substitute the fetched version for a preset
        // the dropdown no longer offers: storage then holds a newer
        // version than the backend, and nothing re-syncs it — scheduled
        // downloads keep using the backend's older UA. Sync the
        // restored value when it differs from the target; when it is
        // the target itself the backend already holds it. Silent: the
        // rejection notice below already told the user the value was
        // reverted, and a failed follow-up only logs. The stale-import
        // guard still applies inside the sync, so an import is not
        // undone; and a preset cannot be validation-rejected, so the
        // follow-up cannot roll back again. Queued behind the current
        // sync, it runs once this one returns.
        const restoredUa = getSubscriptionUserAgent();
        const targetUa = target.enabled === 'true'
            ? (target.type === 'custom' ? (target.custom || null) : (target.type || null))
            : null;
        if (restoredUa !== targetUa) void syncUserAgentToBackend({ silent: true });
        if (!options?.silent) showNotification(t.userAgentRejected || 'Custom User-Agent was rejected and has been reverted to the saved value. Use at most 512 bytes and no control characters.', 'error');
        return 'failed';
    }
}

/**
 * Serialized entry point for UA syncs: enqueue the sync behind any
 * still-running one instead of firing it concurrently.
 * @param {{ silent?: boolean, ignoreStaleImport?: boolean, clearCustomBaseline?: boolean }} [options] Passed through to
 * `syncUserAgentToBackendNow` (see its docs for what silent does).
 * @returns {Promise<'ok' | 'superseded' | 'failed'>} Whether the sent value
 * landed (see `syncUserAgentToBackendNow`); 'failed' when the sync itself
 * threw instead of returning a status.
 */
function syncUserAgentToBackend(options) {
    /** @type {Promise<'ok' | 'superseded' | 'failed'>} */
    const synced = uaSyncQueue
        .then(() => syncUserAgentToBackendNow(options), () => syncUserAgentToBackendNow(options))
        .catch(() => 'failed');
    uaSyncQueue = synced;
    return synced;
}

/** Debounced version for input events (avoids IPC on every keystroke). */
const debouncedSyncUA = debounce(() => syncUserAgentToBackend(), 500);

// ---------------------------------------------------------------------------
//  Copy Proxy Env Settings
// ---------------------------------------------------------------------------

/**
 * Initialize the "Copy Proxy Env" settings row:
 * - Copy button: copies env vars in the configured format
 * - Format chip: shows the shell format and opens a menu to change it
 */
export function initCopyEnvSettings() {
    const copyBtn = document.getElementById('copy-env-btn');
    const formatBtn = document.getElementById('copy-env-format-btn');

    /** @type {() => Record<string, any>} */
    const getT = () => /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};

    /**
     * Bumped on every copy click. Only ever incremented, never rewound:
     * each click's sequence must stay unique — the write queue and the
     * feedback guards below both compare sequences, and reusing one
     * would let two clicks own the same outcome.
     */
    let copyFeedbackSeq = 0;

    /**
     * The newest write sequence actually queued. A click's write
     * sequence is its own `mySeq` (taken synchronously at the click),
     * but only a click that reaches the queue updates this, so a click
     * that fails before queueing (settings or config lookup) cannot
     * drop an earlier valid copy. Only a queueing click newer than
     * the current newest moves this: two clicks can resolve their
     * awaits out of order, and the slower, older click must not move
     * this backwards past a newer write that already queued.
     *
     * This is also the feedback owner: a click reports its outcome
     * only while it is the newest queued write. A newer click that
     * merely started (and failed before queueing) never takes
     * ownership, so it cannot silence an earlier write's report.
     */
    let newestEnqueuedWriteSeq = 0;

    /**
     * The tray sequence of the newest queued write (the `myTraySeq`
     * that write passed to `copyToClipboard`). The handoff in the
     * catch checks it against the clipboard's current landing: an
     * external copy landing after the write replaces the text, so
     * reusing the write's success would report a copy that is no
     * longer on the clipboard.
     */
    let newestEnqueuedTraySeq = 0;

    /**
     * Whether the newest queued write has settled, and whether it
     * landed. A click that fails before queueing reads these in its
     * catch: if the newest write already landed and still owns the
     * clipboard (see `newestEnqueuedTraySeq`), the failure must not
     * be reported as the copy's outcome; if it is still in flight,
     * the button is left to it. Both start settled with nothing
     * landed: no write is queued yet.
     */
    let newestEnqueuedWriteSettled = true;
    let newestEnqueuedWriteLanded = false;

    /**
     * Serializes clipboard writes in click order: two pending `writeText`
     * calls can resolve out of order, so the pre-write sequence check
     * alone cannot stop an older write landing last and overwriting the
     * newer click's contents. A queued write that is no longer the newest
     * is skipped when it reaches the front, and the chain stays alive
     * when a write fails. A write that never settles cannot stall the
     * chain either: `copyToClipboard` time-boxes the write and falls
     * back, so a hung write rejects here instead of hanging forever.
     * @type {Promise<unknown>}
     */
    let copyWriteChain = Promise.resolve();

    // A language switch during the 1.5 s feedback window would let
    // applyTranslations() rewrite the span and aria-label back to the
    // idle labels and swallow the "Copied" feedback early. While the
    // restore timer is still armed, re-apply the feedback in the new
    // language instead.
    const reapplyCopyFeedback = () => {
        if (!copyBtn?.dataset._copyTimeout) return;
        const textSpan = copyBtn.querySelector('span') ?? copyBtn;
        const copied = getT().copyEnvCopied || 'Copied';
        textSpan.textContent = copied;
        copyBtn.setAttribute('aria-label', copied);
    };
    Bus.on(Events.I18N_APPLIED, reapplyCopyFeedback);
    registerCleanup(() => Bus.off(Events.I18N_APPLIED, reapplyCopyFeedback));

    /**
     * Show the "Copied" feedback: button text, aria-label, accent
     * colour, and a 1500 ms restore timer. A newer call replaces the
     * armed timer, so only the latest feedback's timer may restore —
     * two shows of the same copy must not stack timers (the earlier
     * one would cut the later window short), and a timer must never
     * outlive the feedback it guards. Used by a click's own success
     * path and by a later click that failed before queueing while
     * this click's write already landed — both report the same
     * landed copy.
     */
    const showCopiedFeedback = () => {
        if (!copyBtn) return;
        const t = getT();
        // Visual feedback: briefly change button text (target span to preserve i18n)
        const textSpan = copyBtn.querySelector('span') ?? copyBtn;
        textSpan.textContent = t.copyEnvCopied || 'Copied';
        // The static aria-label would otherwise keep announcing the old
        // name and hide the "Copied" feedback from screen readers.
        copyBtn.setAttribute('aria-label', t.copyEnvCopied || 'Copied');
        copyBtn.style.color = 'var(--accent-primary, #007AFF)';
        // Clear any already-armed timer so a stale one can't fire later
        // and a newer click's feedback gets its full window.
        if (copyBtn.dataset._copyTimeout) {
            clearTimeout(Number(copyBtn.dataset._copyTimeout));
            delete copyBtn.dataset._copyTimeout;
        }
        const timeoutId = setTimeout(() => {
            // Only the timer that currently owns the button may restore:
            // an older timer must not cut short a newer click's feedback.
            // Ownership is keyed on the stored timer id (not the write
            // sequence), so a queued-but-silent write can never leave the
            // button stuck on "Copied". The label is re-read so a language
            // switch during the window is not overwritten with the old
            // language's text.
            if (copyBtn.dataset._copyTimeout !== String(timeoutId)) return;
            // The span's own key is `copy` ("Copy"); only the
            // accessible name uses `copyProxyEnv`.
            textSpan.textContent = getT().copy || 'Copy';
            copyBtn.setAttribute('aria-label', getT().copyProxyEnv || 'Copy Proxy Env');
            copyBtn.style.color = '';
            delete copyBtn.dataset._copyTimeout;
        }, 1500);
        copyBtn.dataset._copyTimeout = String(timeoutId);
    };

    // --- Copy button ---
    copyBtn?.addEventListener('click', async () => {
        // This click owns the button only until a newer click starts: the
        // awaits below (settings, config, clipboard) resolve out of order,
        // so an earlier click must never restore over or blank a later one.
        const mySeq = ++copyFeedbackSeq;
        // The tray sequence for this click, taken synchronously here: the
        // awaits below let a newer copy claim the record first, and taking
        // the sequence only when the write starts (inside
        // copyToClipboard) would let this older click write last. Passing
        // the click-time sequence makes copyToClipboard bail out instead
        // (see there) — the newer copy reports itself.
        const myTraySeq = nextClipboardSeq();
        /** Whether this click's write has reached the queue yet: a click that fails before queueing (settings or config lookup) reports its failure in the catch only if no newer queued write owns the outcome. */
        let queued = false;
        /**
         * The newest queued write as this click started, and whether it
         * was still in flight then. The catch hands the button to a
         * queued write only when it overlaps this click: it was already
         * in flight when the click started, or it queued while the click
         * was awaiting settings. A write that settled before this click
         * started is old news — reporting it would mask this click's
         * own failure.
         */
        const writeSeqAtClickStart = newestEnqueuedWriteSeq;
        const writePendingAtClickStart = !newestEnqueuedWriteSettled;
        try {
            // Clear any pending restore timeout to prevent text getting stuck.
            // A previous "Copied" is showing exactly while that timeout is
            // armed, so restore the idle labels with it: otherwise the old
            // success stays visible (and announced) while this copy is
            // still pending.
            if (copyBtn.dataset._copyTimeout) {
                clearTimeout(Number(copyBtn.dataset._copyTimeout));
                delete copyBtn.dataset._copyTimeout;
                const pendingSpan = copyBtn.querySelector('span') ?? copyBtn;
                pendingSpan.textContent = getT().copy || 'Copy';
                copyBtn.setAttribute('aria-label', getT().copyProxyEnv || 'Copy Proxy Env');
                copyBtn.style.color = '';
            }
            const settings = await invoke(COMMANDS.GET_SETTINGS);
            const { generateProxyEnvVars, copyToClipboard, resolveEnvFormat } = await import('./tray.js');
            const format = resolveEnvFormat(settings.copy_env_format);
            const { getConfig } = await import('../kernel-client.js');
            const currentConfig = /** @type {any} */ (await getConfig());
            // Same rule as the tray copy: an HTTP-capable listener first, else
            // the SOCKS listener with a socks5h:// URL; never an invented port.
            const httpPort = currentConfig?.['mixed-port'] || currentConfig?.port;
            const socksPort = currentConfig?.['socks-port'];
            const port = httpPort || socksPort;
            if (!port) throw new Error('No proxy listener is configured');
            const text = generateProxyEnvVars(format, port, httpPort ? 'http' : 'socks5h');
            // Writes run one at a time in click order through copyWriteChain:
            // the sequence check below can only stop a write that has not
            // started yet, and two pending `writeText` calls can resolve
            // out of order. A queued write that is no longer the newest is
            // skipped when it reaches the front, so the clipboard always
            // ends up with the latest click's text. The write sequence is
            // the click's own sequence, taken synchronously above: taking
            // it here, after the awaits, would let a slower older click
            // queue behind a newer one and then write last. The tray
            // sequence is separate: `myTraySeq` (also taken at click time)
            // is passed to `copyToClipboard`, so a direct copy requested
            // after this click but landing before it — which the chain
            // cannot see — still wins over this older click.
            const myWriteSeq = mySeq;
            // Only a queueing click newer than the current newest
            // resets the outcome tracking: an older click queueing late
            // (its write is skipped at the front of the chain) must not
            // clear the newer write's settled/landed state.
            if (myWriteSeq > newestEnqueuedWriteSeq) {
                newestEnqueuedWriteSeq = myWriteSeq;
                newestEnqueuedTraySeq = myTraySeq;
                newestEnqueuedWriteSettled = false;
                newestEnqueuedWriteLanded = false;
            }
            const writeTask = copyWriteChain.then(async () => {
                if (myWriteSeq !== newestEnqueuedWriteSeq) return;
                return copyToClipboard(text, myTraySeq);
            });
            copyWriteChain = writeTask.catch(() => {});
            // Record this write's outcome for a later click that fails
            // before queueing: only the newest queued write's outcome
            // counts — an older write settling late must not overwrite
            // it. The click's own await below reads its own result
            // directly, so this tracking is purely for other clicks.
            writeTask.then(
                (landed) => {
                    if (myWriteSeq !== newestEnqueuedWriteSeq) return;
                    newestEnqueuedWriteSettled = true;
                    newestEnqueuedWriteLanded = landed === true;
                },
                () => {
                    if (myWriteSeq !== newestEnqueuedWriteSeq) return;
                    newestEnqueuedWriteSettled = true;
                    newestEnqueuedWriteLanded = false;
                },
            );
            queued = true;
            const landedNewest = await writeTask;
            // A newer copy (through another path) claimed the record
            // while this write was in flight: the clipboard now holds
            // that text, so showing "Copied" for this one would be a
            // lie. Stay silent — the newer copy shows its own feedback.
            if (!landedNewest) return;
            // A newer write has queued since: it owns the button now, so
            // this stale success must not overwrite its feedback or arm a
            // timer that would later cut it short. A newer click that
            // merely started (and failed before queueing) never queued,
            // so it does not take ownership.
            if (mySeq !== newestEnqueuedWriteSeq) return;
            showCopiedFeedback();
        } catch (err) {
            settingsLogger.error('[copy-env] Failed to copy:', err);
            // A failure is stale when a newer write has queued since:
            // that write owns the button now, and its own success or
            // failure will report itself. A newer click that failed
            // before queueing never queued, so it does not make this
            // failure stale — and the timer it would otherwise orphan
            // must be cancelled, not just have its id deleted, or it
            // later blanks the button.
            if (newestEnqueuedWriteSeq > mySeq) return;
            // This click failed before its write reached the queue
            // (settings or config lookup): the copy it was about to make
            // never started, so its failure is not the copy's outcome —
            // but only when the newest queued write overlaps this click.
            // A write that settled before this click started is old
            // news: reporting it would mask this click's own failure,
            // so the error below is reported instead.
            if (!queued) {
                const overlaps =
                    newestEnqueuedWriteSeq > writeSeqAtClickStart || writePendingAtClickStart;
                if (overlaps && newestEnqueuedWriteLanded) {
                    // The newest queued write already landed — but
                    // only report its success while it still owns the
                    // clipboard: an external copy landing after it
                    // replaces the text, and this click copied
                    // nothing, so its own lookup failure is the
                    // outcome to report instead.
                    if (getLatestLandedSeq() === newestEnqueuedTraySeq) {
                        showCopiedFeedback();
                        return;
                    }
                }
                if (overlaps && !newestEnqueuedWriteSettled) {
                    // The newest queued write is still in flight: leave
                    // the button to it — its success shows "Copied",
                    // its failure shows the error.
                    return;
                }
            }
            showNotification(`${getT().copyFailed || 'Copy failed'}: ${toError(err).message}`, 'error');
            if (copyBtn.dataset._copyTimeout) {
                clearTimeout(Number(copyBtn.dataset._copyTimeout));
                delete copyBtn.dataset._copyTimeout;
            }
            const textSpan = copyBtn.querySelector('span') ?? copyBtn;
            // The span's own key is `copy` ("Copy"); only the
            // accessible name uses `copyProxyEnv`.
            textSpan.textContent = getT().copy || 'Copy';
            copyBtn.setAttribute('aria-label', getT().copyProxyEnv || 'Copy Proxy Env');
            copyBtn.style.color = '';
        }
    });

    // --- Shell format: a visible chip next to Copy, opening a small menu ---
    const formatLabel = document.getElementById('copy-env-format-label');
    const formatMenu = document.getElementById('copy-env-format-menu');
    const formatList = formatMenu?.querySelector('.menu-scroll');
    const formats = [
        { key: 'bash', label: 'Bash / Zsh', short: 'Bash' },
        { key: 'fish', label: 'Fish', short: 'Fish' },
        { key: 'cmd', label: 'CMD', short: 'CMD' },
        { key: 'powershell', label: 'PowerShell', short: 'PowerShell' },
        { key: 'nushell', label: 'Nushell', short: 'Nushell' },
    ];
    /** @type {string} */
    let currentFormat = 'bash';
    /** The format settings hold (what Copy uses); a failed pick falls back to it. */
    let savedFormat = 'bash';
    /** Bumped on every pick, so a settings read started earlier cannot undo it. */
    let formatPickSeq = 0;
    /** @type {Promise<unknown>} */
    let formatSaveChain = Promise.resolve();

    /** @param {string} key */
    const showFormat = (key) => {
        currentFormat = key;
        if (formatLabel) formatLabel.textContent = formats.find(f => f.key === key)?.short || key;
        formatList?.querySelectorAll('[data-format]').forEach(el => {
            const on = /** @type {HTMLElement} */ (el).dataset.format === key;
            el.setAttribute('aria-checked', String(on));
            el.classList.toggle('is-selected', on);
        });
    };

    if (formatList) {
        formatList.replaceChildren(...formats.map(f => {
            const b = document.createElement('button');
            b.type = 'button';
            b.setAttribute('role', 'menuitemradio');
            b.dataset.format = f.key;
            b.className = 'env-format-option w-full flex items-center justify-between px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors text-start';
            const span = document.createElement('span');
            span.textContent = f.label;
            b.appendChild(span);
            return b;
        }));
    }

    const closeMenu = () => {
        formatMenu?.classList.add('hidden');
        formatBtn?.setAttribute('aria-expanded', 'false');
    };
    const openMenu = () => {
        formatMenu?.classList.remove('hidden');
        formatBtn?.setAttribute('aria-expanded', 'true');
        /** @type {HTMLElement|null|undefined} */ (formatList?.querySelector('[aria-checked="true"]'))?.focus();
    };

    formatBtn?.addEventListener('click', (e) => {
        e.stopPropagation();
        if (formatMenu?.classList.contains('hidden')) openMenu(); else closeMenu();
    });
    formatList?.addEventListener('click', async (e) => {
        const btn = /** @type {HTMLElement|null} */ ((/** @type {HTMLElement} */ (e.target)).closest('[data-format]'));
        const key = btn?.dataset.format;
        if (!key) return;
        const mySeq = ++formatPickSeq;
        showFormat(key);
        closeMenu();
        formatBtn?.focus();
        // Saves go out one after another, so the last pick is the one that ends up saved.
        const save = saveSettingsChecked({ copy_env_format: key });
        formatSaveChain = save.catch(() => {});
        try {
            await save;
            savedFormat = key;
        } catch (err) {
            settingsLogger.error('[copy-env] Failed to save format:', err);
            // Copy reads the saved format: the chip must not claim one that was not saved
            // (unless a newer pick has replaced it since). savedFormat may still be the
            // placeholder if the first read had not landed, so read settings again.
            if (mySeq === formatPickSeq) {
                showFormat(savedFormat);
                void loadFormat();
            }
            const tr = /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};
            showNotification(tr.saveFailed || 'Failed to save', 'error');
        }
    });
    formatMenu?.addEventListener('keydown', (e) => {
        if (e.key === 'Escape') { closeMenu(); formatBtn?.focus(); return; }
        if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
        e.preventDefault();
        const items = /** @type {HTMLElement[]} */ (Array.from(formatList?.querySelectorAll('[data-format]') || []));
        const i = items.indexOf(/** @type {HTMLElement} */ (document.activeElement));
        items[(i + (e.key === 'ArrowDown' ? 1 : items.length - 1)) % items.length]?.focus();
    });
    document.addEventListener('click', (e) => {
        if (!formatMenu || formatMenu.classList.contains('hidden')) return;
        if (!(/** @type {HTMLElement} */ (e.target)).closest('#copy-env-format-wrap')) closeMenu();
    });

    let formatLoadSeq = 0;
    const loadFormat = async () => {
        const seq = ++formatLoadSeq;
        const picked = formatPickSeq;
        try {
            // Read only after the picks already made are saved, or the read can return the old format.
            await formatSaveChain;
            const settings = await invoke(COMMANDS.GET_SETTINGS);
            const { resolveEnvFormat } = await import('./tray.js');
            // A newer read, or a format picked meanwhile, wins over this one.
            if (seq !== formatLoadSeq || picked !== formatPickSeq) return;
            savedFormat = resolveEnvFormat(settings.copy_env_format);
            showFormat(savedFormat);
        } catch { if (seq === formatLoadSeq) showFormat(currentFormat); }
    };
    void loadFormat();
    // Restore Defaults clears the format; it emits CONFIG_UPDATED when done.
    Bus.on(Events.CONFIG_UPDATED, () => { void loadFormat(); });
}

// ---------------------------------------------------------------------------
//  initUwpExemption
// ---------------------------------------------------------------------------
export function initUwpExemption() {
    const exemptBtn = document.getElementById('exempt-uwp-btn');
    const spinner = document.getElementById('uwp-spinner');

    if (exemptBtn) {
        if (!navigator.userAgent.includes('Windows')) {
            const container = document.getElementById('uwp-loopback-item');
            if (container) container.style.display = 'none';
        }

        exemptBtn.onclick = async () => {
            if (appStore.get('isNetworkUpdating')) return;

            /** @type {any} */
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
            const confirmed = await showConfirmModal(
                t.uwpExemptTitle || "UWP Loopback Exemption",
                t.uwpExemptDesc || "This will apply loopback exemption to all UWP apps, which requires Administrator privileges. Do you want to continue?"
            );
            if (!confirmed) return;
            // Another network change may have started while the dialog was open.
            if (appStore.get('isNetworkUpdating')) {
                showNotification(t.updNetworkBusy || 'Another network change is in progress. Try again when it finishes.', 'warning');
                return;
            }

            appStore.set('isNetworkUpdating', true);
            exemptBtn.classList.add('opacity-50', 'cursor-not-allowed');
            spinner?.classList.remove('hidden');

            try {
                await invoke(COMMANDS.EXEMPT_UWP_APPS);
                showNotification(
                    /** @type {any} */(/** @type {any} */ (translations)[appStore.get('currentLang')]).notifUwpSuccess || 'UWP Loopback exemption process started. Please check the UAC prompt.',
                    'success'
                );
            } catch (err) {
                const error = toError(err);
                showNotification(
                    `${(/** @type {any} */(/** @type {any} */ (translations)[appStore.get('currentLang')]).notifUwpFailed || 'Failed')}: ${error}`,
                    'error'
                );
            } finally {
                appStore.set('isNetworkUpdating', false);
                exemptBtn.classList.remove('opacity-50', 'cursor-not-allowed');
                spinner?.classList.add('hidden');
            }
        };
    }
}

// ---------------------------------------------------------------------------
let logSettingsResetEpoch = 0;
/** Last edit sequence superseded by a successful reset, per limit field. */
const logLimitResetSequences = new Map();
/** @param {number} epoch @param {string} field @param {number} sequence */
const logLimitSaveCurrent = (epoch, field, sequence) => epoch === logSettingsResetEpoch
    || sequence > (logLimitResetSequences.get(field) ?? 0);
/** @type {Map<string, number>} */
const logFieldSequences = new Map();
/** @type {Map<string, boolean>} */
const pendingLogToggles = new Map();
function initLogSettingsModal() {
    const settingsBtn = document.getElementById('log-settings-btn');
    const exportBtn = document.getElementById('log-export-btn');

    /** @type {() => Record<string, any>} */
    const getT = () => /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};

    // --- Settings Modal (gear icon) ---
    settingsBtn?.addEventListener('click', () => {
        dropOpenModal('log-settings-modal');

        const t = getT();
        const logAppEnabled = pendingLogToggles.get('log_app_enabled') ?? Boolean(appStore.get('logAppEnabled'));
        const logCoreEnabled = pendingLogToggles.get('log_core_enabled') ?? Boolean(appStore.get('logCoreEnabled'));
        const rawRetention = Number(appStore.get('logRetentionDays'));
        const retentionDays = Number.isInteger(rawRetention) && rawRetention >= 1 && rawRetention <= 30 ? rawRetention : 3;
        const rawMaxFileMb = Number(appStore.get('logMaxFileMb'));
        const maxFileMb = Number.isInteger(rawMaxFileMb) && rawMaxFileMb >= 1 && rawMaxFileMb <= 500 ? rawMaxFileMb : 50;

        const modal = document.createElement('div');
        modal.id = 'log-settings-modal';
        modal.className = 'fixed inset-0 z-[var(--z-modal)] flex items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md';
        // eslint-disable-next-line no-unsanitized/property -- i18n translation keys escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        modal.innerHTML = `
            <div class="glass-card dialog-card w-[420px] p-6 space-y-5" role="dialog" aria-modal="true" aria-labelledby="log-modal-title">
                <div class="flex items-center justify-between">
                    <h3 id="log-modal-title" class="dialog-title">${escapeHtml(t.logSettingsTitle || 'Log Settings')}</h3>
                    <button type="button" id="log-modal-close" class="dialog-close" aria-label="${escapeHtml(t.close || 'Close')}">
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 6L6 18M6 6l12 12"/></svg>
                    </button>
                </div>

                <div class="space-y-3">
                    <label class="flex items-center justify-between gap-4 cursor-pointer">
                        <span id="log-app-label" class="text-sm text-[var(--text-primary)]">${escapeHtml(t.logAppEnabled || 'Save app logs')}</span>
                        <span class="ios-switch">
                            <input type="checkbox" id="log-app-toggle" ${logAppEnabled ? 'checked' : ''} aria-labelledby="log-app-label">
                            <span class="switch-slider"></span>
                        </span>
                    </label>
                    <label class="flex items-center justify-between gap-4 cursor-pointer">
                        <span id="log-core-label" class="text-sm text-[var(--text-primary)]">${escapeHtml(t.logCoreEnabled || 'Save core logs')}</span>
                        <span class="ios-switch">
                            <input type="checkbox" id="log-core-toggle" ${logCoreEnabled ? 'checked' : ''} aria-labelledby="log-core-label">
                            <span class="switch-slider"></span>
                        </span>
                    </label>
                </div>

                <div class="h-px bg-[var(--zephyr-bg-muted)]"></div>

                <div id="log-limits" class="grid grid-cols-2 gap-3">
                    <div class="flex flex-col gap-1.5">
                        <label for="log-retention-days" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.logRetentionDays || 'Keep for')}</label>
                        <div class="input-unit">
                            <input id="log-retention-days" type="number" min="1" max="30" value="${retentionDays}" class="form-control form-control-md form-control-mono">
                            <span class="input-unit-label">${escapeHtml(t.logDaysUnit || 'days')}</span>
                        </div>
                    </div>
                    <div class="flex flex-col gap-1.5">
                        <label for="log-max-file-mb" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.logMaxFileMb || 'Max file size')}</label>
                        <div class="input-unit">
                            <input id="log-max-file-mb" type="number" min="1" max="500" value="${maxFileMb}" class="form-control form-control-md form-control-mono">
                            <span class="input-unit-label">${escapeHtml(t.logMbUnit || 'MB')}</span>
                        </div>
                    </div>
                </div>

                <div class="flex justify-end pt-1">
                    <button type="button" id="log-modal-done" class="btn-primary">${escapeHtml(t.done || 'Done')}</button>
                </div>
            </div>
        `;

        document.body.appendChild(modal);
        document.body.style.overflow = 'hidden';

        dialogEnter(modal.querySelector('.glass-card'));

        const closeModal = () => {
            logTrap.deactivate();
            document.body.style.overflow = '';
            const panel = modal.querySelector('.glass-card');
            if (panel instanceof HTMLElement) {
                dialogLeave(panel);
                setTimeout(() => modal.remove(), 150);
            } else {
                modal.remove();
            }
        };

        // Esc closes; Tab stays inside the dialog.
        // closeModal() releases it, whichever control closes the dialog.
        const logTrap = createFocusTrap(modal, { onEscape: () => closeModal() });
        _modalTraps.set(modal, logTrap);
        logTrap.activate();
        document.getElementById('log-modal-close')?.addEventListener('click', closeModal);
        modal.addEventListener('click', (e) => { if (e.target === modal) closeModal(); });
        document.getElementById('log-modal-done')?.addEventListener('click', closeModal);

        const retentionInput = /** @type {HTMLInputElement} */ (modal.querySelector('#log-retention-days'));
        const maxFileInput = /** @type {HTMLInputElement} */ (modal.querySelector('#log-max-file-mb'));
        const limits = modal.querySelector('#log-limits');

        // Toggle handlers. Retention and size apply to both files; they are dimmed when neither is saved.
        const appToggle = /** @type {HTMLInputElement} */ (modal.querySelector('#log-app-toggle'));
        const coreToggle = /** @type {HTMLInputElement} */ (modal.querySelector('#log-core-toggle'));
        const syncLimits = () => {
            const any = !!(appToggle?.checked || coreToggle?.checked);
            limits?.classList.toggle('opacity-50', !any);
            if (retentionInput) retentionInput.disabled = !any;
            if (maxFileInput) maxFileInput.disabled = !any;
        };
        syncLimits();

        /** @param {HTMLInputElement} toggle @param {string} field @param {'logAppEnabled'|'logCoreEnabled'} storeKey */
        const bindLogToggle = (toggle, field, storeKey) => {
            toggle.addEventListener('change', async () => {
                const current = (logFieldSequences.get(field) ?? 0) + 1;
                logFieldSequences.set(field, current);
                const wanted = toggle.checked;
                pendingLogToggles.set(field, wanted);
                syncLimits();
                try {
                    await saveSettingsChecked({ [field]: wanted });
                    // Keep the shared saved value equal to the last accepted write;
                    // pending choices are tracked separately across dialog instances.
                    appStore.set(storeKey, wanted);
                } catch (error) {
                    settingsLogger.error('[log-settings] Failed to save:', error);
                    showNotification(getT().saveFailed || 'Save failed', 'error');
                } finally {
                    if (current === logFieldSequences.get(field)) {
                        pendingLogToggles.delete(field);
                        const activeToggle = /** @type {HTMLInputElement|null} */ (document.getElementById(toggle.id));
                        if (activeToggle) {
                            activeToggle.checked = Boolean(appStore.get(storeKey));
                            activeToggle.dispatchEvent(new Event('log-toggle-saved'));
                        }
                    }
                }
            });
            toggle.addEventListener('log-toggle-saved', syncLimits);
        };
        bindLogToggle(appToggle, 'log_app_enabled', 'logAppEnabled');
        bindLogToggle(coreToggle, 'log_core_enabled', 'logCoreEnabled');

        // Patch only the field actually edited, including after this dialog closes.
        /** @param {HTMLInputElement} input @param {string} field @param {'logRetentionDays'|'logMaxFileMb'} storeKey @param {number} fallback @param {number} max */
        const bindLogLimit = (input, field, storeKey, fallback, max) => {
            const save = debounce(async (/** @type {number} */ scheduledAt, /** @type {number} */ sequence) => {
                if (!logLimitSaveCurrent(scheduledAt, field, sequence)) return;
                const text = input.value;
                let value = input.valueAsNumber;
                if (!Number.isFinite(value) || value < 1) value = fallback;
                value = Math.min(max, Math.floor(value));
                try {
                    await saveSettingsChecked({ [field]: value }, () => logLimitSaveCurrent(scheduledAt, field, sequence));
                    if (!logLimitSaveCurrent(scheduledAt, field, sequence)) return;
                    appStore.set(storeKey, value);
                    if (sequence === logFieldSequences.get(field)) {
                        if (input.value === text) input.value = String(value);
                        const activeInput = /** @type {HTMLInputElement|null} */ (document.getElementById(input.id));
                        if (activeInput) activeInput.value = String(value);
                    }
                } catch (err) {
                    settingsLogger.error('[log-settings] Failed to save:', err);
                    showNotification(getT().saveFailed || 'Save failed', 'error');
                    if (logLimitSaveCurrent(scheduledAt, field, sequence) && sequence === logFieldSequences.get(field)) {
                        const activeInput = /** @type {HTMLInputElement|null} */ (document.getElementById(input.id));
                        if (activeInput) activeInput.value = String(appStore.get(storeKey) ?? fallback);
                    }
                }
            }, 500);
            input.addEventListener('input', () => {
                const sequence = (logFieldSequences.get(field) ?? 0) + 1;
                logFieldSequences.set(field, sequence);
                save(logSettingsResetEpoch, sequence);
            });
        };
        bindLogLimit(retentionInput, 'log_retention_days', 'logRetentionDays', 3, 30);
        bindLogLimit(maxFileInput, 'log_max_file_mb', 'logMaxFileMb', 50, 500);
    });

    // --- Export Modal (export button) ---
    exportBtn?.addEventListener('click', () => {
        dropOpenModal('log-export-modal');

        const t = getT();
        /** "INFO and above"; FATAL and TRACE read fine on their own. */
        const levelLabel = (/** @type {string} */ lv) => escapeHtml(
            lv === 'FATAL' ? lv : String(t.logLevelAndAbove || '@@level@@ and above').replace('@@level@@', lv));
        const formatDate = (/** @type {Date} */ date) => {
            const yyyy = date.getFullYear();
            const mm = String(date.getMonth() + 1).padStart(2, '0');
            const dd = String(date.getDate()).padStart(2, '0');
            return `${yyyy}-${mm}-${dd}`;
        };
        const today = formatDate(new Date());
        const threeDaysAgoDate = new Date();
        threeDaysAgoDate.setDate(threeDaysAgoDate.getDate() - 3);
        const threeDaysAgo = formatDate(threeDaysAgoDate);

        const modal = document.createElement('div');
        modal.id = 'log-export-modal';
        modal.className = 'fixed inset-0 z-[var(--z-modal)] flex items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md';
        // eslint-disable-next-line no-unsanitized/property -- i18n translation keys escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        modal.innerHTML = `
            <div class="glass-card dialog-card w-[480px] p-6 space-y-4" role="dialog" aria-modal="true" aria-labelledby="log-export-title">
                <div class="flex items-center justify-between">
                    <h3 id="log-export-title" class="dialog-title">${escapeHtml(t.logExportTitle || 'Export Logs')}</h3>
                    <button type="button" id="log-export-modal-close" class="dialog-close" aria-label="${escapeHtml(t.close || 'Close')}">
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 6L6 18M6 6l12 12"/></svg>
                    </button>
                </div>

                <p class="text-xs text-[var(--text-muted)]">${escapeHtml(t.logExportSummary)}</p>
                <div class="grid grid-cols-2 gap-2">
                    <div class="flex flex-col gap-1">
                        <label for="log-export-from" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.logExportFrom || 'From')}</label>
                        <input id="log-export-from" type="date" value="${threeDaysAgo}" class="form-control form-control-md form-control-mono">
                    </div>
                    <div class="flex flex-col gap-1">
                        <label for="log-export-to" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.logExportTo || 'To')}</label>
                        <input id="log-export-to" type="date" value="${today}" class="form-control form-control-md form-control-mono">
                    </div>
                </div>

                <div class="flex flex-col gap-1">
                    <span class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.logExportLevel || 'Minimum level')}</span>
                    <div id="log-level-wrap" class="relative w-full">
                        <button id="log-level-trigger" type="button" class="select-common w-full flex items-center justify-between">
                            <span id="log-level-label">${levelLabel('INFO')}</span>
                            <svg class="dropdown-arrow w-3.5 h-3.5 text-[var(--text-muted)] transition-transform duration-[var(--zephyr-time-micro)]" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
                                <path d="m6 9 6 6 6-6"></path>
                            </svg>
                        </button>
                        <div id="log-level-menu" class="hidden absolute inset-inline-0 top-[calc(100%+8px)] w-full rounded-lg border border-[var(--zephyr-border-default)] bg-[var(--zephyr-bg-elevated)] shadow-2xl z-30">
                            <div class="menu-scroll">
                                <button type="button" data-value="fatal" class="w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors">${levelLabel('FATAL')}</button>
                                <button type="button" data-value="error" class="w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors">${levelLabel('ERROR')}</button>
                                <button type="button" data-value="warn" class="w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors">${levelLabel('WARN')}</button>
                                <button type="button" data-value="info" class="w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors">${levelLabel('INFO')}</button>
                                <button type="button" data-value="debug" class="w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors">${levelLabel('DEBUG')}</button>
                                <button type="button" data-value="trace" class="w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors">${levelLabel('TRACE')}</button>
                            </div>
                        </div>
                        <select id="log-export-level" class="hidden">
                            <option value="fatal">${levelLabel('FATAL')}</option>
                            <option value="error">${levelLabel('ERROR')}</option>
                            <option value="warn">${levelLabel('WARN')}</option>
                            <option value="info" selected>${levelLabel('INFO')}</option>
                            <option value="debug">${levelLabel('DEBUG')}</option>
                            <option value="trace">${levelLabel('TRACE')}</option>
                        </select>
                    </div>
                </div>

                <div class="flex flex-col gap-1.5">
                    <span class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.logExportContent || 'Include')}</span>
                    <div class="seg-tabs seg-tabs-lg w-full" role="radiogroup" aria-label="${escapeHtml(t.logExportContent || 'Include')}">
                        <button type="button" role="radio" aria-checked="false" data-log-type="app" class="seg-tab flex-1 justify-center">${escapeHtml(t.logAppTab || 'App logs')}</button>
                        <button type="button" role="radio" aria-checked="false" data-log-type="core" class="seg-tab flex-1 justify-center">${escapeHtml(t.logCoreTab || 'Core logs')}</button>
                        <button type="button" role="radio" aria-checked="true" data-log-type="all" class="seg-tab active flex-1 justify-center">${escapeHtml(t.logExportBoth || 'Both')}</button>
                    </div>
                </div>
                <div class="flex items-center justify-between pt-2">
                    <button type="button" id="log-open-folder" class="row-action ms-[-10px]">${escapeHtml(t.logOpenFolder || 'Open Log Folder')}</button>
                    <button type="button" id="log-export-go" class="btn-primary">${escapeHtml(t.logExport || 'Export')}</button>
                </div>
            </div>
        `;

        document.body.appendChild(modal);
        document.body.style.overflow = 'hidden';

        dialogEnter(modal.querySelector('.glass-card'));

        const closeModal = () => {
            exportTrap.deactivate();
            document.body.style.overflow = '';
            const panel = modal.querySelector('.glass-card');
            if (panel instanceof HTMLElement) {
                dialogLeave(panel);
                setTimeout(() => modal.remove(), 150);
            } else {
                modal.remove();
            }
        };

        // closeModal() releases it, whichever control closes the dialog.
        // An open level menu is portalled to <body>: Escape closes it first, not the dialog.
        const exportTrap = createFocusTrap(modal, {
            onEscape: () => closeModal(),
            passEscape: () => {
                const menu = document.getElementById('log-level-menu');
                return !!menu && !menu.classList.contains('hidden');
            },
        });
        _modalTraps.set(modal, exportTrap);
        exportTrap.activate();
        document.getElementById('log-export-modal-close')?.addEventListener('click', closeModal);
        modal.addEventListener('click', (e) => { if (e.target === modal) closeModal(); });

        // Prevent wheel scroll from propagating to the background page
        const glassCard = modal.querySelector('.glass-card');
        glassCard?.addEventListener('wheel', (e) => {
            e.stopPropagation();
        }, { passive: true });

        // Initialize custom dropdown for severity level
        initCustomDropdown({
            wrapId: 'log-level-wrap',
            triggerId: 'log-level-trigger',
            menuId: 'log-level-menu',
            labelId: 'log-level-label',
            selectId: 'log-export-level',
        });

        // Prevent wheel scroll from propagating to the background page
        const levelMenu = modal.querySelector('#log-level-menu');
        levelMenu?.addEventListener('wheel', (e) => {
            e.stopPropagation();
        }, { passive: true });

        // Export handlers — run as un-awaited IIFE to avoid blocking the UI
        const doExport = (/** @type {string} */ logType) => {
            const from = /** @type {HTMLInputElement} */ (modal.querySelector('#log-export-from'))?.value || threeDaysAgo;
            const to = /** @type {HTMLInputElement} */ (modal.querySelector('#log-export-to'))?.value || today;
            const level = /** @type {HTMLSelectElement} */ (modal.querySelector('#log-export-level'))?.value || null;
            void (async () => {
                try {
                    showNotification(t.logExporting || 'Exporting logs...');
                    await invoke(COMMANDS.EXPORT_LOGS, {
                        logType,
                        fromDate: from,
                        toDate: to,
                        level: level || null,
                    });
                    showNotification(t.logExportSuccess || 'Export completed', 'success');
                } catch (err) {
                    settingsLogger.error('[log-settings] Export failed:', err);
                    showNotification((err ?? 'Export failed').toString(), 'error');
                }
            })();
        };

        /** @type {string} */
        let logType = 'all';
        const typeButtons = /** @type {HTMLElement[]} */ (Array.from(modal.querySelectorAll('[data-log-type]')));
        typeButtons.forEach((b) => b.addEventListener('click', () => {
            logType = b.dataset.logType || 'all';
            typeButtons.forEach((x) => {
                const on = x === b;
                x.classList.toggle('active', on);
                x.setAttribute('aria-checked', String(on));
            });
        }));
        modal.querySelector('#log-export-go')?.addEventListener('click', () => doExport(logType));

        modal.querySelector('#log-open-folder')?.addEventListener('click', async () => {
            try {
                await invoke(COMMANDS.OPEN_LOG_FOLDER);
            } catch (err) {
                settingsLogger.error('[log-settings] Failed to open folder:', err);
            }
        });
    });
}

// ---------------------------------------------------------------------------
// Third-party licenses viewer (About section). The texts are embedded in the
// backend (get_third_party_licenses) from the same file that ships as a
// package resource, so what the user reads here is byte-identical to the
// THIRD-PARTY-LICENSES.txt installed with the app.
// ---------------------------------------------------------------------------
function initLicensesModal() {
    const viewBtn = document.getElementById('view-licenses-btn');
    if (!viewBtn) return;

    viewBtn.addEventListener('click', async () => {
        dropOpenModal('licenses-modal');

        const t = /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};

        const modal = document.createElement('div');
        modal.id = 'licenses-modal';
        modal.className = 'fixed inset-0 z-[var(--z-modal)] flex items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md p-4';
        // eslint-disable-next-line no-unsanitized/property -- title/close labels escaped via escapeHtml(); the license body is set via textContent, never innerHTML // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        modal.innerHTML = `
            <div class="glass-card dialog-card flex max-h-full w-[min(760px,92vw)] flex-col gap-4 p-6" role="dialog" aria-modal="true" aria-labelledby="licenses-modal-title">
                <div class="flex shrink-0 items-center justify-between">
                    <h3 id="licenses-modal-title" class="dialog-title">${escapeHtml(t.thirdPartyLicenses || 'Third-party Licenses')}</h3>
                    <button type="button" id="licenses-modal-close" class="dialog-close" aria-label="${escapeHtml(t.close || 'Close')}">
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 6L6 18M6 6l12 12"/></svg>
                    </button>
                </div>
                <pre id="licenses-modal-body" tabindex="0" aria-labelledby="licenses-modal-title" class="select-text max-h-[65vh] min-h-0 flex-1 overflow-auto whitespace-pre-wrap break-words font-mono text-xs leading-relaxed text-[var(--text-secondary)]"></pre>
                <div class="flex shrink-0 justify-end pt-1">
                    <button type="button" id="licenses-modal-done" class="btn-primary">${escapeHtml(t.done || 'Done')}</button>
                </div>
            </div>
        `;

        document.body.appendChild(modal);
        document.body.style.overflow = 'hidden';

        dialogEnter(modal.querySelector('.glass-card'));

        const closeModal = () => {
            trap.deactivate();
            document.body.style.overflow = '';
            const panel = modal.querySelector('.glass-card');
            if (panel instanceof HTMLElement) {
                dialogLeave(panel);
                setTimeout(() => modal.remove(), 150);
            } else {
                modal.remove();
            }
        };

        const trap = createFocusTrap(modal, { onEscape: () => closeModal() });
        _modalTraps.set(modal, trap);
        trap.activate();
        document.getElementById('licenses-modal-close')?.addEventListener('click', closeModal);
        // Only a press that starts on the backdrop counts as a backdrop
        // click: dragging a text selection out of the panel and releasing
        // over the backdrop must not dismiss the viewer.
        let pressStartedOnBackdrop = false;
        modal.addEventListener('pointerdown', (e) => { pressStartedOnBackdrop = e.target === modal; });
        modal.addEventListener('click', (e) => { if (e.target === modal && pressStartedOnBackdrop) closeModal(); });
        document.getElementById('licenses-modal-done')?.addEventListener('click', closeModal);

        const body = modal.querySelector('#licenses-modal-body');
        try {
            const text = await invoke(COMMANDS.GET_THIRD_PARTY_LICENSES);
            if (body) body.textContent = typeof text === 'string' ? text : String(text ?? '');
        } catch (err) {
            settingsLogger.error('[licenses] Failed to load license texts:', err);
            if (body) body.textContent = t.thirdPartyLicensesLoadFailed || 'Failed to load the license texts.';
        }
    });
}

//  initFakeClient
// ---------------------------------------------------------------------------
function initFakeClient() {
    const toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-fake-client'));
    const optionsContainer = document.getElementById('fake-client-options');
    const select = /** @type {HTMLSelectElement} */ (document.getElementById('fake-client-select'));
    const customContainer = document.getElementById('fake-client-custom-container');
    const customInput = /** @type {HTMLInputElement} */ (document.getElementById('fake-client-custom'));
    const spinner = document.getElementById('fake-client-spinner');

    if (!toggle || !optionsContainer || !select || !customInput) return;

    const storedEnabled = localStorage.getItem('fakeClientEnabled');
    const savedEnabled = storedEnabled === null ? true : storedEnabled === 'true';

    if (storedEnabled === null) {
        localStorage.setItem('fakeClientEnabled', 'true');
    }

    if (!localStorage.getItem('fakeClientType')) {
        localStorage.setItem('fakeClientType', 'clash-verge/1.6.0');
    }

    const savedType = localStorage.getItem('fakeClientType') || 'clash-verge/1.6.0';
    const savedCustom = localStorage.getItem('fakeClientCustom') || '';

    toggle.checked = savedEnabled;
    select.value = savedType;
    if (!select.value) select.value = 'custom';
    customInput.value = savedCustom;

    // Sync UA to backend on init so scheduler uses it from the start
    void syncUserAgentToBackend();

    // Owns the lookup: single in-flight request, exponential backoff on
    // failure/empty replies, and a bounded number of automatic retries.
    // Previously the `finally` re-entered updateVisibility() -> fetch, which
    // spun in a tight loop whenever the backend failed fast.
    // The versions the last lookup returned, so a restore that ran
    // after the lookup can re-apply them (see the reconcile callback
    // at the end of this function).
    /** @type {import('./settings/client-version-fetch.js').ClientVersions | null} */
    let lastFetchedVersions = null;
    const versionFetcher = createClientVersionFetcher({
        fetch: () => {
            spinner?.classList.remove('hidden');
            return invoke(COMMANDS.GET_LATEST_CLIENT_VERSIONS);
        },
        isValid: isValidClientVersions,
        onSuccess: (versions) => {
            lastFetchedVersions = versions;
            applyLatestVersions(versions);
        },
        onFailure: (err) => {
            settingsLogger.error('Failed to fetch latest client versions', err);
        },
        onSettled: () => {
            spinner?.classList.add('hidden');
            updateVisibility();
        },
    });
    registerCleanup(() => versionFetcher.dispose());

    const fakeClientDropdown = initCustomDropdown({
        wrapId: 'fake-client-select-wrap',
        triggerId: 'fake-client-trigger',
        menuId: 'fake-client-menu',
        labelId: 'fake-client-label',
        selectId: 'fake-client-select',
        /** @param {string} val */
        onChange: (val) => {
            localStorage.setItem('fakeClientType', val);
            noteUaUserEdit();
            updateVisibility();
            void syncUserAgentToBackend();
        },
    });

    /**
     * The fetched version for a restored preset, if the version lookup
     * already ran; null when it is still in flight or the value is not
     * a versioned preset.
     * @param {string} type
     * @returns {string|null}
     */
    function fetchedPresetVersion(type) {
        if (!lastFetchedVersions) return null;
        if (type.startsWith('clash-verge/')) return lastFetchedVersions.verge;
        if (type.startsWith('mihomo-party/')) return lastFetchedVersions.mihomo_party;
        if (type.startsWith('Flclash/')) return lastFetchedVersions.flclash;
        return null;
    }

    // A validation rejection rolls storage back to the last accepted
    // triple; the visible controls must follow it, or the toggle and the
    // type dropdown keep showing the rejected edit. setValue only moves
    // the select and its trigger label — it does not re-fire onChange,
    // so this cannot loop back into another sync.
    uaRollbackUI = ({ enabled, type, custom }) => {
        toggle.checked = enabled === null ? true : enabled === 'true';
        // The disabled triple carries no type, but the dropdown shows a
        // preset: use the one actually offered — once the version lookup
        // has run, the option carries the fetched version, not the 1.6.0
        // fallback, so writing the fallback would sync a UA the dropdown
        // no longer shows. Same lookup as the reset path.
        const vergeOpt = select?.querySelector('option[value^="clash-verge"]');
        const defaultType = vergeOpt
            ? /** @type {HTMLOptionElement} */ (vergeOpt).value
            : 'clash-verge/1.6.0';
        const restoredType = type || defaultType;
        if (type === null) {
            // The disabled triple carries no type, but the dropdown shows
            // the default preset: persist it, or re-enabling the toggle
            // later would sync a null UA while the UI still shows the
            // preset. (The not-offered branch below still overwrites this
            // with Custom when the preset itself is gone.)
            localStorage.setItem('fakeClientType', restoredType);
        }
        if (fakeClientDropdown) fakeClientDropdown.setValue(restoredType);
        else select.value = restoredType;
        let restoredCustom = custom ?? '';
        if (!select.value) {
            // The restored preset is no longer offered (a version fetch
            // replaced it with a newer version). Do not strand it as
            // custom text: the version refresh only upgrades stored
            // presets, so a stranded preset never updates again — and
            // the reloaded page keeps showing Custom for it.
            const fetchedVersion = fetchedPresetVersion(restoredType);
            if (fetchedVersion) {
                // The lookup already ran: the fetched version IS offered,
                // so restore straight to it — select and storage agree,
                // and the refresh keeps working.
                if (fakeClientDropdown) fakeClientDropdown.setValue(fetchedVersion);
                else select.value = fetchedVersion;
                localStorage.setItem('fakeClientType', fetchedVersion);
            } else if (
                restoredType.startsWith('clash-verge/') ||
                restoredType.startsWith('mihomo-party/') ||
                restoredType.startsWith('Flclash/')
            ) {
                // The lookup is still in flight: keep the preset type in
                // storage so the lookup upgrades it when it lands, and
                // carry the string as the custom text as before. The
                // dropdown shows Custom until then; a custom edit in
                // that short window is ignored, because the UA is read
                // from storage by type — the same trade-off the
                // stale-import reconcile already accepts.
                if (fakeClientDropdown) fakeClientDropdown.setValue('custom');
                else select.value = 'custom';
                localStorage.setItem('fakeClientType', restoredType);
                localStorage.setItem('fakeClientCustom', restoredType);
                restoredCustom = restoredType;
            } else {
                // Not a preset at all: showing Custom while storage
                // still holds the preset would leave later custom edits
                // ignored, because the UA is read from storage by type.
                // Keep the UA string itself unchanged by carrying it as
                // the custom text instead.
                if (fakeClientDropdown) fakeClientDropdown.setValue('custom');
                else select.value = 'custom';
                localStorage.setItem('fakeClientType', 'custom');
                localStorage.setItem('fakeClientCustom', restoredType);
                restoredCustom = restoredType;
            }
        }
        customInput.value = restoredCustom;
        // A restore re-enables the feature programmatically (Restore
        // Defaults, a validation rollback): it never fires the toggle's
        // change event, so the fresh retry budget the manual toggle
        // handler grants never runs. If the lookup already gave up
        // (paused after being switched off, or the failure budget
        // spent), the visibility refresh below would silently do
        // nothing and the dropdown would stay on the fallback version.
        // Give a restore the same fresh budget a manual re-enable gets.
        if (toggle.checked && (versionFetcher.state.paused || versionFetcher.state.failures >= DEFAULT_MAX_ATTEMPTS)) versionFetcher.retryNow();
        updateVisibility();
    };

    function updateVisibility() {
        if (toggle.checked) {
            /** @type {HTMLElement} */ (optionsContainer).classList.remove('max-h-0', 'opacity-0', 'overflow-hidden');
            /** @type {HTMLElement} */ (optionsContainer).classList.add('max-h-40', 'opacity-100');
            if (select.value === 'custom' && customContainer) {
                customContainer.classList.remove('hidden');
            } else if (customContainer) {
                customContainer.classList.add('hidden');
            }
            versionFetcher.request();
        } else {
            /** @type {HTMLElement} */ (optionsContainer).classList.remove('max-h-40', 'opacity-100');
            /** @type {HTMLElement} */ (optionsContainer).classList.add('max-h-0', 'opacity-0', 'overflow-hidden');
            // The feature is off, so no versions are needed: stop scheduled
            // retries too. This also covers a validation rollback that
            // restores the disabled state while a lookup is in flight.
            versionFetcher.pause();
            setTimeout(() => { if (customContainer) customContainer.classList.add('hidden'); }, 300);
        }
    }

    /**
     * Apply fetched client versions to the select, the custom dropdown menu
     * and the persisted selection.
     * @param {import('./settings/client-version-fetch.js').ClientVersions} versions
     */
    function applyLatestVersions(versions) {
        const vergeOpt = select.querySelector('option[value^="clash-verge"]');
        const partyOpt = select.querySelector('option[value^="mihomo-party"]');
        const flclashOpt = select.querySelector('option[value^="Flclash"]');

        if (vergeOpt) { /** @type {HTMLOptionElement} */ (vergeOpt).value = versions.verge; vergeOpt.textContent = `Clash Verge Rev (${versions.verge})`; }
        if (partyOpt) { /** @type {HTMLOptionElement} */ (partyOpt).value = versions.mihomo_party; partyOpt.textContent = `mihomo-party (${versions.mihomo_party})`; }
        if (flclashOpt) { /** @type {HTMLOptionElement} */ (flclashOpt).value = versions.flclash; flclashOpt.textContent = `Flclash (${versions.flclash})`; }

        const menu = document.getElementById('fake-client-menu');
        if (menu) {
            const vergeBtn = menu.querySelector('[data-value^="clash-verge"]');
            const partyBtn = menu.querySelector('[data-value^="mihomo-party"]');
            const flclashBtn = menu.querySelector('[data-value^="Flclash"]');
            if (vergeBtn) { vergeBtn.setAttribute('data-value', versions.verge); vergeBtn.textContent = `Clash Verge Rev (${versions.verge})`; vergeBtn.setAttribute('data-label', `Clash Verge Rev (${versions.verge})`); }
            if (partyBtn) { partyBtn.setAttribute('data-value', versions.mihomo_party); partyBtn.textContent = `mihomo-party (${versions.mihomo_party})`; partyBtn.setAttribute('data-label', `mihomo-party (${versions.mihomo_party})`); }
            if (flclashBtn) { flclashBtn.setAttribute('data-value', versions.flclash); flclashBtn.textContent = `Flclash (${versions.flclash})`; flclashBtn.setAttribute('data-label', `Flclash (${versions.flclash})`); }
        }

        // Read the current selection, not the init-time one: the user may
        // have switched preset (or picked Custom) while the lookup was
        // pending, and applying the stale preset would overwrite that
        // choice and sync the wrong UA to the backend.
        //
        // Capture the effective UA first: the init sync already ran
        // before this fetch finished, so syncing again when nothing
        // changed would repeat the same rejection — and its notice —
        // for an invalid stored value. Only a preset that actually
        // upgraded changes the value.
        const beforeUa = getSubscriptionUserAgent();
        const currentType = localStorage.getItem('fakeClientType') || 'clash-verge/1.6.0';
        if (currentType.startsWith('clash-verge')) {
            select.value = versions.verge;
            localStorage.setItem('fakeClientType', versions.verge);
        } else if (currentType.startsWith('mihomo-party')) {
            select.value = versions.mihomo_party;
            localStorage.setItem('fakeClientType', versions.mihomo_party);
        } else if (currentType.startsWith('Flclash')) {
            select.value = versions.flclash;
            localStorage.setItem('fakeClientType', versions.flclash);
        } else {
            select.value = currentType;
        }

        if (fakeClientDropdown) fakeClientDropdown.syncUI();
        if (getSubscriptionUserAgent() === beforeUa) {
            return;
        }
        // The init sync ran before this fetch finished, so the backend
        // still holds the old preset version: sync the replaced preset
        // now, or the scheduler keeps using the old UA until the next
        // manual change. Unless a stale-import marker is set: the stored
        // preset is the pre-import one, and the refreshed version is
        // equally stale — sending it would undo the import, and so would
        // the reloaded page's init sync once the value differs from the
        // marker. Refresh the marker to the new version instead, and
        // skip the sync; the import reconciliation reads the backend
        // value back on reload.
        if (sessionStorage.getItem('zephyr-stale-import-ua') !== null) {
            sessionStorage.setItem('zephyr-stale-import-ua', JSON.stringify(getSubscriptionUserAgent()));
            return;
        }
        void syncUserAgentToBackend();
    }

    toggle.addEventListener('change', () => {
        localStorage.setItem('fakeClientEnabled', toggle.checked.toString());
        noteUaUserEdit();
        // Re-enabling is an explicit user action: allow a fresh retry budget.
        if (toggle.checked) versionFetcher.retryNow();
        else versionFetcher.pause();
        updateVisibility();
        void syncUserAgentToBackend();
        if (!toggle.checked) {
            /** @type {any} */
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
            showNotification(t.fakeClientWarning || "Warning: Disabling this may cause incorrect config format from subscriptions.", "warning");
        }
    });

    customInput.addEventListener('input', () => {
        // The dropdown may show Custom while storage still holds a
        // preset: the version lookup is still in flight (or never
        // succeeded — the lookup gives up after its retry budget, and
        // nothing grants a new one until a toggle or a restore), and
        // the restored preset is carried as the custom text; a stored
        // preset the dropdown no longer offers shows Custom the same
        // way after a reload. The UA is read from storage by type, so
        // an edit typed here would be ignored — the sync would send
        // the preset instead. Claim the edit as custom first, so what
        // the user typed is what syncs; a lookup landing later leaves
        // a custom type alone.
        if (select.value === 'custom' && localStorage.getItem('fakeClientType') !== 'custom') {
            localStorage.setItem('fakeClientType', 'custom');
        }
        localStorage.setItem('fakeClientCustom', customInput.value);
        noteUaUserEdit();
        debouncedSyncUA();
    });

document.getElementById('fake-client-custom-paste-btn')?.addEventListener('click', (e) => {
    e.preventDefault();
    void pasteWithFeedback(customInput, showNotification, translations, appStore.get('currentLang') || 'en');
});

    if (savedEnabled) {
        optionsContainer.style.transition = 'none';
        updateVisibility();
        setTimeout(() => optionsContainer.style.transition = '', 50);
    }

    // A backup import may have left a stale-import marker (its UA could
    // not be read back): reconcile the stored triple from the backend so
    // the controls show the imported value instead of the pre-import
    // one. Runs last, after the rollback UI is registered, so the
    // restore refreshes the toggle and the preset select too.
    void reconcileStaleImportUa((triple) => {
        // The version lookup may have finished before the reconcile:
        // its results replaced the option values, so restoring the
        // imported preset (an older version) falls through to Custom
        // in the rollback UI — and the fetched version then never
        // applies, because the lookup is already done. Re-apply the
        // cached versions to the restored preset: the marker is
        // already cleared, so the upgraded preset syncs normally.
        // The restore may have stored the preset as a custom draft;
        // put the restored preset back first, or the re-apply would
        // read the draft and leave it there.
        if (!lastFetchedVersions || triple.enabled !== 'true' || !triple.type) return;
        if (localStorage.getItem('fakeClientType') === 'custom') localStorage.setItem('fakeClientType', triple.type);
        applyLatestVersions(lastFetchedVersions);
        // The restore substituted the fetched version for the imported
        // preset, but `applyLatestVersions` sees no change from the
        // already-upgraded storage value and skips its sync — so the
        // backend still holds the imported older version while storage
        // and the controls say the newer one. Sync the restored value
        // when it differs from the restored triple, like the rejection
        // rollback's follow-up sync does. Silent: the restore itself is
        // not an error to report.
        const restoredUa = getSubscriptionUserAgent();
        const targetUa = triple.type === 'custom' ? (triple.custom || null) : (triple.type || null);
        if (restoredUa !== targetUa) void syncUserAgentToBackend({ silent: true });
    });
}

/** @type {boolean} In-flight guard for home-mode switch. */
let _homeModeSwitchInFlight = false;
/**
 * The newest click made while a switch was saving: it runs once that one is saved.
 * @type {{ mode: 'minimal' | 'console', setUI: ((mode: string) => void)|undefined }|null}
 */
let _queuedHomeMode = null;
/**
 * Counts saved home-mode writes (a click's patch, a reset's snapshot), each
 * taken in the settings write queue: "Restore Defaults" shows the minimal
 * mode only when its own snapshot is still the last one saved.
 */
let _homeModeWrites = 0;
/** @type {string|null} The home mode the last of those writes saved. */
let _lastSavedHomeMode = null;

/**
 * Whether "Restore Defaults" should show the minimal mode it saved: only when
 * its snapshot is still the last write and no click is waiting to save.
 * @param {number} resetWrite the write count right after the reset's snapshot
 */
export function resetKeepsHomeMode(resetWrite) {
    return _homeModeWrites === resetWrite && !_homeModeSwitchInFlight;
}

/** For tests: the current home-mode write count. */
export function homeModeWritesForTests() {
    return _homeModeWrites;
}

/**
 * A click while a home-mode save runs: queued so the last click wins once
 * that save lands; clicking back to the mode being saved cancels the queue.
 * @param {'minimal' | 'console'} mode
 * @param {string} previous the mode being saved
 * @param {((mode: string) => void)|undefined} setHomeModeUI
 */
function queueHomeModeClick(mode, previous, setHomeModeUI) {
    const pending = _queuedHomeMode ? _queuedHomeMode.mode : previous;
    if (mode === pending) return;
    _queuedHomeMode = mode === previous ? null : { mode, setUI: setHomeModeUI };
    if (setHomeModeUI) setHomeModeUI(mode);
}

/**
 * A failed home-mode save: show what is on disk (the last saved mode, as a
 * reset saved before or while this click waited leaves its own, else the
 * mode loaded) and drop any click queued behind it.
 * @param {unknown} err
 * @param {string} previous
 * @param {((mode: string) => void)|undefined} setHomeModeUI
 */
function homeModeSaveFailed(err, previous, setHomeModeUI) {
    settingsLogger.error('Failed to save home_page_mode', err);
    const shown = _lastSavedHomeMode || previous;
    if (setHomeModeUI) setHomeModeUI(shown);
    appStore.set('homePageMode', shown);
    if (shown !== previous) Bus.emit(Events.HOME_PAGE_MODE_CHANGED, { mode: shown, previous });
    showNotification(toError(err).message, 'error');
    _queuedHomeMode = null;
}

/**
 * Switches the home page mode and executes persistence, cache invalidation, events, and width hint.
 * @param {'minimal' | 'console'} mode
 * @param {((mode: string) => void)|undefined} [setHomeModeUI]
 */
export async function switchHomePageMode(mode, setHomeModeUI) {
    const previous = appStore.get('homePageMode') || 'minimal';
    if (_homeModeSwitchInFlight) {
        queueHomeModeClick(mode, previous, setHomeModeUI);
        return;
    }
    if (mode === previous) return;
    _homeModeSwitchInFlight = true;
    if (setHomeModeUI) setHomeModeUI(mode);
    appStore.set('homePageMode', mode);
    try {
        // In the settings write queue, so a "Restore Defaults" snapshot saved
        // around it lands in a known order and reset can tell which came last.
        await queueSmartConfigWrite(async () => {
            await invoke(COMMANDS.PATCH_SETTINGS, { patch: { home_page_mode: mode } });
            _homeModeWrites += 1;
            _lastSavedHomeMode = mode;
        });
    } catch (err) {
        homeModeSaveFailed(err, previous, setHomeModeUI);
        throw err;
    } finally {
        _homeModeSwitchInFlight = false;
    }
    const queued = _queuedHomeMode;
    _queuedHomeMode = null;
    // Post-persistence side effects — failures here must not roll back the
    // already-successful persistence or show a misleading "Failed to save" toast.
    invalidateSettingsCache();
    Bus.emit(Events.HOME_PAGE_MODE_CHANGED, { mode, previous });
    if (mode === 'console') {
        checkConsoleWidthNotification();
    }
    if (queued) {
        // Starts (and marks itself in flight) before this returns.
        switchHomePageMode(queued.mode, queued.setUI).catch(() => { /* reported by that call */ });
    }
}

// ---------------------------------------------------------------------------
//  initSettings -- main entry point
// ---------------------------------------------------------------------------
/** Dependencies for the auto-switch, node scoring and scheduled test switches. */
function autoSwitchDeps() {
    return {
        getSmartConfig: () => prism.smartConfig(),
        saveSmartConfig: (/** @type {any} */ cfg) => prism.smartConfigSave(cfg),
        // Must reject on failure so the switch can report it and go back.
        saveSetting: saveSettingChecked,
        setStore: (/** @type {string} */ k, /** @type {any} */ v) => appStore.set(k, v),
        getStore: (/** @type {string} */ k) => appStore.get(k),
        startAutoTest: startSmartAutoTest,
        stopAutoTest: stopSmartAutoTest,
        onChanged: () => Bus.emit(Events.CONFIG_UPDATED),
        getFailoverPolicy: () => prism.failoverGetPolicy(),
        setFailoverPolicy: (/** @type {any} */ policy) => prism.failoverSetPolicy(policy),
        onRollbackFailed: (/** @type {unknown} */ err) => settingsLogger.error('[failover] Failed to undo the setting:', err),
    };
}

export async function initSettings() {
    initKernelStatus();
    registerCleanup(initKernelDiagnostics());
    registerCleanup(initKernelRefresh());
    registerCleanup(initNativeKernelAction());
    registerCleanup(initKernelExtensions());
    registerCleanup(initKernelPreferences());
    registerCleanup(initRoutedGroups());
    initSettingsNav();
    // Portable mode: hide unsupported options
    const isPortable = await invoke(COMMANDS.GET_PORTABLE_MODE);
    if (isPortable) {
        const autostartRow = document.getElementById('row-autostart');
        const clientUpdateRow = document.getElementById('row-client-update');
        if (autostartRow) autostartRow.style.display = 'none';
        if (clientUpdateRow) clientUpdateRow.style.display = 'none';
        // A search typed while the check was pending counted these rows: filter again.
        const search = document.getElementById('settings-search');
        if (search instanceof HTMLInputElement && search.value) search.dispatchEvent(new Event('input'));
    }
    // Flatpak: Flatpak updates the app, so the page offers no update of its
    // own (#1449). Unknown is treated as not Flatpak: the backend refuses a
    // client update in a Flatpak build either way.
    const isFlatpak = await invoke(COMMANDS.GET_FLATPAK_MODE).then((v) => v === true, () => false);

    const langSelect = /** @type {HTMLSelectElement} */ (document.getElementById('setting-lang'));
    const closeTrayToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-close-tray'));
    const lightweightModeToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-lightweight-mode'));
    const silentStartToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-silent-start'));
    const autoUpdateToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-auto-update'));
    const autoUpdateClientToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-auto-update-client'));
    const autostartToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-autostart'));
    const unifiedDelayToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-unified-delay'));
    const ipv6Toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-ipv6'));
    const allowLanToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-allow-lan'));
    const updateGeoBtn = document.getElementById('update-geo-btn');
    const addTunnelBtn = document.getElementById('add-tunnel-btn');
    const tunnelsList = document.getElementById('tunnels-list');
    const tunnelsEmpty = document.getElementById('tunnels-empty');
    /** @type {NodeListOf<HTMLElement>} */
    const themeCircles = document.querySelectorAll('[data-theme]');
    // The swatches are native <button>s, so Enter / Space already click them.
    const checkUpdateBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('check-update-btn'));
    const hideTimeoutToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-hide-timeout'));
    const failoverToggle = /** @type {HTMLInputElement|null} */ (document.getElementById('setting-failover'));
    const smartToggle = /** @type {HTMLInputElement|null} */ (document.getElementById('smart-toggle'));
    const autoTestToggle = /** @type {HTMLInputElement|null} */ (document.getElementById('smart-auto-test-toggle'));
    const encryptConfigsToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-encrypt-configs'));
    const portConfigBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('port-config-btn'));
    const portDisplay = /** @type {HTMLElement|null} */ (document.getElementById('current-port-display'));
    /** @type {number|null} */
    let portUnconfirmed = null;
    const versionText = document.getElementById('core-version-text');
    const configsList = document.getElementById('configs-list');
    const customArgsInput = /** @type {HTMLTextAreaElement} */ (document.getElementById('custom-args-input'));
    const applyArgsBtn = document.getElementById('apply-args-btn');
    const gotoAdvancedBtn = document.getElementById('btn-goto-advanced');
    const backSettingsBtn = document.getElementById('btn-back-settings');
    const customColorInput = /** @type {HTMLInputElement} */ (document.getElementById('custom-theme-color'));
    const opacitySlider = /** @type {HTMLInputElement} */ (document.getElementById('setting-opacity'));
    const opacityValText = document.getElementById('opacity-val-text');
    const restoreDefaultsBtn = document.getElementById('btn-restore-defaults');
    const openConfigFolderBtn = document.getElementById('open-config-folder-btn');
    const appMainContainer = document.getElementById('app-main-container');
    const themeModeContainer = document.getElementById('setting-theme-mode-container');
    /** @type {HTMLElement[]} */
    const themeModeButtons = Array.from(document.querySelectorAll('[data-theme-mode]'));
    const appTitleIcon = /** @type {HTMLImageElement} */ (document.getElementById('app-title-icon'));

    // ---- Forward declarations (used before their full definition below) ----
    /** @type {any[]} */
    let currentTunnels = [];
    /**
     * Bumped by every change of that switch (the switch itself, Restore Defaults): a
     * pending rollback or policy re-read started before it must not undo it.
     */
    const switchSeq = { failover: 0, smart: 0, autoTest: 0 };
    /** Whether the scoring switch's first value came from the engine (not a localStorage guess). */
    let smartKnown = false;
    /** Scoring changes clicked but not yet saved: an engine re-read must not undo them on screen. */
    let smartPending = 0;
    /** Scoring values received from the engine via SMART_ENABLED_SYNCED. */
    let smartSyncs = 0;
    /** Scheduled-test changes waiting in the write queue. */
    let autoTestPending = 0;
    /** Scheduled tests need scoring: the switch is unavailable (and off) while scoring is off. */
    const syncAutoTestAvailability = () => {
        if (!autoTestToggle) return;
        const smartOn = smartToggle?.checked ?? false;
        autoTestToggle.disabled = !smartOn;
        document.getElementById('row-smart-auto-test')?.classList.toggle('opacity-50', !smartOn);
        if (!smartOn) autoTestToggle.checked = false;
    };

    // ---- Subscription & Config management (delegated to settings/subscriptions.js) ----
    // Initialized early so renderConfigs is available for language dropdown and drag-drop listeners.
    const subApi = initSubscriptionSettings({
        subAddBtn: document.getElementById('add-sub-btn'),
        updateAllSubBtn: document.getElementById('update-all-sub-btn'),
        configsList,
    });
    const renderConfigs = subApi.renderConfigs;
    /** Store destroy for cleanup during settings reset/teardown. */
    const _destroySubscriptionSettings = subApi.destroy;
    if (typeof _destroySubscriptionSettings === 'function') {
        registerCleanup(_destroySubscriptionSettings);
    }

    // ---- Advanced settings navigation ----
    if (gotoAdvancedBtn) {
        gotoAdvancedBtn.onclick = () => {
            navigateTo('advanced');
        };
    }

    const privacyBtn = document.getElementById('view-privacy-btn');
    if (privacyBtn) {
        privacyBtn.onclick = () => {
            openUrl(PRIVACY_POLICY_URL).catch(err => {
                settingsLogger.warn('Failed to open the privacy policy', err);
                const text = /** @type {any} */ (translations)[appStore.get('currentLang')] || {};
                showNotification(text.updateFailed || 'Failed', 'error');
            });
        };
        privacyBtn.removeAttribute('disabled');
    }

    const gotoGithubBtn = document.getElementById('btn-goto-github');
    if (gotoGithubBtn) {
        gotoGithubBtn.onclick = (e) => {
            e.preventDefault();
            openUrl('https://github.com/Juwan-Hwang/Zephyr').catch(err => settingsLogger.warn('Failed to open GitHub page', err));
        };
    }

    if (backSettingsBtn) {
        backSettingsBtn.onclick = () => {
            navigateTo('settings');
        };
    }

    // ---- Custom args ----
document.getElementById('custom-args-paste-btn')?.addEventListener('click', (e) => {
    e.preventDefault();
    if (customArgsInput) {
        void pasteWithFeedback(customArgsInput, showNotification, translations, appStore.get('currentLang') || 'en');
    }
});

    if (applyArgsBtn) {
        applyArgsBtn.onclick = async () => {
            const argsStr = customArgsInput.value.trim();
            const customArgs = argsStr.split('\n').map(a => a.trim()).filter(Boolean);

            /** @type {any} */
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
            // Another network change holds the lock: say so before saving,
            // or the arguments would be saved but never reach the core.
            if (appStore.get('isNetworkUpdating')) {
                showNotification(t.updNetworkBusy || 'Another network change is in progress. Try again when it finishes.', 'warning');
                return;
            }
            showNotification(t.notifSavingAndRestarting || "Saving and restarting core...");
            try {
                // Saved under the lock: a change that takes it first refuses
                // this, instead of the arguments being saved but not applied.
                const recovery = await withPageBusy(async () => {
                    // Not restarted with arguments that were not saved: the next
                    // launch would start without them.
                    if (!(await save())) {
                        throw new Error(t.failedSaveSettings || 'Failed to save settings');
                    }
                    // Read back after the save, under the lock: the profile a
                    // switch that finished just before saved, and the arguments
                    // as saved (the box may have changed while the save waited).
                    /** @type {any} */
                    const settings = await invoke(COMMANDS.GET_SETTINGS);
                    const configPath = currentProfile(settings, 'config.yaml');
                    const savedArgs = Array.isArray(settings.custom_args) ? settings.custom_args : customArgs;
                    abortLatencyTests();
                    const coreResult = await restartCore(configPath, savedArgs);
                    // A fallback is said and saved, as after the other restarts.
                    await keepFallbackProfile(coreResult, configPath);
                    return postRestartRecovery(restartedProfile(coreResult, configPath));
                });
                if (recovery?.failed) {
                    showNotification(t.restartRecoveryWarn || 'The core restarted, but some proxy choices, patches or overrides couldn’t be restored.', 'warning');
                } else {
                    showNotification(t.notifRestartSuccess || "Core restarted", 'success');
                }
            } catch (err) {
                const error = toError(err);
                showNotification(error.toString(), 'error');
            }
        };
    }

    // ---- Language dropdown ----
    if (langSelect) {
        langSelect.value = appStore.get('currentLang');

        const langDropdown = initCustomDropdown({
            wrapId: 'setting-lang-wrap',
            triggerId: 'setting-lang-trigger',
            menuId: 'setting-lang-menu',
            labelId: 'setting-lang-label',
            selectId: 'setting-lang',
            optionAttr: 'data-lang-value',
            /** @param {string} value */
            onChange: (value) => {
                // Store first: setLanguage() applies translations synchronously
                // and emits I18N_APPLIED, whose listeners (e.g. the copy
                // feedback re-apply) read the language from appStore.
                const previous = appStore.get('currentLang');
                appStore.set('currentLang', value);
                try {
                    setLanguage(value);
                } catch (err) {
                    // The persist inside setLanguage failed (blocked or
                    // full localStorage): the DOM was never re-translated,
                    // so roll the store and the dropdown back — otherwise
                    // the store would claim the new language while the UI
                    // still shows the old one.
                    appStore.set('currentLang', previous);
                    __langDropdown?.setValue(previous);
                    settingsLogger.error('[language] Failed to switch language:', err);
                    const tr = /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};
                    showNotification(`${tr.saveFailed || 'Failed to save'}: ${toError(err).message}`, 'error');
                    return;
                }
                Bus.emit(Events.LANGUAGE_CHANGED, value);
                void renderConfigs();
            },
        });

        __langDropdown = langDropdown;
    }

    // ---- UI Scale buttons ----
    const UI_SCALES = [1, 1.1, 1.25, 1.5];
    const uiScaleContainer = document.getElementById('setting-ui-scale-container');
    const uiScaleButtons = document.querySelectorAll('.ui-scale-btn');
    const applyUiScale = (/** @type {number} */ scale) => {
        // Same sliding thumb as the theme / home-mode controls (ui/seg-control.js)
        selectSegment(uiScaleContainer, UI_SCALES.findIndex((s) => Math.abs(s - scale) < 0.001));
        // Apply scale via CSS custom property --ui-scale
        // The actual transform/size is handled by CSS on #app-main-container.
        // This avoids inline style conflicts with Tailwind classes and ensures
        // the scale is applied consistently on startup.
        document.documentElement.style.setProperty('--ui-scale', String(scale));
    };

    // Saves run one after another in click order and each one that succeeds is
    // applied in that order, so the UI always ends on the value that was saved
    // last (a failed newer click leaves the last saved scale showing).
    const uiScaleQueue = createSerialQueue();
    // A click saved before the settings below load wins over their older value.
    let uiScaleSaved = false;
    uiScaleButtons.forEach(btn => {
        btn.addEventListener('click', async () => {
            const scaleValue = parseInt(btn.id.replace('ui-scale-', '')) / 100;
            try {
                // The settings write queue first (as save() and the reset
                // take them): the DNS and subscription-order saves write a
                // whole settings snapshot there, and one read before this
                // click would otherwise save the old scale back.
                await queueSmartConfigWrite(() => uiScaleQueue.run(async () => {
                    await invoke(COMMANDS.SET_UI_SCALE, { scale: scaleValue });
                    uiScaleSaved = true;
                    applyUiScale(scaleValue);
                }));
            } catch (_e) {
                // silently ignore — non-critical
            }
        });
    });

    // An update that ended unseen in a page that has since been replaced.
    void showPendingUpdateNote();

    // ---- Load current settings ----
    /** @type {any} */
    const settings = await invoke(COMMANDS.GET_SETTINGS);

    // Sync global preferences to appStore immediately to prevent UI flicker
    // (these are loaded from settings.json before any async operations)
    if (settings.theme_mode && ['light', 'dark', 'auto'].includes(settings.theme_mode)) {
        appStore.set('currentThemeMode', settings.theme_mode);
    }
    if (settings.app_opacity != null) {
        const opacity = Number(settings.app_opacity);
        if (Number.isFinite(opacity)) {
            // Match the slider's real range [10, 100] and whole steps so the
            // startup paint agrees with the settings panel (see initThemeSettings).
            const clamped = Math.min(100, Math.max(10, Math.round(opacity))) / 100;
            document.documentElement.style.setProperty('--app-opacity', String(clamped));
        }
    }

    if (closeTrayToggle) closeTrayToggle.checked = settings.close_to_tray;
    if (lightweightModeToggle) lightweightModeToggle.checked = settings.lightweight_mode || false;
    if (silentStartToggle) silentStartToggle.checked = settings.silent_start || false;
    if (autoUpdateToggle) autoUpdateToggle.checked = settings.auto_update;
    if (autoUpdateClientToggle) autoUpdateClientToggle.checked = settings.auto_update_client || false;
    // After the stored value is shown, so the Flatpak state wins over it.
    if (isFlatpak) applyFlatpakUpdateUi();
    // Counts the switch's clicks and resets; a state read is shown only if
    // none came after it was sent.
    let autostartChanges = 0;
    // What the last change that went through left registered, superseded
    // ones included: a newer change that fails puts the choice back to it.
    let autostartConfirmed = !!settings.autostart;
    // What is registered with the OS as last read or changed: a newest
    // change that fails shows it again. Not the choice above, which can stay
    // on while the startup repair has not registered anything yet.
    let autostartRegistered = !!settings.autostart;
    if (autostartToggle && !isPortable) {
        // The saved choice first, then what is registered once it is read:
        // the read can wait on the startup migration and Task Scheduler, and
        // the rest of Settings must not wait with it. Saves of other settings
        // write settings.autostart, not the switch: only a click or a reset
        // changes the choice, so a registration the startup repair could not
        // make (read as off) or a save while the read is pending never turns
        // the repair off. A registration read as on is adopted as the choice.
        autostartToggle.checked = !!settings.autostart;
        const sentAt = autostartChanges;
        readAutoStartEnabled().then((enabled) => {
            if (autostartChanges !== sentAt) return;
            autostartToggle.checked = autostartRegistered = enabled;
            if (enabled) settings.autostart = autostartConfirmed = true;
        }, () => { /* unreadable: keep the saved choice */ });
    }
    if (hideTimeoutToggle) hideTimeoutToggle.checked = settings.hide_timeout_nodes || false;
    if (encryptConfigsToggle) encryptConfigsToggle.checked = settings.encrypt_configs || false;
    initWebrtcLeakProtection(Boolean(settings.webrtc_leak_protection));
    appStore.set('failoverEnabled', settings.failover_enabled || false);
    appStore.set('networkOptimAutoApply', settings.network_optim_auto_apply ?? false);
    appStore.set('encryptConfigs', settings.encrypt_configs || false);
    appStore.set('logAppEnabled', settings.log_app_enabled || false);
    appStore.set('logCoreEnabled', settings.log_core_enabled || false);
    appStore.set('logRetentionDays', settings.log_retention_days ?? 3);
    appStore.set('logMaxFileMb', settings.log_max_file_mb ?? 50);
    if (customArgsInput) customArgsInput.value = (settings.custom_args || []).join('\n');

    // Apply saved UI scale (unset means the default 100%)
    if (!uiScaleSaved) applyUiScale(settings.ui_scale > 0 ? settings.ui_scale : 1);

    // ---- Home page mode ----
    const homeModeContainer = document.getElementById('setting-home-mode-container');
    const homeModeButtons = document.querySelectorAll('[data-home-mode]');
    const HOME_MODES = ['minimal', 'console'];
    /** @param {string} mode */
    const setHomeModeUI = (mode) => selectSegment(homeModeContainer, HOME_MODES.indexOf(mode));
    const savedHomePageMode = settings.home_page_mode === 'console' ? 'console' : 'minimal';
    setHomeModeUI(savedHomePageMode);
    appStore.set('homePageMode', savedHomePageMode);
    _lastSavedHomeMode = savedHomePageMode;
    homeModeButtons.forEach((btn) => {
        btn.addEventListener('click', async () => {
            const mode = /** @type {HTMLElement} */ (btn).dataset.homeMode;
            if (!mode) return;
            try {
                await switchHomePageMode(/** @type {'minimal'|'console'} */ (mode), setHomeModeUI);
            } catch {
                // error handled inside switchHomePageMode
            }
        });
    });

    // ---- Latency test address + download speed test (settings/speed-settings.js) ----
    registerCleanup(initSpeedSettings());

    // ---- Theme + Opacity (delegated to settings/theme.js) ----
    const _themeApi = initThemeSettings({
        savedTheme: settings.theme,
        savedThemeMode: settings.theme_mode || null,
        savedOpacity: settings.app_opacity != null ? settings.app_opacity : null,
        appMainContainer,
        appTitleIcon,
        themeCircles,
        customColorInput,
        opacitySlider,
        opacityValText,
        themeModeContainer,
        themeModeButtons,
        save: async () => { await save(); },
    });

    // ---- Restore defaults ----
    if (restoreDefaultsBtn) {
        // One reset at a time: a second one would take the switch clicks the
        // first one held (and already saved) as still held, and keep them
        // over its own defaults.
        let resetRunning = false;
        restoreDefaultsBtn.onclick = async () => {
            if (resetRunning) return;
            resetRunning = true;
            try {
                await restoreDefaults();
            } finally {
                resetRunning = false;
            }
        };
        const restoreDefaults = async () => {
            /** @type {any} */
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
            const confirmed = await showConfirmModal(
                t.restoreDefaultsConfirmTitle || "Restore default settings?",
                t.restoreDefaultsConfirmLead || "This only resets the preferences on this page; you can change them again anytime.",
                {
                    danger: true,
                    confirmText: t.restoreDefaultsBtn || 'Restore defaults',
                    points: [
                        { tone: 'danger', label: t.restoreDefaultsResetsLabel || 'Resets: ', text: [t.restoreDefaultsResetsList, t.webrtcLeakProtection, t.sysProxyBypass, t.sysProxyBypassLocal, t.latencyTestUrl, t.speedTestSetting, t.speedTestFile, t.speedTestMaxSecs, t.showExitIp].filter(Boolean).join(', ') },
                        { tone: 'success', label: t.restoreDefaultsKeepsLabel || 'Keeps: ', text: t.restoreDefaultsKeepsList || '' },
                    ],
                }
            );
            if (!confirmed) return;
            // A startup click after confirming comes after the reset: it
            // decides autostart, and the reset leaves it alone.
            const autostartAtConfirm = autostartChanges;

            // A switch save still running would write its value after the
            // reset's own save and undo the reset: let those finish first,
            // and hold switch clicks made during the reset until it ends.
            const releaseCoreToggles = await pauseCoreToggles();

            // The reset saves the whole settings object: start from what is stored now,
            // not the copy read when the page loaded, so a setting changed since then
            // (and not reset here) is not reverted by the save.
            try {
                const fresh = await invoke(COMMANDS.GET_SETTINGS);
                if (fresh && typeof fresh === 'object') {
                    // The startup choice is this page's: a switch click since
                    // confirming may have set it with its save still on the way.
                    const autostartChoice = settings.autostart;
                    for (const k of Object.keys(settings)) delete settings[k];
                    Object.assign(settings, fresh);
                    if (autostartToggle && !isPortable) settings.autostart = autostartChoice;
                }
            } catch (err) {
                settingsLogger.warn('Failed to re-read settings before reset', err);
            }
            // The snapshot as read: the save below writes only what the reset
            // changed in it onto the settings stored by then.
            /** @type {Record<string, unknown>} */
            const resetBase = JSON.parse(JSON.stringify(settings));
            // Every key the reset sets: its value wins over one saved while the
            // reset ran, even when the snapshot already held that value.
            /** @type {Set<string>} */
            const resetKeys = new Set();
            /** @param {string} key @param {unknown} value */
            const resetTo = (key, value) => {
                settings[key] = value;
                resetKeys.add(key);
            };

            /** @type {string[]} */
            const errors = [];
            /** @type {string[]} */
            const successItems = [];

            /**
             * @param {string} name
             * @param {() => Promise<void>} operation
             * @returns {Promise<boolean>}
             */
            const trackResult = async (name, operation) => {
                try {
                    await operation();
                    successItems.push(name);
                    return true;
                } catch (err) {
                    const error = toError(err);
                    settingsLogger.error(`Failed to reset ${name}`, err);
                    errors.push(`${name}: ${error.message || err}`);
                    return false;
                }
            };

            const hosted = /^(win|mac)/i.test(navigator.platform) || /windows/i.test(navigator.userAgent);
            try {
                // The original host revision must still match the device
                // snapshot. Do this before changing ports, mode or DNS.
                if (hosted) {
                    const controller = new AbortController();
                    const abort = () => controller.abort();
                    window.addEventListener('pagehide', abort, { once: true });
                    const reset = await trackResult('tun_enabled', async () => {
                        if (appStore.get('isNetworkUpdating')) throw new Error('Network busy');
                        appStore.set('isNetworkUpdating', true);
                        try {
                            const handoff = await resetHostedTun(bundledWriteRun(), controller.signal);
                            appStore.set('isTunEnabled', false);
                            if (handoff) Bus.emit(Events.CORE_RESTARTED, { activeConfig: handoff.activeConfig, trafficUpdated: true, prepared: true, dnsOverlay: false });
                        } finally {
                            appStore.set('isNetworkUpdating', false);
                        }
                    });
                    window.removeEventListener('pagehide', abort);
                    if (!reset) {
                        showNotification(t.tunToggleFailed, 'error');
                        return;
                    }
                }
                if (closeTrayToggle) {
                    closeTrayToggle.checked = true;
                    resetTo('close_to_tray', true);
                }
                if (autoUpdateToggle) {
                    autoUpdateToggle.checked = false;
                    resetTo('auto_update', false);
                }
                if (autoUpdateClientToggle) {
                    autoUpdateClientToggle.checked = false;
                    resetTo('auto_update_client', false);
                }
                if (hideTimeoutToggle) {
                    const wasHideTimeoutEnabled = hideTimeoutToggle.checked;
                    hideTimeoutToggle.checked = false;
                    resetTo('hide_timeout_nodes', false);
                    if (wasHideTimeoutEnabled) {
                        hideTimeoutToggle.dispatchEvent(new Event('change'));
                    }
                }
                if (failoverToggle) {
                    failoverToggle.checked = false;
                    settings.failover_enabled = false;
                    const seq = ++switchSeq.failover;
                    if (!await trackResult('failover', () => applyFailover(false, autoSwitchDeps()))) {
                        // Not saved: applyFailover put the store back. Show and keep that
                        // (the settings save below writes this snapshot).
                        const stored = !!appStore.get('failoverEnabled');
                        settings.failover_enabled = stored;
                        // Shown as the normal path does: off while the Prism page has the policy off.
                        /** @type {any} */
                        let policy = null;
                        if (stored) {
                            try { policy = await prism.failoverGetPolicy(); } catch { /* unknown: follow the setting */ }
                        }
                        if (seq === switchSeq.failover) failoverToggle.checked = shownFailover(stored, policy);
                    }
                }
                if (smartToggle) {
                    // Scoring off also stops scheduled tests.
                    smartToggle.checked = false;
                    const seq = ++switchSeq.smart;
                    switchSeq.autoTest++;
                    syncAutoTestAvailability();
                    // A config re-read queued ahead of this must not show scoring on again.
                    smartPending++;
                    let saved;
                    try {
                        saved = await trackResult('smartScoring', () => applySmart(false, autoSwitchDeps()));
                    } finally {
                        smartPending--;
                    }
                    if (!saved) {
                        // Not saved: applySmart put scoring (and the scheduled tests it
                        // stopped) back. Show what is in effect now.
                        // If the engine can't be read now, what applySmart put back on
                        // screen is the best answer (localStorage may hold an old guess).
                        const restored = await queueSmartConfigWrite(async () => {
                            const read = await readSmartState({ getSmartConfig: () => prism.smartConfig() });
                            return read.known ? read.enabled : document.documentElement.style.getPropertyValue('--smart-enabled') === '1';
                        });
                        if (seq === switchSeq.smart) {
                            smartToggle.checked = restored;
                            syncAutoTestAvailability();
                            if (autoTestToggle && restored) autoTestToggle.checked = readAutoTestEnabled();
                        }
                    }
                }
                if (silentStartToggle) {
                    silentStartToggle.checked = false;
                    resetTo('silent_start', false);
                }
                if (customArgsInput) {
                    customArgsInput.value = '';
                    resetTo('custom_args', []);
                }

                if (autostartToggle && autostartChanges === autostartAtConfirm) {
                    const change = ++autostartChanges;
                    autostartToggle.checked = false;
                    // Portable builds have no autostart plugin (the control is
                    // hidden): nothing is registered, so there is nothing to undo.
                    if (isPortable) resetTo('autostart', false);
                    // The choice turns off only once the OS has: a save of
                    // another setting meanwhile must not store it early.
                    else if (!await trackResult('autostart', async () => {
                        await disableAutoStart();
                        autostartConfirmed = autostartRegistered = false;
                        if (autostartChanges === change) resetTo('autostart', false);
                    })) {
                        // Still registered with the OS: show and save what is in
                        // effect, as the switch itself does when this fails.
                        // Unreadable: the last registration known and the
                        // choice the last change that went through left, which
                        // a switch change landing before the reset may have set.
                        let still = autostartRegistered;
                        let choice = autostartConfirmed;
                        try { still = choice = await readAutoStartEnabled(); } catch { /* unreadable: keep the last known */ }
                        // A click after the reset decides the switch and the choice.
                        if (autostartChanges === change) {
                            autostartToggle.checked = autostartRegistered = still;
                            autostartConfirmed = choice;
                            resetTo('autostart', choice);
                        }
                    }
                }

                // What the core ran before the reset: shown again when the
                // core does not take the defaults.
                // Each with its click count once the default is shown: a
                // click after that decides what the switch shows.
                /** @type {Array<[HTMLInputElement, boolean, number, boolean, boolean|undefined]>} */
                const coreTogglesBefore = [];
                for (const [toggle, value] of /** @type {Array<[HTMLInputElement|null, boolean]>} */ ([
                    [unifiedDelayToggle, true], [ipv6Toggle, false], [allowLanToggle, false],
                ])) {
                    if (!toggle) continue;
                    // Keep a display fallback for a failed reset. An earlier
                    // unanswered save can still leave the running value unknown;
                    // the fallback must not become a confirmed applied record.
                    const before = coreToggleShownBeforeHeld(toggle);
                    // A click held since the reset began is saved once the
                    // reset is done: the switch keeps the user's choice.
                    const held = coreToggleClickedDuringReset(toggle);
                    if (!held) toggle.checked = value;
                    coreTogglesBefore.push([toggle, before, coreToggleMark(toggle).clicks, held, coreToggleApplied(toggle)]);
                }

                if (opacitySlider) {
                    // Drop any in-flight slider save so it can't overwrite the reset.
                    _themeApi.cancelPendingOpacity();
                    opacitySlider.value = '100';
                    opacitySlider.setAttribute('aria-valuetext', '100%');
                    resetTo('app_opacity', 100);
                    if (opacityValText) opacityValText.textContent = '100%';
                    document.documentElement.style.setProperty('--app-opacity', '1');
                    if (appMainContainer) appMainContainer.style.backgroundColor = '';
                    successItems.push('opacity');
                }

                /** What the core config reset returned: the profile holds the defaults on true or 'restart'. @type {boolean|'restart'|'partial'|'unconfirmed'} */
                let coreResetResult = false;
                let coreResetProfileSaved = false;
                let coreResetUnconfirmed = false;
                /** @type {string|null} */
                let coreResetProfile = null;
                await trackResult('coreConfig', async () => {
                    // After the tunnel saves already started, with new ones
                    // waiting until this one is done.
                    // Checked against the profile running now: the emptied
                    // tunnel list is that profile's.
                    // With the running profile not known, the empty list
                    // could not be checked against the profile it reaches:
                    // nothing is sent and the core settings count as not reset.
                    const resetProfile = await readRunningProfile();
                    coreResetProfile = resetProfile;
                    let resetGeneration = coreReplacements();
                    let resetRuntimeCurrent = () => true;
                    const result = await tunnelApi.saveAfterPending(() => {
                        resetGeneration = coreReplacements();
                        return resetProfile === null
                        ? Promise.resolve(/** @type {const} */ (false))
                        : saveConfigToCore({
                            'unified-delay': true,
                            ipv6: false,
                            'allow-lan': false,
                            tunnels: [],
                        }, resetProfile, false, (saved) => { coreResetProfileSaved = saved; }, (current) => { resetRuntimeCurrent = current; });
                    }, resetProfile);
                    // Empty the list only once the core took it; 'partial' (live, but the
                    // active profile still has the old values) also offers its retry row.
                    // A failed save leaves the list the core still runs.
                    if (tunnelApi.resetAfterSave(result)) currentTunnels = [];
                    coreResetResult = result;
                    coreResetUnconfirmed = result === 'unconfirmed';
                    // The core runs the defaults now ('partial' too: live, only the
                    // profile kept the old values): a switch click held during the
                    // reset whose save fails goes back to them, not to the value
                    // the switch showed before the reset. Not on 'restart': the
                    // files hold the defaults, but the core runs its old values
                    // until it restarts.
                    if ((result === true || result === 'partial') && resetGeneration === coreReplacements() && resetRuntimeCurrent()) {
                        if (unifiedDelayToggle) noteCoreToggleApplied(unifiedDelayToggle, true);
                        if (ipv6Toggle) noteCoreToggleApplied(ipv6Toggle, false);
                        if (allowLanToggle) noteCoreToggleApplied(allowLanToggle, false);
                    } else if (result === 'unconfirmed' && resetRuntimeCurrent()) {
                        for (const toggle of [unifiedDelayToggle, ipv6Toggle, allowLanToggle]) {
                            if (toggle) noteCoreToggleUnconfirmed(toggle, resetGeneration);
                        }
                    }
                    if (!result) {
                        // The core kept its values: the switches show them
                        // again, unless one was clicked meanwhile (also a
                        // click back to the default).
                        // A switch whose click was already held keeps the
                        // user's choice: its held save reads the switch.
                        // What the core last took wins over the value read at
                        // the start: an overlapping reset may have applied
                        // its defaults since.
                        for (const [toggle, before, clicksAtReset, held, appliedAtReset] of coreTogglesBefore) {
                            if (!held && coreToggleMark(toggle).clicks === clicksAtReset) {
                                const appliedNow = coreToggleApplied(toggle);
                                toggle.checked = appliedNow !== undefined && appliedNow !== appliedAtReset ? appliedNow : before;
                            }
                        }
                    }
                    if (!result || result === 'partial' || (result === 'unconfirmed' && !coreResetProfileSaved)) {
                        throw new Error(t.failedSaveSettings || 'Failed to save core settings');
                    }
                });

                const dnsToggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
                if (dnsToggle) {
                    // Apply after the core-config reload above, which replaces
                    // runtime DNS. Commit DNS preferences in that same queue
                    // entry so a later user toggle wins live and on disk.
                    await trackResult('dnsRewrite', resetDnsDefaults);
                }

                const fakeClientToggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-fake-client'));
                if (fakeClientToggle) {
                    fakeClientToggle.checked = true;
                    // Reset to the Clash Verge option that is actually
                    // offered: once the version lookup has run, the option
                    // carries the fetched version, not the 1.6.0 fallback,
                    // so writing the fallback would sync a UA the dropdown
                    // no longer shows. Refresh through the same restore
                    // path the rollback uses, so the dropdown label and
                    // the custom editor visibility follow the reset too.
                    const fakeClientSelect = /** @type {HTMLSelectElement} */ (document.getElementById('fake-client-select'));
                    const vergeOpt = fakeClientSelect?.querySelector('option[value^="clash-verge"]');
                    const resetType = vergeOpt
                        ? /** @type {HTMLOptionElement} */ (vergeOpt).value
                        : 'clash-verge/1.6.0';
                    restoreUATriple({ enabled: 'true', type: resetType, custom: null });
                    // A reset is an explicit rewrite, newer than the
                    // import: note it like a user edit, so an import in
                    // flight recognizes it instead of restoring over it.
                    uaEditTracker.noteEdit();
                    // The reset changed the fake-client triple without
                    // syncing it: the backend would keep the pre-reset UA
                    // for scheduled downloads, and `lastAcceptedUA` would
                    // still hold the pre-reset triple, so a later
                    // validation rejection would restore the pre-reset
                    // values and undo the reset. Sync now, and count the
                    // step as failed if the sync does not land — the
                    // controls would otherwise show the preset while
                    // scheduled downloads keep the old UA. Silent: the
                    // sync's own toast would duplicate the failure in
                    // the restore summary below, and its wording ("your
                    // edit is kept") does not fit a reset. An explicit
                    // reset is a deliberate overwrite, so it also
                    // bypasses the stale-import guard (an import whose
                    // UA could not be read back must not block it).
                    await trackResult('fakeClient', async () => {
                        // A superseded sync is not a success: the reset's
                        // own write did not land, because a newer edit is
                        // in flight (or still in the input debounce).
                        // Follow up with a sync of the current value and
                        // report THAT result: the follow-up sends whatever
                        // storage holds now — the reset value, or the
                        // user's newer choice — so the step only counts
                        // as failed if neither landed. Bounded: a user
                        // typing continuously keeps superseding, and the
                        // step must not wait forever.
                        let result = await syncUserAgentToBackend({ silent: true, ignoreStaleImport: true, clearCustomBaseline: true });
                        for (let attempt = 0; result === 'superseded' && attempt < 3; attempt += 1) {
                            // The follow-up carries the same clear-baseline
                            // intent: a preset or disabled send from the
                            // reset's own retry must also clear the
                            // pre-reset custom baseline, or a later
                            // rejected edit resurrects the cleared draft.
                            // A custom send is unaffected — the option is
                            // a no-op for it, its baseline is its own text
                            // — so a newer custom edit the follow-up sends
                            // is never cleared by mistake.
                            result = await syncUserAgentToBackend({ silent: true, ignoreStaleImport: true, clearCustomBaseline: true });
                        }
                        if (result !== 'ok') {
                            throw new Error(t.failedSaveSettings || 'Failed to save settings');
                        }
                    });
                }

                // Reset theme mode
                resetTo('theme_mode', 'auto');
                void _themeApi.setThemeMode('auto', false);
                successItems.push('themeMode');

                // Reset the proxy mode preference explicitly. A full-snapshot save
                // can no longer clear it: the backend keeps the authoritative mode
                // (`switch_mode` owns live changes) so a stale snapshot carrying
                // `mode: null` cannot revert a concurrent user choice. Clearing it
                // is therefore an explicit partial update, and the live core is
                // brought to the default through `switch_mode` below.

                await trackResult('mode', async () => {
                    // Live core and the stored preference, in one call, always.
                    // `switch_mode` with `clearPreference` sets the core to the
                    // default and clears the stored mode under the same
                    // `GLOBAL_MODE_LOCK` hold, so a mode the user picks
                    // concurrently cannot be erased by a separate settings patch.
                    // Switching to the mode the core is already on is a harmless
                    // no-op, so there is no need to read the live mode first.
                    // The backend picks the mode the next start runs without a
                    // preference (the profile's `mode:`, else `rule`) and
                    // returns it, so the live core and the next launch agree.
                    // Under the network lock, as a normal mode switch is: a core
                    // update or restart holding it must not have the mode changed
                    // while it stops and starts the core.
                    if (appStore.get('isNetworkUpdating')) {
                        throw new Error('A TUN or network change is already in progress');
                    }
                    const run = bundledWriteRun();
                    if (!run) throw new Error('Core controller is unavailable');
                    const generation = coreReplacements();
                    appStore.set('isNetworkUpdating', true);
                    /** @type {string} */
                    let defaultMode;
                    try {
                        defaultMode = await invoke(COMMANDS.SWITCH_MODE, { clearPreference: true, run });
                        if (generation !== coreReplacements() || !ownsWriteRun(run)) throw new Error('Core changed during mode reset');
                    } finally {
                        appStore.set('isNetworkUpdating', false);
                    }
                    invalidateSettingsCache();
                    updateModeUI(defaultMode);
                    // The buttons alone are not the mode: the store (console
                    // selector, tray menu) follows MODE_CHANGED.
                    Bus.emit(Events.MODE_CHANGED, defaultMode);
                });

                // Reset global preference overrides (injected into runtime YAML)
                resetTo('mixed_port', null);
                resetTo('socks_port', null);
                resetTo('http_port', null);
                resetTo('ipv6', null);
                resetTo('allow_lan', null);
                resetTo('unified_delay', null);

                localStorage.removeItem('appTheme');
                appStore.set('currentTheme', DEFAULT_THEME);
                resetTo('theme', DEFAULT_THEME);
                applyTheme(DEFAULT_THEME);
                document.querySelectorAll('.theme-btn').forEach(b => b.classList.remove('ring-2', 'ring-offset-2', 'ring-offset-[var(--zephyr-bg-secondary)]'));
                const defaultThemeBtn = document.querySelector('.theme-btn[data-theme="blue"]');
                if (defaultThemeBtn) {
                    defaultThemeBtn.classList.add('ring-2', 'ring-offset-2', 'ring-offset-[var(--zephyr-bg-secondary)]', 'ring-zinc-500');
                }
                successItems.push('themeColor');

                // In the switches' queue, then the scale buttons' queue (the
                // same order save() takes them): a pending auto-switch change
                // settles first (its store value may be a click that is about
                // to roll back), and a scale click saved meanwhile can't land
                // between this save and the scale it applies.
                // The home mode below follows the saved settings.
                let appSettingsSaved = false;
                // The TUN item's restart ran, but some recovery step failed.
                let recoveryFailed = false;
                let resetHomeWrite = -1;
                await trackResult('appSettings', () => queueSmartConfigWrite(() => uiScaleQueue.run(async () => {
                    resetTo('home_page_mode', 'minimal');
                    // Items the reset used to skip (the confirm says "all settings"):
                    resetTo('ui_scale', 1);
                    resetTo('lightweight_mode', false);
                    resetTo('copy_env_format', '');
                    resetTo('log_retention_days', 3);
                    resetTo('log_max_file_mb', 50);
                    // Latency test address, download test (off, its file and time) and the IP line (null: the default).
                    resetTo('latency_test_url', null);
                    resetTo('speed_test_url', null);
                    resetTo('speed_test_max_secs', null);
                    resetTo('show_exit_ip', false);
                    resetTo('speed_test_enabled', false);
                    // System proxy bypass list: no custom entries, local addresses skipped.
                    resetTo('sys_proxy_bypass', []);
                    resetTo('sys_proxy_bypass_local', null);
                    // Owned by the auto-switch switch: if it was turned on while the
                    // reset ran, this snapshot must not save it back off.
                    if (failoverToggle) resetTo('failover_enabled', !!appStore.get('failoverEnabled'));
                    // Patch only what this reset changed. Other settings keep
                    // concurrent writes made by the frontend or backend.
                    const forced = [...resetKeys];
                    // In the settings write queue: a switch saved just before
                    // (the IP line) lands first and is reset; one saved after
                    // lands after the reset.
                    const speedResetToken = speedSettingsResetToken();
                    await inSettingsSaveQueue(async () => {
                        const patch = resetChangesPatch(resetBase, settings, forced);
                        // The DNS and WebRTC queues already committed these independently.
                        delete patch.dns_rewrite_enabled;
                        delete patch.dns_nameservers;
                        delete patch.dns_fallbacks;
                        delete patch.webrtc_leak_protection;
                        const logSequencesAtReset = new Map(logFieldSequences);
                        await invoke(COMMANDS.PATCH_SETTINGS, { patch });
                        invalidateSettingsCache();
                        logSettingsResetEpoch++;
                        for (const field of ['log_retention_days', 'log_max_file_mb']) {
                            logLimitResetSequences.set(field, logSequencesAtReset.get(field) ?? 0);
                        }
                        const retention = /** @type {HTMLInputElement|null} */ (document.getElementById('log-retention-days'));
                        const maxSize = /** @type {HTMLInputElement|null} */ (document.getElementById('log-max-file-mb'));
                        if (retention && logFieldSequences.get('log_retention_days') === logSequencesAtReset.get('log_retention_days')) retention.value = '3';
                        if (maxSize && logFieldSequences.get('log_max_file_mb') === logSequencesAtReset.get('log_max_file_mb')) maxSize.value = '50';
                        // Before the queue advances, discard editor saves that
                        // captured values from before this successful reset.
                        afterSpeedSettingsReset(speedResetToken);
                    });
                    appSettingsSaved = true;
                    // The switches' preferences are cleared: a core started from
                    // now on runs what the profile holds, the defaults once the
                    // reset wrote them there, else a value not known here.
                    const profileHoldsDefaults = coreResetProfileSaved || coreResetResult === true || coreResetResult === 'restart';
                    for (const [toggle, value] of /** @type {Array<[HTMLInputElement|null, boolean]>} */ ([
                        [unifiedDelayToggle, true], [ipv6Toggle, false], [allowLanToggle, false],
                    ])) {
                        if (toggle) noteCoreTogglePersisted(toggle, profileHoldsDefaults ? value : undefined);
                    }
                    _homeModeWrites += 1;
                    _lastSavedHomeMode = 'minimal';
                    resetHomeWrite = _homeModeWrites;
                    // Saved: show the saved scale even if the patch below fails.
                    applyUiScale(1);
                    if (lightweightModeToggle) lightweightModeToggle.checked = false;
                    appStore.set('logRetentionDays', 3);
                    appStore.set('logMaxFileMb', 50);
                    // The atomic patch also updates the running log writers.
                })));
                invalidateSettingsCache();
                if (appSettingsSaved) {
                    // The bypass list went back to the default: show it, and
                    // hand it to a system proxy Zephyr has on; surface any
                    // re-apply failure in the reset summary without failing
                    // the already-committed settings write.
                    void bypassSetting.refresh();
                    await trackResult('sysProxyBypass', async () => {
                        await reapplySysProxyBypass();
                    });
                }
                // Runs after the global overrides above (`allow_lan`, `ipv6`,
                // `unified_delay`, ports) are cleared on disk so a WebRTC
                // reset rebuild does not re-apply pre-reset overrides into the
                // running core, and before `tun_enabled` so any subsequent
                // core restart also sees `webrtc_leak_protection: false`.
                if (document.getElementById('webrtc-leak-toggle')) {
                    await trackResult('webrtcLeakProtection', () => resetWebrtcLeakProtection({
                        allowRebuild: appSettingsSaved,
                    }));
                }
                // Runs after the snapshot above is saved: a TUN-off restart
                // rebuilds run_config.yaml from settings.json, so it must see
                // the reset ports/IPv6/LAN preferences, not the old ones.
                // `save_settings` keeps the backend's `tun_enabled`, so saving
                // first does not affect this item.
                //
                // Same for TUN: the backend keeps the authoritative value (the TUN
                // commands apply changes to the running core first), so a stale
                // snapshot cannot revert a concurrent toggle. Resetting it is an
                // explicit partial update.
                if (!hosted) await trackResult('tun_enabled', async () => {
                    // Live core first, then the stored preference — the same
                    // order the mode reset above uses, and for the same reason:
                    // clearing only the preference would leave the core routing
                    // through TUN while `settings.json` says the default, and
                    // macOS startup reads that flag to pick the TUN path.
                    //
                    // TUN is the case where I would rather not touch the live
                    // core: disabling it means a root restart, which on macOS
                    // raises the administrator dialog as a side effect of
                    // "Restore Defaults". Doing nothing is worse — it reports a
                    // reset that did not happen — so the core is disabled when it
                    // is actually on, and a failure is reported rather than
                    // swallowed.
                    // Read from the live core: `appStore` is a cache that
                    // `syncCoreConfig()` refreshes only when the core reports a
                    // `tun` block, so it can be stale.
                    //
                    // No fallback to the cache when the read fails: a stale
                    // `false` would clear the preference while the core keeps
                    // TUN on. A failed read only counts as "TUN off" when the
                    // backend confirms no core is running (uptime `null`);
                    // then there is no live TUN to disable and the stored
                    // preference must still be cleared, or the next start
                    // turns TUN back on. Any other failure fails this item.
                    // Serialize with the TUN toggle and Geo update for the
                    // whole item, the live read included: both restart the
                    // core under this lock, and a toggle that lands between
                    // the read and the preference clear below would have its
                    // freshly saved preference wiped while the core runs TUN.
                    if (appStore.get('isNetworkUpdating')) {
                        throw new Error('A TUN or network change is already in progress');
                    }
                    appStore.set('isNetworkUpdating', true);
                    try {
                        /** @type {any} */
                        let liveConfig = null;
                        try {
                            liveConfig = await getConfig();
                        } catch (err) {
                            // A failed uptime lookup must not mask the config error.
                            const uptime = await invoke(COMMANDS.GET_CORE_UPTIME).catch(() => undefined);
                            if (uptime !== null) throw err;
                        }
                        const tunOn = Boolean(liveConfig?.tun?.enable);
                        if (tunOn) {
                            await invoke(COMMANDS.DISABLE_CMD);
                            // `disable_tun_cmd` stops the root core on macOS and only
                            // rewrites `run_config.yaml` elsewhere — neither leaves
                            // the core running without TUN. Without this the reset
                            // would report success with no core at all (macOS) or
                            // with TUN still active (Windows/Linux). This mirrors the
                            // TUN toggle in tun.js: disable, then bring the core
                            // back up on the updated config.
                            //
                            // TUN is off from here on, so the store is updated
                            // before the restart: a failed restart is then reported
                            // as itself instead of leaving the toggle showing TUN on.
                            //
                            // The preference is cleared only *after* the restart:
                            // `DISABLE_CMD` recorded `false`, and clearing it first
                            // would let a profile with `tun.enable: true` bring TUN
                            // straight back on this restart. Cleared afterwards, the
                            // next start follows the profile, which is the default.
                            appStore.set('isTunEnabled', false);
                            let clearErr = null;
                            try {
                                const afterDisable = await invoke(COMMANDS.GET_SETTINGS);
                                const configName = currentProfile(afterDisable, 'config.yaml');
                                // The stored arguments, as for every other restart:
                                // the reset snapshot is saved only when its save
                                // above succeeded.
                                const coreResult = await restartCore(configName, afterDisable?.custom_args || []);
                                if (coreResetProfileSaved && coreResetProfile !== null && coreResult
                                    && 'active_config' in coreResult && (coreResult.active_config ?? '') === coreResetProfile) {
                                    coreResetUnconfirmed = false;
                                }
                                // The core can fall back to another profile, or to
                                // the minimal config: say so, save the one it runs
                                // (the next launch must not retry the rejected
                                // file), and recover the one it loaded.
                                await keepFallbackProfile(coreResult, configName);
                                const recovery = await postRestartRecovery(restartedProfile(coreResult, configName));
                                if (recovery?.failed) recoveryFailed = true;
                            } finally {
                                // A failed preference write must not replace a
                                // restart error: that is the failure to report.
                                // After a successful restart it is reported below:
                                // `DISABLE_CMD` left `tun_enabled: false` stored,
                                // which is not the default.
                                await invoke(COMMANDS.PATCH_SETTINGS, { patch: { tun_enabled: null } })
                                    .catch((err) => {
                                        clearErr = err;
                                        settingsLogger.warn('[RestoreDefaults] could not clear tun_enabled', err);
                                    });
                                Bus.emit(Events.CONFIG_UPDATED);
                            }
                            if (clearErr) throw clearErr;
                            return;
                        }
                        // The live core has no TUN (or no core is running); the
                        // cached store may still say otherwise.
                        appStore.set('isTunEnabled', false);
                        await invoke(COMMANDS.PATCH_SETTINGS, { patch: { tun_enabled: null } });
                    } finally {
                        appStore.set('isNetworkUpdating', false);
                    }
                });

                // A home-mode click saved after the snapshot, or still
                // waiting to save, keeps its mode.
                if (appSettingsSaved && resetKeepsHomeMode(resetHomeWrite)) {
                    const previousHomeMode = appStore.get('homePageMode') || 'minimal';
                    appStore.set('homePageMode', 'minimal');
                    setHomeModeUI('minimal');
                    // Emit event so main.js switches the visible page if needed
                    if (previousHomeMode !== 'minimal') {
                        Bus.emit(Events.HOME_PAGE_MODE_CHANGED, { mode: 'minimal', previous: previousHomeMode });
                    }
                }

                // Re-render proxy list after settings are persisted
                const proxyContainer = document.getElementById('proxies-list');
                if (proxyContainer) proxyContainer.replaceChildren();
                Bus.emit(Events.CONFIG_UPDATED);

                if (coreResetUnconfirmed && !errors.some((error) => error.startsWith('coreConfig:'))) errors.push('coreConfig');
                if (errors.length > 0) {
                    showNotification(`${t.partialRestore || 'Some settings failed to restore'}: ${errors.join(', ')}`, "warning");
                } else if (!recoveryFailed) {
                    showNotification(t.settingsRestored || t.restoreDefaultsDesc || "Settings restored to default", "success");
                }
                if (recoveryFailed) {
                    showNotification(t.restartRecoveryWarn || 'The core restarted, but some proxy choices, patches or overrides couldn’t be restored.', 'warning');
                }
            } catch (err) {
                const error = toError(err);
                showNotification(`${t.restoreFailed || 'Failed to restore defaults'}: ${error.message || err}`, 'error');
            } finally {
                releaseCoreToggles();
            }
        };
    }

    // Theme color/mode/circles are handled by initThemeSettings above

    // ---- Settings persistence ----
    // Saves a full settings snapshot: run it in the switches' write queue, so an older
    // snapshot can never land after (and undo) a queued failover write, and in
    // the UI scale queue, so it can't read the old scale and save it back over a
    // scale click saved between its read and its write.
    function save() {
        return queueSmartConfigWrite(() => uiScaleQueue.run(saveNow));
    }
    /** @returns {Promise<boolean>} whether the settings were saved */
    async function saveNow() {
        try {
            // Only the fields this page owns, as a patch: a full snapshot read
            // first would put back the old value of any field another save
            // (a core switch's settings.json write) changed in between.
            /** @type {Record<string, any>} */
            const patch = {};
            if (closeTrayToggle) patch.close_to_tray = closeTrayToggle.checked;
            if (lightweightModeToggle) patch.lightweight_mode = lightweightModeToggle.checked;
            if (silentStartToggle) patch.silent_start = silentStartToggle.checked;
            if (autoUpdateToggle) patch.auto_update = autoUpdateToggle.checked;
            // Flatpak builds show the switch off and disabled: that says
            // nothing about the stored preference either.
            if (autoUpdateClientToggle && !isFlatpak) patch.auto_update_client = autoUpdateClientToggle.checked;
            // Portable builds never read or set autostart: the switch's
            // state there says nothing about the stored preference. Elsewhere
            // the choice, not the switch: the switch may show a registration
            // read that a click or reset has not confirmed.
            if (autostartToggle && !isPortable) patch.autostart = !!settings.autostart;
            if (hideTimeoutToggle) patch.hide_timeout_nodes = hideTimeoutToggle.checked;
            // Owned by the auto-switch switch (applyFailover keeps the store current; the
            // switch may show off only because the Prism page turned the policy off).
            if (failoverToggle) patch.failover_enabled = !!appStore.get('failoverEnabled');
            patch.theme = appStore.get('currentTheme');
            if (customArgsInput) patch.custom_args = customArgsInput.value.split('\n').map(a => a.trim()).filter(Boolean);
            await invoke(COMMANDS.PATCH_SETTINGS, { patch });
            invalidateSettingsCache();
            return true;
        } catch (err) {
            settingsLogger.error('Failed to save settings', err);
            return false;
        }
    }

    const syncLightweightState = () => {
        if (lightweightModeToggle && closeTrayToggle) {
            lightweightModeToggle.disabled = !closeTrayToggle.checked;
            lightweightModeToggle.closest('.flex')?.classList.toggle('opacity-50', !closeTrayToggle.checked);
            if (!closeTrayToggle.checked && lightweightModeToggle.checked) {
                lightweightModeToggle.checked = false;
            }
        }
    };
    closeTrayToggle?.addEventListener('change', () => {
        syncLightweightState();
        void save();
    });
    lightweightModeToggle?.addEventListener('change', save);
    silentStartToggle?.addEventListener('change', save);
    syncLightweightState();
    autoUpdateToggle?.addEventListener('change', async () => {
        await save();
        /** @type {any} */
        const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
        showNotification(t.requireAppRestart || "Changes saved. Restart the app to take effect.", "info");
    });
    hideTimeoutToggle?.addEventListener('change', async () => {
        await save();
        Bus.emit(Events.CONFIG_UPDATED);
    });
    autoUpdateClientToggle?.addEventListener('change', async () => {
        await save();
        /** @type {any} */
        const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
        showNotification(t.requireAppRestart || "Changes saved. Restart the app to take effect.", "info");
    });
    encryptConfigsToggle?.addEventListener('change', async () => {
        if (!encryptConfigsToggle) return;
        const enabled = encryptConfigsToggle.checked;
        const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
        const confirmMsg = enabled
            ? (t.encryptConfigsConfirmEnable || "Enabling encryption will immediately encrypt all existing config files. You will not be able to edit config files with an external editor. Continue?")
            : (t.encryptConfigsConfirmDisable || "Disabling encryption will immediately decrypt all config files to plaintext. Continue?");
        // The app's own confirm dialog instead of the browser's native confirm().
        const ok = await showConfirmModal(
            enabled ? (t.encryptConfigsConfirmEnableTitle || 'Encrypt config files?') : (t.encryptConfigsConfirmDisableTitle || 'Decrypt config files?'),
            confirmMsg,
            { danger: enabled, confirmText: enabled ? (t.encryptConfigsConfirmEnableBtn || 'Encrypt') : (t.encryptConfigsConfirmDisableBtn || 'Decrypt') },
        );
        if (!ok) {
            encryptConfigsToggle.checked = !enabled;
            return;
        }
        appStore.set('encryptConfigs', enabled);
        void (async () => {
            try {
                await invoke(COMMANDS.PATCH_SETTINGS, { patch: { encrypt_configs: enabled } });
                showNotification(
                    enabled
                        ? (t.encryptConfigsEnabled || "Config files encrypted")
                        : (t.encryptConfigsDisabled || "Config files decrypted"),
                    "info"
                );
            } catch (err) {
                encryptConfigsToggle.checked = !enabled;
                appStore.set('encryptConfigs', !enabled);
                showNotification(toError(err).message, "error");
            }
        })();
    });
    const notifySaveFailed = () => {
        const t = /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};
        showNotification(t.failedSaveSettings || 'Failed to save settings', 'error');
    };
    if (!isPortable) {
        autostartToggle?.addEventListener('change', async () => {
            if (!autostartToggle) return;
            const change = ++autostartChanges;
            const enabled = autostartToggle.checked;
            try {
                if (enabled) {
                    await enableAutoStart();
                } else {
                    await disableAutoStart();
                }
                autostartConfirmed = autostartRegistered = enabled;
                // A later click or reset was queued after this one and decides
                // the choice: this one finishing late must not overwrite it.
                if (autostartChanges !== change) return;
                settings.autostart = enabled;
                if (!(await save())) notifySaveFailed();
            } catch (err) {
                const error = toError(err);
                if (autostartChanges === change) {
                    // A failed command may still have changed part of the
                    // registration (disable removes the task and the Run
                    // entry separately): read what is in effect now.
                    try {
                        const now = await readAutoStartEnabled();
                        if (autostartChanges === change) autostartConfirmed = autostartRegistered = now;
                    } catch { /* unreadable: keep the last known state */ }
                }
                if (autostartChanges === change) {
                    // Not the opposite of this click: an earlier one it
                    // superseded may have failed too.
                    autostartToggle.checked = autostartRegistered;
                    // An earlier change this one superseded may have gone
                    // through: the choice follows what it left registered.
                    // A failed turn-on never drops a saved on, though: the
                    // user still wants it, and the next launch retries it.
                    if (!!settings.autostart !== autostartConfirmed && (autostartConfirmed || !enabled)) {
                        settings.autostart = autostartConfirmed;
                        if (!(await save())) notifySaveFailed();
                    }
                }
                showNotification(error.toString(), 'error');
            }
        });
    }

    // ---- Save config to core ----
    /**
     * @param {Record<string, any>} patch
     * @param {string|null} [expectProfile] the profile the patch was made for ('' for the
     *   minimal config); the backend refuses it once the core runs another one
     * @param {boolean} [restoreDns] false when Restore Defaults applies its own DNS next
     * @param {(saved: boolean) => void} [onProfileSaved] preserves persistence separately from runtime confirmation
     * @param {(current: () => boolean, retiredAccepted: boolean) => void} [onRuntimeCurrent] exposes native ordering to delayed display updates
     * @returns {Promise<boolean|'restart'|'partial'|'unconfirmed'>} true when hot-reloaded and saved
     *   everywhere; 'restart' when every file was saved and the core applies it after the
     *   restart notice already shown; 'partial' when the run config took the change but the
     *   active profile did not (warning already shown): the change is not kept in the
     *   profile, so callers must not treat it as saved; 'unconfirmed' when the core
     *   has not confirmed the change; false when it failed (also when
     *   neither the profile nor the core took it)
     */
    async function saveConfigToCore(patch, expectProfile = null, restoreDns = true, onProfileSaved = undefined, onRuntimeCurrent = undefined) {
        try {
            /** @type {any} */
            const result = await updateConfigThenSync(patch, {
                // With expectProfile the backend refuses the patch, saving
                // nothing, once the core runs another profile.
                update: (p) => invoke(COMMANDS.UPDATE_CONFIG, { patch: p, expectProfile }),
                sync: syncCoreConfig,
                onSyncError: (syncErr) => settingsLogger.warn('Config saved, but re-reading it from the core failed', syncErr),
            });

            // No result object (an old backend): treat as applied, as before.
            const outcome = result ? configUpdateOutcome(result) : 'applied';
            onRuntimeCurrent?.(() => result?.reload_retired !== true && configUpdateIsCurrent(result),
                result?.reload_retired === true && result?.retired_reload_accepted === true);
            onProfileSaved?.(result?.profile_saved === true || result?.files_saved === true);
            if (configUpdateIsCurrent(result) && (result?.hot_reload_success || result?.reload_unconfirmed)) {
                // Every full settings reload replaces the runtime DNS overlay.
                // Schedule restoration after confirmed reloads; do not await its
                // preference write while a settings save queue may be held here.
                Bus.emit(Events.CONFIG_UPDATED, {
                    reloaded: result.hot_reload_success === true,
                    restoreRuntime: result.reload_unconfirmed === true,
                    restoreDns,
                });
            }
            if (outcome === 'failed') {
                // Neither live nor kept in the profile: a failure, not a partial save.
                /** @type {any} */
                const t2 = /** @type {any} */ (translations)[appStore.get('currentLang')];
                showNotification(result?.message || t2.failedSaveSettings || 'Failed to save settings to core', 'error');
                return false;
            }
            if (outcome === 'partial' || outcome === 'unconfirmed') {
                // A partial save is live but missing from the profile. An
                // unconfirmed reload may still apply; do not record it as live.
                /** @type {any} */
                const t2 = /** @type {any} */ (translations)[appStore.get('currentLang')];
                const message = result?.message || t2.failedSaveSettings || 'Failed to save settings to core';
                const recovery = result?.reload_unconfirmed ? t2.diagnosticsPausedRestart : '';
                showNotification([message, recovery].filter(Boolean).join('\n'), 'warning');
                return outcome;
            }
            if (outcome === 'restart') {
                /** @type {any} */
                const t2 = /** @type {any} */ (translations)[appStore.get('currentLang')];
                showNotification(result?.message || t2.requireRestart || "Changes saved. Restart the core to take effect.", "info");
                return 'restart';
            }
            return true;
        } catch (err) {
            settingsLogger.error('Failed to save config to core', err);
            /** @type {any} */
            const t2 = /** @type {any} */ (translations)[appStore.get('currentLang')];
            const error = toError(err);
            showNotification(error.toString() || t2.failedSaveSettings || 'Failed to save settings to core', 'error');
            return false;
        }
    }

    // ---- Core settings toggles ----
    /** @type {import('./settings/core-toggle.js').CoreToggleDeps['texts']} */
    const currentTexts = () => /** @type {any} */ (translations)[appStore.get('currentLang')];
    /** settings.json keys whose last core-accepted value failed to save. @type {Set<string>} */
    const unsavedCoreToggles = new Set();
    /**
     * Hot-reload the switch's value via the core API, then keep it in settings.json
     * (it overrides every profile when the core starts, so it keeps the choice even
     * when the active profile did not take it: 'partial').
     * @param {HTMLInputElement|null} toggle
     * @param {string} coreKey
     * @param {string} settingsKey
     */
    const bindCoreToggle = (toggle, coreKey, settingsKey) => {
        toggle?.addEventListener('change', () => {
            let runtimeCurrent = () => true;
            let retiredAccepted = false;
            void applyCoreToggle(toggle, coreKey, {
                saveCore: async (patch) => {
                    runtimeCurrent = () => false;
                    retiredAccepted = false;
                    const result = await saveConfigToCore(patch, null, true, undefined, (current, retired) => {
                        runtimeCurrent = current;
                        retiredAccepted = retired;
                    });
                    if ((result === true || result === 'partial') && !retiredAccepted && !runtimeCurrent()) {
                        runtimeCurrent = await confirmCoreToggleCurrent(coreKey, patch[coreKey], {
                            read: getConfig, ready: speedTestReadyGeneration, core: coreReplacements, revision: configUpdateRevision,
                        });
                    }
                    return result;
                },
                runtimeCurrent: () => runtimeCurrent(),
                retiredAccepted: () => retiredAccepted,
                // A value the core took but settings.json did not is kept
                // track of: until a later write lands, a reload shows what
                // the core runs, not the stale saved preference.
                persist: async (value) => {
                    try {
                        await queueSmartConfigWrite(() => saveSettingChecked(settingsKey, value));
                        unsavedCoreToggles.delete(settingsKey);
                    } catch (e) {
                        unsavedCoreToggles.add(settingsKey);
                        throw e;
                    }
                },
                notify: showNotification,
                texts: currentTexts,
            });
        });
    };
    bindCoreToggle(unifiedDelayToggle, 'unified-delay', 'unified_delay');
    bindCoreToggle(ipv6Toggle, 'ipv6', 'ipv6');
    bindCoreToggle(allowLanToggle, 'allow-lan', 'allow_lan');

    // ---- Port configuration modal ----
    const portModal = document.getElementById('port-config-modal');
    const portMixedInput = /** @type {HTMLInputElement|null} */ (document.getElementById('port-mixed-input'));
    const portSocksInput = /** @type {HTMLInputElement|null} */ (document.getElementById('port-socks-input'));
    const portRedirInput = /** @type {HTMLInputElement|null} */ (document.getElementById('port-redir-input'));
    const portTproxyInput = /** @type {HTMLInputElement|null} */ (document.getElementById('port-tproxy-input'));
    const portCancelBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('port-config-cancel'));
    const portSaveBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('port-config-save'));

    // Redir works on Linux and macOS (pf); TProxy is Linux-only. Hidden fields keep their values.
    const portUa = navigator.userAgent.toLowerCase();
    const portIsLinux = portUa.includes('linux');
    const portRedirShown = portIsLinux || portUa.includes('mac');
    if (!portIsLinux) portTproxyInput?.parentElement?.classList.add('hidden');
    if (!portRedirShown) document.getElementById('port-linux-group')?.classList.add('hidden');

    /**
     * Validate a port value: must be a decimal integer in [0, 65535] or empty (0 = disabled).
     * Rejects hex (0x10), octal, scientific notation, and decimals.
     * @param {string} raw
     * @returns {number} Parsed port (0 for empty = disable), or NaN if invalid.
     */
    function parsePortValue(raw) {
        const trimmed = raw.trim();
        if (trimmed === '') return 0; // empty = disable (0)
        if (!/^\d+$/.test(trimmed)) return NaN; // reject non-decimal-integer strings
        return Number(trimmed);
    }

    /** @type {ReturnType<typeof createFocusTrap> | null} */
    let portFocusTrap = null;
    /** The profile the port dialog's values were read from (null: unknown). @type {string|null} */
    let portModalProfile = null;

    /**
     * Open the port config modal and populate with current values.
     * Reads from settings.json first; falls back to core config for
     * any field that is null (meaning "use YAML default").
     */
    async function openPortModal() {
        try {
            // The Redir/TProxy fields show one profile's ports: their save is
            // checked against it, so they are not written into another profile
            // that runs by the time Save is pressed.
            const coreBefore = coreReplacements();
            // A change already running when the read starts (its start is not
            // counted) makes the profile unknown as well.
            const noChange = noNetworkChangeSince();
            const profileBefore = await readRunningProfile();
            // A config that cannot be read leaves every field without its
            // value: blank fields would save as 0 and turn those listeners
            // off, so the dialog does not open then.
            const [userSettings, coreConfig] = await Promise.all([
                invoke(COMMANDS.GET_SETTINGS),
                invoke(COMMANDS.READ_CONFIG).catch((/** @type {unknown} */ e) => {
                    settingsLogger.warn('Failed to read the config for the port dialog', e);
                    return null;
                }),
            ]);
            if (!coreConfig) {
                showNotification((/** @type {any} */ (translations)[appStore.get('currentLang')] ?? {}).portsNotLoaded || 'The port settings could not be read from the core, so they were not opened. Try again.', 'error');
                return;
            }
            const profileAfter = await readRunningProfile();
            portModalProfile = profileBefore !== null && profileBefore === profileAfter
                && coreReplacements() === coreBefore
                && noChange() ? profileBefore : null;
            /** @type {any} */
            const core = coreConfig;
            // Use settings.json values when set, otherwise fall back to core config
            if (portMixedInput) portMixedInput.value = String(userSettings.mixed_port ?? core['mixed-port'] ?? core.port ?? '');
            if (portSocksInput) portSocksInput.value = String(userSettings.socks_port ?? core['socks-port'] ?? '');
            if (portRedirInput) portRedirInput.value = String(core['redir-port'] ?? '');
            if (portTproxyInput) portTproxyInput.value = String(core['tproxy-port'] ?? '');
        } catch (err) {
            settingsLogger.warn('Failed to load port config for modal', err);
            return;
        }
        if (portModal) {
            // Reopened inside the close's fade: drop its pending hide, or it
            // hides this dialog while its focus trap is active.
            clearTimeout(portModalHideTimer);
            portModalHideTimer = undefined;
            portModal.classList.remove('hidden');
            portModal.classList.add('flex');
            dialogEnter(portModal.querySelector('.glass-card'));
            if (portFocusTrap) portFocusTrap.destroy();
            portFocusTrap = createFocusTrap(portModal, { onEscape: closePortModal });
            portFocusTrap.activate();
        }
    }

    /** @type {ReturnType<typeof setTimeout> | undefined} Pending hide of the closing port modal. */
    let portModalHideTimer;

    /**
     * Close the port config modal.
     */
    function closePortModal() {
        if (!portModal) return;
        if (portFocusTrap) {
            portFocusTrap.deactivate();
        }
        const inner = portModal.querySelector('.glass-card');
        if (inner instanceof HTMLElement) {
            dialogLeave(inner);
            clearTimeout(portModalHideTimer);
            portModalHideTimer = setTimeout(() => {
                portModalHideTimer = undefined;
                portModal.classList.add('hidden');
                portModal.classList.remove('flex');
            }, 150);
        } else {
            portModal.classList.add('hidden');
            portModal.classList.remove('flex');
        }
    }

    if (portConfigBtn) {
        portConfigBtn.addEventListener('click', openPortModal);
    }

    // ---- System proxy bypass list (row below the ports) ----
    const bypassSetting = initSysProxyBypassSetting();
    registerCleanup(bypassSetting.destroy);
    if (portCancelBtn) {
        portCancelBtn.addEventListener('click', closePortModal);
    }
    if (portModal) {
        portModal.addEventListener('click', (e) => {
            if (e.target === portModal) closePortModal();
        });
    }

    if (portSaveBtn) {
        portSaveBtn.addEventListener('click', async () => {
            if (portSaveBtn.classList.contains('pointer-events-none')) return;
            portSaveBtn.classList.add('opacity-50', 'pointer-events-none');
            try {
                /** @type {any} */
                const t = /** @type {any} */ (translations)[appStore.get('currentLang')];

                const mixedVal = parsePortValue(portMixedInput?.value || '');
                const socksVal = parsePortValue(portSocksInput?.value || '');
                const redirVal = parsePortValue(portRedirInput?.value || '');
                const tproxyVal = parsePortValue(portTproxyInput?.value || '');

                // Validate range (0 = disabled, 1-65535 = valid port)
                /** @type {{ val: number, key: string, settingsKey: string|null }[]} */
                const ports = [
                    { val: mixedVal, key: 'mixed-port', settingsKey: 'mixed_port' },
                    { val: socksVal, key: 'socks-port', settingsKey: 'socks_port' },
                ];
                // Hidden Redir/TProxy fields are left out of range checks and writes.
                if (portRedirShown) ports.push({ val: redirVal, key: 'redir-port', settingsKey: null });
                if (portIsLinux) ports.push({ val: tproxyVal, key: 'tproxy-port', settingsKey: null });
                // Two listeners cannot share a port (0 = disabled, ignored). Hidden Redir/TProxy
                // fields are hidden where the core does not start them, so they hold no port.
                const invalid = portPatchError(ports.map(p => p.val), mixedVal, socksVal);
                if (invalid) {
                    showNotification(t[invalid.key] || invalid.fallback, 'error');
                    return;
                }

                // Build patch — 0 disables the port, non-zero sets it
                // Always disable legacy 'port' key: when mixed-port > 0 it prevents
                // conflict, and when mixed-port = 0 the user intends to fully disable
                /** @type {Record<string, number>} */
                const patch = { port: 0 };
                /** @type {Record<string, number>} */
                const settingsPatch = {};
                for (const { val, key, settingsKey } of ports) {
                    patch[key] = val;
                    if (settingsKey) settingsPatch[settingsKey] = val;
                }

                // The patch goes into the profile (Redir/TProxy live only
                // there, and the legacy `port: 0` goes with every save): with
                // the profile the dialog read unknown, it could land in
                // another profile, so nothing is written, on every platform.
                if (portModalProfile === null) {
                    showNotification(t.portsProfileUnknown
                        || 'The active profile could not be read, so the ports were not saved. Reopen the port settings and try again.', 'warning');
                    return;
                }
                const portGeneration = coreReplacements();
                let runtimeCurrent = () => true;
                let profileSaved = false;
                const ok = await saveConfigToCore(patch, portModalProfile, true, (saved) => { profileSaved = saved; }, (current) => { runtimeCurrent = current; });
                if (portGeneration === coreReplacements() && runtimeCurrent()) {
                    if (ok === 'unconfirmed') portUnconfirmed = portGeneration;
                    else if (ok === true || ok === 'partial') portUnconfirmed = null;
                }
                if (ok) {
                    // An unconfirmed change missing from the profile must not
                    // become a global port override at the next core start.
                    let persisted = true;
                    try {
                        if (ok !== 'unconfirmed' || profileSaved) await saveSettingsChecked(settingsPatch);
                    } catch {
                        // The core runs the new ports, but the old ones in settings.json
                        // would come back at the next start: keep the dialog open.
                        persisted = false;
                        showNotification(t.saveFailed || 'Failed to save', 'warning');
                    }
                    await loadSettingsFromCore();
                    // 'partial': the active profile did not take the ports (redir and
                    // TProxy live only there). Keep the dialog open so Save can retry.
                    if (persisted && ok !== 'partial' && ok !== 'unconfirmed') closePortModal();
                }
            } finally {
                portSaveBtn.classList.remove('opacity-50', 'pointer-events-none');
            }
        });
    }

    // ---- Geo data update ----
    updateGeoBtn?.addEventListener('click', async () => {
        if (appStore.get('isNetworkUpdating')) return;
        appStore.set('isNetworkUpdating', true);

        const ring = createStatusRing(updateGeoBtn);
        ring.show();
        /** @type {(() => Promise<void>) | undefined} */
        let unlisten;

        /** @type {any} */
        const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
        showNotification(t.notifGeoUpdating || "Updating Geo databases...");

        try {
            unlisten = await listen('core-download-status', (/** @type {{ payload: { component?: string, progress: number } }} */ event) => {
                if (event.payload.component === 'geo_data') {
                    ring.setProgress(event.payload.progress);
                }
            });
            await invoke(COMMANDS.UPDATE_GEO_DATA);
            /** @type {any} */
            const t2 = /** @type {any} */ (translations)[appStore.get('currentLang')];
            /** @type {any} */
            const geoSettings = await invoke(COMMANDS.GET_SETTINGS);
            const configPath = currentProfile(geoSettings, 'config.yaml');
            const customArgs = geoSettings.custom_args || [];
            abortLatencyTests();
            let coreResult;
            try {
                coreResult = await restartCore(configPath, customArgs);
            } catch (err) {
                if (!toError(err).message.startsWith('TUN_SERVICE_ACTIVE:')) throw err;
                ring.setSuccess();
                showNotification(t2.notifGeoUpdateDeferred, 'warning');
                return;
            }
            // The profile the core loaded (it may fall back to another one):
            // say so and save it, then recover it.
            await keepFallbackProfile(coreResult, configPath);
            const recovery = await postRestartRecovery(restartedProfile(coreResult, configPath));
            ring.setSuccess();
            // Only after the restart actually worked.
            if (recovery?.failed) {
                showNotification(t2.restartRecoveryWarn || 'The core restarted, but some proxy choices, patches or overrides couldn’t be restored.', 'warning');
            } else {
                showNotification(t2.notifGeoUpdateSuccess || "Geo databases updated and core restarted", 'success');
            }
        } catch (err) {
            ring.setError();
            const error = toError(err);
            showNotification(error.toString(), 'error');
        } finally {
            if (unlisten) dropListener(unlisten);
            setTimeout(() => {
                ring.destroy();
                appStore.set('isNetworkUpdating', false);
            }, 3500);
        }
    });

    // ---- Backup & Restore ----
    const exportBackupBtn = document.getElementById('export-backup-btn');
    const importBackupBtn = document.getElementById('import-backup-btn');

    exportBackupBtn?.addEventListener('click', async () => {
        if (exportBackupBtn.classList.contains('pointer-events-none')) return;
        exportBackupBtn.classList.add('opacity-50', 'pointer-events-none');
        /** @type {any} */
        const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
        try {
            const savedPath = await invoke(COMMANDS.MISC.EXPORT_BACKUP);
            showNotification(
                (t?.backupExportSuccess || 'Backup exported to') + ': ' + savedPath,
                'success',
            );
        } catch (err) {
            const error = toError(err);
            showNotification(error.toString(), 'error');
        } finally {
            exportBackupBtn.classList.remove('opacity-50', 'pointer-events-none');
        }
    });

    importBackupBtn?.addEventListener('click', async () => {
        if (importBackupBtn.classList.contains('pointer-events-none')) return;
        importBackupBtn.classList.add('opacity-50', 'pointer-events-none');
        try {
            /** @type {any} */
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
            const confirmed = await showConfirmModal(
                t?.backupImportConfirm || 'Importing will replace your current configuration. Continue?',
                t?.backupImportDesc || 'The core restarts and the window reloads after the import.',
                { confirmText: t?.backupImportBtn || 'Import and restart' },
            );
            if (!confirmed) {
                importBackupBtn.classList.remove('opacity-50', 'pointer-events-none');
                return;
            }
            // The import replaces settings and restarts the core: not while a
            // core update, a profile switch or another restart is running (the
            // reload would cut its recovery short), and nothing may start one
            // until the page reloads.
            if (appStore.get('isNetworkUpdating')) {
                showNotification(t?.updNetworkBusy || 'Another network change is in progress. Try again when it finishes.', 'warning');
                importBackupBtn.classList.remove('opacity-50', 'pointer-events-none');
                return;
            }
            appStore.set('isNetworkUpdating', true);
            // Capture both here, when the import is enqueued — not when
            // the queued task starts: the file picker only opens once
            // the task starts, so the page stays interactive in between
            // and an edit landing there would otherwise be captured as
            // part of the pre-import state and restored over. The
            // pre-import UA is for the stale marker below; the edit
            // generation marks the point after which an edit is newer
            // than the import and must not be restored over — the input
            // listener writes localStorage synchronously and does not go
            // through this queue.
            const preImportUa = getSubscriptionUserAgent();
            const editGenBefore = uaEditTracker.capture();
            // The import runs as one link on the UA sync queue, behind
            // every sync enqueued so far: a sync that started before the
            // import must not commit after the import publishes, or it
            // silently overwrites the imported User-Agent. The capture
            // above was taken when the import was enqueued, so a sync
            // settling in between cannot change it: syncs do not touch
            // storage or the edit generation. A sync from a later edit
            // waits behind this link and sends the value storage holds
            // then: the imported value, unless the user edited in the
            // meantime (see the generation guard below), in which case
            // the newer edit wins.
            let imported;
            try {
                imported = await runAfterUaSyncs(async () => {
                    const importResult = await invoke(COMMANDS.MISC.IMPORT_BACKUP);
                    // The settings read is separate from the import: if
                    // it fails, the import itself still succeeded, so the
                    // window reload below must still run — but the core
                    // restart must not: configPath/customArgs would be
                    // defaults, and restarting on them could run (and
                    // persist as fallback) the wrong profile. One retry
                    // first — the backend just finished a heavy write and
                    // may be briefly busy.
                    /** @type {any} */
                    let importedSettings = {};
                    let settingsRead = true;
                    try {
                        importedSettings = await invoke(COMMANDS.GET_SETTINGS) || {};
                    } catch (readErr) {
                        settingsLogger.error('[fake-client] Failed to read settings after backup import, retrying:', readErr);
                        try {
                            await new Promise((resolve) => setTimeout(resolve, 500));
                            importedSettings = await invoke(COMMANDS.GET_SETTINGS) || {};
                        } catch (retryErr) {
                            settingsLogger.error('[fake-client] Failed to read settings after backup import:', retryErr);
                            settingsRead = false;
                            // The imported UA is unknown, so the stored
                            // triple is stale: mark it, and the sync
                            // guard in `syncUserAgentToBackendNow`
                            // refuses to send that stale value back over
                            // the import — including on the reloaded
                            // page, where the init sync would otherwise
                            // undo the import. Any different value (a
                            // user edit, a reset) still syncs and clears
                            // the marker. But only when no edit landed
                            // while the import was in flight: an edit
                            // whose net value happens to equal the
                            // pre-import one would otherwise be skipped
                            // by its own queued sync (the guard only
                            // compares values, not generations), and the
                            // user's choice would never reach the
                            // backend. With no marker, that edit's queued
                            // sync sends the current value normally.
                            if (uaEditTracker.unchangedSince(editGenBefore)) {
                                sessionStorage.setItem('zephyr-stale-import-ua', JSON.stringify(preImportUa));
                            }
                        }
                    }
                    // The import replaced the backend settings, so the
                    // fake-client snapshot from before the import is
                    // stale: a sync rejection landing before the reload
                    // would restore the pre-import triple to storage, and
                    // the reloaded page would then sync it back to the
                    // backend, undoing the import's User-Agent. Refresh
                    // the snapshot (and storage) from the imported value
                    // now — but only when no user edit landed while the
                    // import was in flight: that edit is newer than the
                    // import, and restoring over it would drop it from
                    // storage and from the backend (its queued sync reads
                    // storage after the restore). Whenever the imported
                    // value is not applied — an edit landed, or the import
                    // carried no usable value — drop the snapshot instead:
                    // clearing it to null makes a later rejection re-read
                    // the backend value rather than restore a stale
                    // pre-import one.
                    // A null imported value is left alone: it means the
                    // backup carries no User-Agent — backups predating
                    // the field have no key, and the backend reads a
                    // missing key as null, so an explicit "off" is
                    // indistinguishable from "no info" here. Restoring
                    // the disabled triple would switch the feature off
                    // and drop the user's preset for a backup that says
                    // nothing about it. Leave the local triple alone
                    // instead: the reloaded page's init sync pushes it
                    // to the backend, so the import simply does not
                    // touch the User-Agent. (An invalid value never
                    // reaches here — the import strips those first —
                    // and the same rule applies to it: a bad value in
                    // the backup must not disable a working local one.)
                    const importedTriple = uaTripleFromBackendUA(
                        importedSettings.subscription_user_agent,
                    );
                    const editedDuringImport = !uaEditTracker.unchangedSince(editGenBefore);
                    const importedUaMissing = importedTriple !== null
                        && importedTriple.enabled === 'false'
                        && importedTriple.type === null;
                    if (importedTriple && !editedDuringImport && !importedUaMissing) {
                        lastAcceptedUA = importedTriple;
                        restoreUATriple(importedTriple);
                        // Re-assert the imported value behind any sync
                        // that started before the import: the queue runs
                        // it after that sync settles, so a late response
                        // cannot leave the pre-import snapshot (and the
                        // backend value) in place. The reloaded page
                        // re-syncs the same value on init as well.
                        void syncUserAgentToBackend();
                    } else {
                        lastAcceptedUA = null;
                    }
                    return {
                        result: importResult,
                        settingsRead,
                        configPath: importedSettings.last_config || 'config.yaml',
                        customArgs: importedSettings.custom_args || [],
                    };
                });
            } catch (err) {
                appStore.set('isNetworkUpdating', false);
                throw err;
            }
            showNotification(imported.result, 'success');
            // Restart the core in the background to avoid blocking the
            // UI. The import and its settings capture are already
            // complete at this point.
            void (async () => {
                let reloadDelay = 0;
                try {
                    if (!imported.settingsRead) {
                        // Both settings reads failed, so the profile and
                        // args below are just defaults: restarting on them
                        // could run the wrong profile (and persist it as
                        // the fallback). Do not restart — the reload below
                        // re-reads the imported settings from disk.
                        throw new Error('Failed to read settings after backup import');
                    }
                    const configPath = imported.configPath;
                    const customArgs = imported.customArgs;
                    abortLatencyTests();
                    const coreResult = await restartCore(configPath, customArgs);
                    // A fallback is saved before the reload, and its warning
                    // gets time to be read.
                    if (await keepFallbackProfile(coreResult, configPath)) reloadDelay = 3000;
                    const recovery = await postRestartRecovery(restartedProfile(coreResult, configPath));
                    if (recovery?.failed) {
                        // Same warning as the other restarts, with time to read it.
                        showNotification(t?.restartRecoveryWarn || 'The core restarted, but some proxy choices, patches or overrides couldn’t be restored.', 'warning');
                        reloadDelay = 3000;
                    }
                } catch (err) {
                    // eslint-disable-next-line no-console
                    console.error('Failed to restart core after backup restore:', err);
                    showNotification((err ?? 'Failed to restart core after restore').toString(), 'error');
                    // Delay reload to allow the user to read the error
                    // notification, but always reload to ensure UI-disk
                    // consistency (disk has the new imported settings).
                    reloadDelay = 3000;
                }
                // The lock stays held until the reload replaces the page
                // (the error delay included): a change started in between
                // would be cut off by it. The reloaded page starts unlocked.
                setTimeout(() => {
                    window.location.reload();
                }, reloadDelay);
            })();
        } catch (err) {
            const error = toError(err);
            showNotification(error.toString(), 'error');
            importBackupBtn.classList.remove('opacity-50', 'pointer-events-none');
        }
    });

    // ---- Tunnel management (delegated to settings/tunnels.js) ----
    const tunnelApi = initTunnelSettings({
        addTunnelBtn,
        tunnelsList,
        tunnelsEmpty,
        initialTunnels: currentTunnels,
        // Nothing is saved over the core's list before it was read.
        initialKnown: false,
        saveConfigToCore,
        // Declared below; only called on a click, after Settings loaded.
        readFromCore: () => loadSettingsFromCore(),
        readProfile: readRunningProfile,
        coreGeneration: coreReplacements,
        readResetBaseline: async (profile) => {
            const generation = coreReplacements();
            const noChange = noNetworkChangeSince();
            if (await readRunningProfile() !== profile) return null;
            const readyBefore = await invoke(COMMANDS.SPEED_TEST_READY_GENERATION);
            const tunnels = await invoke(COMMANDS.READ_CONFIRMED_TUNNELS);
            const after = await readRunningProfile();
            const readyAfter = await invoke(COMMANDS.SPEED_TEST_READY_GENERATION);
            if (!Number.isSafeInteger(readyBefore) || readyBefore !== readyAfter || !noChange()
                || generation !== coreReplacements() || after !== profile) return null;
            return Array.isArray(tunnels) ? tunnels : null;
        },
    });

    // ---- Load settings from core ----
    // Reads user preferences from settings.json; falls back to core config
    // for any field that is null (meaning "use YAML default").
    let settingsRefreshSequence = 0;
    const loadSettingsFromCore = async () => {
        const refresh = ++settingsRefreshSequence;
        try {
            // A tunnel save running or started during the read may not be in it.
            const tunnelMark = tunnelApi.readMark();
            // Likewise a switch clicked during the read (or still saving):
            // it keeps what it shows.
            /** @type {(toggle: HTMLInputElement|null) => (() => boolean)} */
            const untouchedSince = (toggle) => {
                if (!toggle) return () => false;
                const mark = coreToggleMark(toggle);
                return () => !coreToggleChangedSince(toggle, mark);
            };
            const unifiedDelayUntouched = untouchedSince(unifiedDelayToggle);
            const ipv6Untouched = untouchedSince(ipv6Toggle);
            const allowLanUntouched = untouchedSince(allowLanToggle);
            // The profile the tunnel list belongs to, read before and after
            // the config: a profile switch between them could otherwise tag
            // one profile's list as another's (null: unknown).
            // A switch away and back (A, B, A) reads the same name on both
            // sides: a core replacement or a network change (every profile
            // switch is one) begun meanwhile makes it unknown too.
            const coreBefore = coreReplacements();
            // A change already running when the read starts (its start is not
            // counted) makes the profile unknown as well.
            const noChange = noNetworkChangeSince();
            const profileBefore = await readRunningProfile();
            const readyBefore = await invoke(COMMANDS.SPEED_TEST_READY_GENERATION).catch(() => null);
            const [userSettings, coreConfig, liveConfig, confirmedTunnels] = await Promise.all([
                invoke(COMMANDS.GET_SETTINGS),
                // A failed read is unknown, not an empty config.
                invoke(COMMANDS.READ_CONFIG).catch(() => null),
                getConfig().catch(() => null),
                invoke(COMMANDS.READ_CONFIRMED_TUNNELS).catch(() => null),
            ]);
            const profileAfter = await readRunningProfile();
            // The final generation must follow readiness so a reload between
            // the two reads cannot validate an older config or tunnel list.
            const runtimeReady = await invoke(COMMANDS.RUNTIME_DNS_READY).catch(() => false);
            const readyAfter = await invoke(COMMANDS.SPEED_TEST_READY_GENERATION).catch(() => null);
            const runningProfile = profileBefore !== null && profileBefore === profileAfter
                && coreReplacements() === coreBefore
                && noChange() ? profileBefore : null;
            // A config read while the profile changed may be the previous
            // profile's: it counts as not read, as for the tunnel list.
            const configRead = !!coreConfig && runningProfile !== null;
            /** @type {any} */
            const config = configRead ? coreConfig : {};
            const liveRead = !!liveConfig && runtimeReady === true && Number.isSafeInteger(readyBefore)
                && readyBefore === readyAfter && runningProfile !== null && refresh === settingsRefreshSequence;
            // Prefer settings.json values; fall back to core config. With
            // neither (unset, and the config not read) the switch keeps what
            // it shows: the config's defaults may not be what the core runs.
            /** @type {(toggle: HTMLInputElement|null, untouched: () => boolean, saved: unknown, fromConfig: () => boolean) => void} */
            const showToggle = (toggle, untouched, saved, fromConfig) => {
                if (!toggle || !untouched() || refresh !== settingsRefreshSequence) return;
                // What the core runs, read from its config for the running
                // profile: a reset that fails later falls back to this, not
                // to an older value recorded before a restart.
                if (liveRead) noteCoreToggleApplied(toggle, fromConfig());
                if (toggle.indeterminate && !liveRead) return;
                const state = loadedToggleState(saved, liveRead || configRead, fromConfig);
                if (state !== null) toggle.checked = state;
            };
            // A value the core took but settings.json did not save is not
            // replaced by the stale saved one.
            /** @type {(key: string, saved: unknown) => unknown} */
            const savedPref = (key, saved) => (unsavedCoreToggles.has(key) ? null : saved);
            const toggleConfig = /** @type {any} */ (liveRead ? liveConfig : config);
            showToggle(unifiedDelayToggle, unifiedDelayUntouched, savedPref('unified_delay', userSettings.unified_delay), () => toggleConfig['unified-delay'] !== false);
            showToggle(ipv6Toggle, ipv6Untouched, savedPref('ipv6', userSettings.ipv6), () => !!toggleConfig.ipv6);
            showToggle(allowLanToggle, allowLanUntouched, savedPref('allow_lan', userSettings.allow_lan), () => !!toggleConfig['allow-lan']);

            // Update port display — use settings.json values when set, fallback to core config
            if (portDisplay && refresh === settingsRefreshSequence) {
                // Check all ports in priority order: mixed > socks
                const settingsPort = [userSettings.mixed_port, userSettings.socks_port]
                    .find((port) => port != null && port > 0);
                const displayPort = settingsPort
                    || config['mixed-port'] || config.port || config['socks-port'] || 0;
                if (portUnconfirmed !== null && portUnconfirmed !== coreReplacements()) portUnconfirmed = null;
                const portTexts = /** @type {any} */ (translations)[appStore.get('currentLang')] || {};
                portDisplay.textContent = portUnconfirmed !== null ? (portTexts.unknown || 'Unknown') : displayPort > 0 ? String(displayPort) : '--';
            }

            // Not read: the list keeps what it shows (and adds nothing until
            // the core's list is known), so no save drops the core's tunnels.
            // Nor when the profile it belongs to is not known: a save of it
            // could not be checked against the profile running then.
            if (Array.isArray(confirmedTunnels) && runtimeReady === true && Number.isSafeInteger(readyBefore)
                && readyBefore === readyAfter && runningProfile !== null && refresh === settingsRefreshSequence) {
                if (tunnelApi.setTunnels(confirmedTunnels, tunnelMark, runningProfile)) currentTunnels = confirmedTunnels;
            }
        } catch (err) {
            settingsLogger.error('Failed to load core config into settings', err);
        }
    };

    let settingsReconcileAfterUnlock = false;
    appStore.subscribe('isNetworkUpdating', (/** @type {boolean} */ busy) => {
        if (!busy && settingsReconcileAfterUnlock) {
            settingsReconcileAfterUnlock = false;
            void loadSettingsFromCore();
        }
    });
    Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => {
        if (data?.reloaded !== true) return;
        portUnconfirmed = null;
        if (appStore.get('isNetworkUpdating')) settingsReconcileAfterUnlock = true;
        else void loadSettingsFromCore();
    });

    // ---- Open config folder ----
    openConfigFolderBtn?.addEventListener('click', async () => {
        try {
            await openConfigFolder();
        } catch (err) {
            const error = toError(err);
            showNotification(error.toString(), 'error');
        }
    });

    // ---- Drag-and-drop import listener ----
    if (_dropUnlisten) {
        dropListener(_dropUnlisten);
        _dropUnlisten = null;
    }
    if (typeof listen === 'function') {
        listen('profiles-imported', (/** @type {{ payload: number }} */ event) => {
            const importedCount = event.payload;
            if (importedCount > 0) {
                /** @type {any} */
                const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
                showNotification(`${t.profilesImported?.replace('{count}', importedCount) || `Successfully imported ${importedCount} profile(s)`}`, 'success');
                if (typeof /** @type {any} */ (window).refreshConfigs === 'function') {
                    /** @type {any} */ (window).refreshConfigs();
                }
                void renderConfigs();
            }
        }).then(unlisten => {
            _dropUnlisten = unlisten;
        }).catch(e => settingsLogger.warn('Failed to listen for profiles-imported event', e));
    }

    // Theme circles are handled by initThemeSettings above

    // ---- Node scroll toggle ----

    // ---- Core version ----
    let currentCoreVersion = "";

    const loadCoreVersion = async () => {
        try {
            currentCoreVersion = await invoke(COMMANDS.GET_CORE_VERSION);
            if (versionText) versionText.textContent = currentCoreVersion.startsWith('v') ? currentCoreVersion : `v${currentCoreVersion}`;
        } catch (err) {
            settingsLogger.error('Failed to get core version', err);
            if (versionText) {
                /** @type {any} */
                const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
                versionText.textContent = t.unknown || 'Unknown';
            }
        }
    };
    void loadCoreVersion();

    // ---- App version ----
    const appVersionText = document.getElementById('app-version-text');
    if (appVersionText) {
        try {
            const appVersion = await invoke(COMMANDS.GET_APP_VERSION);
            appVersionText.textContent = appVersion;
        } catch {
            appVersionText.textContent = '-';
        }
    }

    void loadSettingsFromCore();

    // ---- Check for updates (one dialog for every state: ui/update-dialog.js) ----
    /**
     * The profile the new core actually loaded: start_core may fall back to
     * another one without changing last_config, and null means a minimal
     * config with no saved selection to restore.
     * @param {any} coreResult
     */
    const recoveryProfile = async (coreResult) => {
        if (coreResult && 'active_config' in coreResult) return coreResult.active_config ?? '';
        /** @type {any} */
        const current = await invoke(COMMANDS.GET_SETTINGS);
        return current?.last_config || 'config.yaml';
    };
    /**
     * A minimal config (no subscription) or another profile: the
     * subscription-only controls follow what the new core loaded.
     * @param {any} coreResult
     * @param {boolean} ranProfile - a profile ran before the update
     */
    const followLoadedProfile = async (coreResult, ranProfile) => {
        if (!coreResult || !('active_config' in coreResult)) return;
        appStore.set('noSubscription', coreResult.active_config === null);
        // The new core rejected the saved profile and loaded another one
        // (or the minimal config): say so, and save the one it runs, as a
        // switch does, so the next launch does not retry the broken file.
        // Already on the minimal config, the update rejected nothing.
        if (!ranProfile && coreResult.active_config === null) return;
        try {
            /** @type {any} */
            const saved = await invoke(COMMANDS.GET_SETTINGS);
            await keepFallbackProfile(coreResult, saved?.last_config || 'config.yaml');
        } catch (err) {
            settingsLogger.warn('Checking the profile after the core update failed', err);
        }
    };
    /** After an in-app core update: point the API and traffic stream at the new core. */
    const onCoreUpdated = async (/** @type {any} */ receipt) => {
        const coreResult = await attachStartedCore(receipt);
        // Read before the restart event updates it: already on the minimal
        // config (no subscription yet), the update rejected nothing.
        const ranProfile = !appStore.get('noSubscription');
        Bus.emit(Events.CORE_RESTARTED, { activeConfig: coreResult.active_config, trafficUpdated: true });
        await followLoadedProfile(coreResult, ranProfile);
        await loadCoreVersion();
        // The new core started from the saved profile: re-run the Prism
        // patches and enabled overrides and restore the proxy selection, as
        // after any other core restart.
        // A step that did not finish (a patch or override that failed to
        // apply) makes the dialog warn instead of reporting a clean update.
        /** @type {{ failed: number } | null} */
        let recovery = null;
        try {
            recovery = await postRestartRecovery(await recoveryProfile(coreResult));
        } catch (err) {
            settingsLogger.warn('Recovery after the core update failed', err);
        }
        if (!recovery) {
            // Recovery stopped before its own refresh (a finished one already
            // synced the page, and counts a failed sync): refresh it here.
            try {
                await syncCoreConfig();
            } catch (err) {
                settingsLogger.warn('Refresh after the core update failed', err);
            }
        }
        if (!recovery || recovery.failed) {
            // Tells the dialog the saved choices, not just its view, may differ.
            throw Object.assign(new Error('Recovery after the core update did not finish'), { recovery: true });
        }
    };

    if (checkUpdateBtn) {
        // With close-to-tray off, closing the window quits the app and the update with it.
        checkUpdateBtn.onclick = () => openUpdateDialog({ onCoreUpdated, closeQuits: () => !!closeTrayToggle && !closeTrayToggle.checked });
    }

    // ---- Extension Rules: Auto Apply toggle ----
    const autoApplyToggle = /** @type {HTMLInputElement|null} */ (document.getElementById('setting-auto-apply'));
    if (autoApplyToggle) {
        // Load current state
        try {
            const enabled = /** @type {boolean} */ (await invoke(COMMANDS.RULE_GET_AUTO_APPLY));
            autoApplyToggle.checked = !!enabled;
        } catch (err) {
            settingsLogger.warn('Failed to load auto-apply state', err);
        }

        // Sync toggle with actual watcher state
        try {
            const watching = /** @type {boolean} */ (await prism.isWatching());
            if (watching !== autoApplyToggle.checked) {
                settingsLogger.warn('Auto-apply toggle and watcher state disagree, syncing', { toggle: autoApplyToggle.checked, watching });
                autoApplyToggle.checked = watching;
            }
        } catch {
            // isWatching may not be available — ignore
        }

        autoApplyToggle.addEventListener('change', async () => {
            const checked = autoApplyToggle.checked;
            try {
                await invoke(COMMANDS.RULE_SET_AUTO_APPLY, { enabled: checked });
                if (checked) {
                    await prism.startWatching();
                } else {
                    await prism.stopWatching();
                }
            } catch (err) {
                settingsLogger.error('Failed to toggle auto-apply', err);
                autoApplyToggle.checked = !checked;
            }
        });
    }

    // ---- Extension Rules: Manage Rule Files button ----
    const manageRuleFilesBtn = document.getElementById('manage-rule-files-btn');
    if (manageRuleFilesBtn) {
        manageRuleFilesBtn.addEventListener('click', async () => {
            try {
                await openPrismFolder();
            } catch (err) {
                const error = toError(err);
                showNotification(error.toString(), 'error');
            }
        });
    }

    // --- Auto-switch nodes (failover), node scoring and scheduled tests: three switches ---
    /**
     * Wire one switch: apply its change in the shared queue; a failed save is reported
     * and the switch shows what is in effect after the rollback (two queued changes can
     * both fail, so "the opposite of this click" may be wrong), unless a later change
     * of the same switch took over.
     * @param {HTMLInputElement} toggle
     * @param {'failover'|'smart'|'autoTest'} key
     * @param {(on: boolean) => Promise<void>} apply
     * @param {() => boolean | Promise<boolean>} effective  what the setting is now
     * @param {() => void} [after]  runs after the switch changes or goes back
     */
    const wireSwitch = (toggle, key, apply, effective, after) => {
        toggle.addEventListener('change', async () => {
            const on = toggle.checked;
            const seq = ++switchSeq[key];
            after?.();
            try {
                await apply(on);
            } catch (err) {
                settingsLogger.error(`[${key}] Failed to save:`, err);
                const t = /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};
                showNotification(t.saveFailed || 'Failed to save', 'error');
                if (seq !== switchSeq[key]) return;
                /** @type {boolean} */
                let now = !on;
                try { now = await effective(); } catch { /* keep the pre-click state */ }
                if (seq !== switchSeq[key]) return;
                toggle.checked = now;
                after?.();
            }
        });
    };

    if (failoverToggle) {
        /** What the switch shows: the setting, unless the Prism page turned the policy off. */
        const readFailoverShown = async () => {
            const stored = !!appStore.get('failoverEnabled');
            /** @type {any} */
            let policy = null;
            if (stored) {
                try { policy = await prism.failoverGetPolicy(); } catch { /* unknown: keep what the setting says */ }
            }
            return shownFailover(stored, policy);
        };
        failoverToggle.checked = !!appStore.get('failoverEnabled');
        // The Prism page can turn the failover policy off or on later: follow it. The read
        // waits in the write queue, so it sees a change in progress finished, and it is
        // dropped if the switch was used meanwhile or a newer read started (the first
        // read included).
        let viewSeq = 0;
        const initSeq = switchSeq.failover;
        const initView = viewSeq;
        void readFailoverShown().then((shown) => {
            if (initSeq === switchSeq.failover && initView === viewSeq) failoverToggle.checked = shown;
        });
        Bus.on(Events.FAILOVER_POLICY_CHANGED, () => {
            const seq = ++viewSeq;
            const changeSeq = switchSeq.failover;
            void queueSmartConfigWrite(readFailoverShown).then((shown) => {
                if (seq === viewSeq && changeSeq === switchSeq.failover) failoverToggle.checked = shown;
            }, (err) => settingsLogger.warn('[failover] Failed to re-read state:', err));
        });
        wireSwitch(failoverToggle, 'failover', (on) => applyFailover(on, autoSwitchDeps()),
            () => queueSmartConfigWrite(readFailoverShown));
    }

    // Both switches are wired before scoring is read, so a click meanwhile is saved
    // and the read result does not overwrite it.
    if (autoTestToggle) {
        autoTestToggle.checked = readAutoTestEnabled();
        wireSwitch(autoTestToggle, 'autoTest', async (on) => {
            const seq = switchSeq.autoTest;
            autoTestPending++;
            try {
                await applyAutoTest(on, autoSwitchDeps());
            } finally {
                autoTestPending--;
            }
            // With scoring off the change is saved as off: show what was saved.
            if (seq === switchSeq.autoTest) autoTestToggle.checked = readAutoTestEnabled();
        }, () => readAutoTestEnabled());
    }

    if (smartToggle) {
        const initSeq = switchSeq.smart;
        wireSwitch(smartToggle, 'smart', async (on) => {
            // Scoring off also stops scheduled tests: a pending rollback of that switch must not restart them.
            if (!on) switchSeq.autoTest++;
            const autoTestSeq = switchSeq.autoTest;
            smartPending++;
            try {
                await applySmart(on, autoSwitchDeps());
            } finally {
                smartPending--;
            }
            // The change may have waited behind others (an earlier "off" stops the
            // scheduled tests only when it runs): show what was actually saved,
            // unless that switch was used since.
            if (autoTestToggle && autoTestSeq === switchSeq.autoTest) {
                autoTestToggle.checked = readAutoTestEnabled();
                syncAutoTestAvailability();
            }
        }, () => document.documentElement.style.getPropertyValue('--smart-enabled') === '1', () => {
            syncAutoTestAvailability();
            // A failed "off" puts scheduled tests back as they were.
            if (autoTestToggle && smartToggle.checked) autoTestToggle.checked = readAutoTestEnabled();
        });
        // A config reload re-read scoring from the engine (say it was unreadable here
        // at startup): show it, unless the switch was used since.
        const onSmartSynced = (/** @type {any} */ data) => {
            if (typeof data?.enabled !== 'boolean') return;
            smartKnown = true;
            smartSyncs++;
            if (smartPending > 0) return;
            smartToggle.checked = data.enabled;
            // Scheduled tests may have been turned off with it (engine says scoring is off),
            // unless their own change is still waiting to be saved.
            if (autoTestToggle && autoTestPending === 0) autoTestToggle.checked = readAutoTestEnabled();
            syncAutoTestAvailability();
        };
        Bus.on(Events.SMART_ENABLED_SYNCED, onSmartSynced);
        registerCleanup(() => Bus.off(Events.SMART_ENABLED_SYNCED, onSmartSynced));

        // The engine's config first, localStorage as the fallback.
        const syncsBefore = smartSyncs;
        // In the write queue: an answer from before a switch save must not
        // land after it and put the older value into the fallback.
        const smartState = await queueSmartConfigWrite(
            () => readSmartState({ getSmartConfig: () => prism.smartConfig() }),
        );
        smartKnown = smartKnown || smartState.known;
        // A sync from the engine that landed meanwhile is newer than this read.
        if (initSeq === switchSeq.smart && smartPending === 0 && syncsBefore === smartSyncs) {
            smartToggle.checked = smartState.enabled;
            document.documentElement.style.setProperty('--smart-enabled', smartToggle.checked ? '1' : '0');
        }
    }

    if (autoTestToggle) {
        // Left on by an older build while scoring is off: it never ran, so it goes off.
        // Only when scoring was really read: a localStorage guess must not turn it off for good.
        if (smartToggle && smartKnown && !smartToggle.checked && autoTestToggle.checked) {
            applyAutoTest(false, autoSwitchDeps())
                .catch((err) => settingsLogger.warn('[autoTest] Failed to clear stale setting:', err));
        }
        syncAutoTestAvailability();
    }

    // Node scoring parameters (scoring weights, test interval)
    const smartConfigBtn = document.getElementById('smart-config-btn');
    if (smartConfigBtn) {
        smartConfigBtn.onclick = async () => {
            // Remove existing modal if any
            dropOpenModal('smart-config-modal');
            // Clicks made while the config loads open one dialog: the last
            // click's, built after its own load.
            const openSeq = ++smartConfigOpenSeq;

            /** @type {Record<string, any>} */
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')] ?? {};

            // Load current config
            /** @type {any} */
            let config = {};
            try {
                config = await prism.smartConfig();
            } catch (err) {
                settingsLogger.error('[smart] Failed to load config:', err);
            }
            if (openSeq !== smartConfigOpenSeq) return;
            dropOpenModal('smart-config-modal');

            // smart.toml keeps these nested (score.weights, score.decay, scheduler).
            const score0 = /** @type {any} */ (config)?.score || {};
            const sched0 = /** @type {any} */ (config)?.scheduler || {};
            const cv = {
                lat: Number(score0.weights?.latency_p90 ?? 0.4),
                suc: Number(score0.weights?.success_rate ?? 0.4),
                stab: Number(score0.weights?.stability ?? 0.2),
                // Each test pass measures every node: never more often than once a minute
                // (the old plugin page wrote a 10 s minimum nobody chose).
                minI: Math.max(SMART_MIN_TEST_INTERVAL_SECS, Number(sched0.min_interval_secs ?? 60) || 60),
                maxI: Number(sched0.max_interval_secs ?? 600),
                half: Number(score0.decay?.half_life_hours ?? 1.0),
            };

            const modal = document.createElement('div');
            modal.id = 'smart-config-modal';
            modal.className = 'fixed inset-0 z-[var(--z-modal)] flex items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md';
            // NOTE: config.* values (latency_weight, success_weight, etc.) come from
            // prism.smartConfig() which calls a Tauri command backed by Rust f64 types.
            // They are NOT user-controlled strings and cannot contain HTML — they are
            // guaranteed to be numbers by the Rust type system.  Do not add HTML escaping
            // here; it would produce visible "&amp;" artifacts in the number inputs.
            // eslint-disable-next-line no-unsanitized/property -- i18n translation keys escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
            modal.innerHTML = `
                <div class="glass-card dialog-card w-[460px] p-6 space-y-5" role="dialog" aria-modal="true" aria-labelledby="smart-modal-title">
                    <div class="flex items-center justify-between">
                        <h3 id="smart-modal-title" class="dialog-title">${escapeHtml(t.smartProxyConfigTitle || 'Node Scoring Parameters')}</h3>
                        <button type="button" id="smart-modal-close" class="dialog-close" aria-label="${escapeHtml(t.close || 'Close')}">
                            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 6L6 18M6 6l12 12"/></svg>
                        </button>
                    </div>
                    <fieldset class="space-y-2" aria-labelledby="smart-weights-legend">
                        <div class="flex items-baseline justify-between">
                            <span id="smart-weights-legend" class="text-xs font-semibold text-[var(--text-secondary)]">${escapeHtml(t.smartProxyWeights || 'Score weights')}</span>
                            <span id="smart-weight-sum" class="text-2xs tabular-nums text-[var(--text-muted)]"></span>
                        </div>
                        <div class="grid grid-cols-3 gap-3">
                            <div class="flex flex-col gap-1.5">
                                <label for="smart-weight-latency" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.smartProxyWeightLatency || 'Latency')}</label>
                                <input id="smart-weight-latency" type="number" step="0.1" min="0" max="1" value="${cv.lat}" class="form-control form-control-md form-control-mono">
                            </div>
                            <div class="flex flex-col gap-1.5">
                                <label for="smart-weight-success" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.smartProxyWeightSuccess || 'Success rate')}</label>
                                <input id="smart-weight-success" type="number" step="0.1" min="0" max="1" value="${cv.suc}" class="form-control form-control-md form-control-mono">
                            </div>
                            <div class="flex flex-col gap-1.5">
                                <label for="smart-weight-stability" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.smartProxyWeightStability || 'Stability')}</label>
                                <input id="smart-weight-stability" type="number" step="0.1" min="0" max="1" value="${cv.stab}" class="form-control form-control-md form-control-mono">
                            </div>
                        </div>
                    </fieldset>
                    <fieldset class="space-y-2">
                        <legend class="text-xs font-semibold text-[var(--text-secondary)]">${escapeHtml(t.smartProxyTestInterval || 'Test interval')}</legend>
                        <div class="grid grid-cols-3 gap-3">
                            <div class="flex flex-col gap-1.5">
                                <label for="smart-min-interval" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.smartProxyMinInterval || 'Min (s)')}</label>
                                <input id="smart-min-interval" type="number" min="${SMART_MIN_TEST_INTERVAL_SECS}" step="10" value="${cv.minI}" class="form-control form-control-md form-control-mono">
                            </div>
                            <div class="flex flex-col gap-1.5">
                                <label for="smart-max-interval" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.smartProxyMaxInterval || 'Max (s)')}</label>
                                <input id="smart-max-interval" type="number" min="60" step="60" value="${cv.maxI}" class="form-control form-control-md form-control-mono">
                            </div>
                            <div class="flex flex-col gap-1.5">
                                <label for="smart-half-life" class="text-xs font-medium text-[var(--text-muted)]">${escapeHtml(t.smartProxyHalfLife || 'Half-life (h)')}</label>
                                <input id="smart-half-life" type="number" step="0.5" min="0.1" value="${cv.half}" class="form-control form-control-md form-control-mono">
                            </div>
                        </div>
                    </fieldset>
                    <div class="flex items-center justify-between pt-1">
                        <button type="button" id="smart-modal-reset" class="row-action ms-[-10px]">${escapeHtml(t.smartProxyResetDefaults || 'Reset to defaults')}</button>
                        <button type="button" id="smart-modal-done" class="btn-primary">${escapeHtml(t.done || 'Done')}</button>
                    </div>
                </div>
            `;

            document.body.appendChild(modal);

            dialogEnter(modal.querySelector('.glass-card'));

            const closeModal = () => {
                smartTrap.deactivate();
                const panel = modal.querySelector('.glass-card');
                if (panel instanceof HTMLElement) {
                    dialogLeave(panel);
                    setTimeout(() => modal.remove(), 150);
                } else {
                    modal.remove();
                }
            };

            // closeModal() releases it, whichever control closes the dialog.
        const smartTrap = createFocusTrap(modal, { onEscape: () => closeModal() });
        _modalTraps.set(modal, smartTrap);
            smartTrap.activate();
            document.getElementById('smart-modal-close')?.addEventListener('click', closeModal);
            modal.addEventListener('click', (e) => { if (e.target === modal) closeModal(); });
            document.getElementById('smart-modal-done')?.addEventListener('click', closeModal);

            // Save on input change (debounced). Out-of-range values are clamped on save.
            const inputs = /** @type {NodeListOf<HTMLInputElement>} */ (modal.querySelectorAll('input[type="number"]'));
            /** @param {string} id */
            const num = (id) => Number.parseFloat(/** @type {HTMLInputElement|null} */ (modal.querySelector(`#${id}`))?.value ?? '');
            const sumEl = modal.querySelector('#smart-weight-sum');
            const showSum = () => {
                if (!sumEl) return;
                const sum = [num('smart-weight-latency'), num('smart-weight-success'), num('smart-weight-stability')]
                    .reduce((a, v) => a + (Number.isFinite(v) ? v : 0), 0);
                sumEl.textContent = `${t.smartProxyWeightSum || 'Total'} ${sum.toFixed(1)}`;
                const off = Math.abs(sum - 1) > 0.001;
                sumEl.classList.toggle('text-[var(--zephyr-color-warning)]', off);
                sumEl.classList.toggle('text-[var(--text-muted)]', !off);
            };
            showSum();
            const saveConfig = debounce(async () => {
                try {
                    const clamp = (/** @type {number} */ v, /** @type {number} */ lo, /** @type {number} */ hi, /** @type {number} */ dflt) =>
                        (Number.isFinite(v) ? Math.min(hi, Math.max(lo, v)) : dflt);
                    const minI = Math.round(clamp(num('smart-min-interval'), SMART_MIN_TEST_INTERVAL_SECS, 86400, 60));
                    const maxI = Math.round(clamp(num('smart-max-interval'), minI, 86400, Math.max(600, minI)));
                    const weights = {
                        latency_p90: clamp(num('smart-weight-latency'), 0, 1, 0.4),
                        success_rate: clamp(num('smart-weight-success'), 0, 1, 0.4),
                        stability: clamp(num('smart-weight-stability'), 0, 1, 0.2),
                    };
                    // All weights at zero score nothing: keep the saved ones until one
                    // is raised (the total shown is already flagged), but still save
                    // the half-life and the intervals.
                    const keepWeights = weights.latency_p90 + weights.success_rate + weights.stability <= 0;
                    // Read and write in the switches' queue: neither can overwrite the
                    // other's change, and `enabled` stays whatever the switch last saved.
                    await queueSmartConfigWrite(async () => {
                        // A failed read must not save a config without `enabled`: let the error surface.
                        const current = /** @type {any} */ (await prism.smartConfig()) || {};
                        const score = current.score || {};
                        await prism.smartConfigSave({
                            ...current,
                            enabled: smartEnabledOf(current),
                            score: {
                                ...score,
                                type: score.type || 'ema',
                                weights: keepWeights ? { ...score.weights } : { ...score.weights, ...weights },
                                decay: { ...score.decay, half_life_hours: clamp(num('smart-half-life'), 0.1, 168, 1.0) },
                            },
                            scheduler: { ...current.scheduler, min_interval_secs: minI, max_interval_secs: maxI },
                        });
                    });
                } catch (err) {
                    settingsLogger.error('[smart] Failed to save config:', err);
                }
            }, 500);
            inputs.forEach(input => input.addEventListener('input', () => { showSum(); saveConfig(); }));
            modal.querySelector('#smart-modal-reset')?.addEventListener('click', () => {
                /** @type {Record<string, string>} */
                const defaults = {
                    'smart-weight-latency': '0.4', 'smart-weight-success': '0.4', 'smart-weight-stability': '0.2',
                    'smart-min-interval': '60', 'smart-max-interval': '600', 'smart-half-life': '1',
                };
                for (const [id, v] of Object.entries(defaults)) {
                    const el = /** @type {HTMLInputElement|null} */ (modal.querySelector(`#${id}`));
                    if (el) el.value = v;
                }
                showSum();
                saveConfig();
            });
        };
    }

    // Initialize log settings modal
    initLogSettingsModal();

    // Initialize third-party licenses viewer
    initLicensesModal();

    initCopyEnvSettings();

    initFakeClient();

    // Initialize network optimization UI
    initNetworkOptim().catch(() => {});

    // Start smart auto-test scheduler if enabled
    const shouldStartAutoTest = readAutoTestEnabled();
    if (shouldStartAutoTest) {
        // Delay to ensure smart toggle state is initialized first
        setTimeout(() => {
            // Scoring may have been turned off (stopping scheduled tests) meanwhile.
            if (readAutoTestEnabled()) startSmartAutoTest();
        }, 2000);
    }
}

// ---------------------------------------------------------------------------
//  DNS configuration (delegated to dns-shared.js)
// ---------------------------------------------------------------------------
export { DEFAULT_DNS_CONFIG, isValidIPv6, isValidDns, getDnsConfig, buildDnsRewritePayload, applyDnsRewrite, initDnsRewriteToggle };

// ---------------------------------------------------------------------------
//  Public API -- re-exports for other modules
// ---------------------------------------------------------------------------
export { getFakeClientUA, getSubscriptionUserAgent, extractNameFromUrl };
