// @ts-check
/**
 * Settings > Network: "WebRTC Leak Protection".
 *
 * Off by default. Enabling routes STUN UDP (ports 3478 & 19302) through the
 * active proxy target in Rule mode so sites cannot probe the real public IP
 * via direct-routed STUN servers while keeping voice/video calls usable.
 *
 * Turning the switch on first explains the TUN requirement and latency/call
 * trade-offs in a confirmation dialog before persisting or rebuilding the
 * running configuration.
 *
 * @module ui/settings/webrtc-protection
 */

import { closeAllConnections } from '../../kernel-client.js';
import { t } from '../../i18n.js';
import { settingsLogger } from '../../utils/logger.js';
import { createSerialQueue } from '../../utils/sequential.js';
import { toError } from '../../types/guards.js';
import { invalidateSettingsCache } from '../cache.js';
import { Bus, Events } from '../events.js';
import { showConfirmModal, showNotification } from '../notifications.js';
import { saveSettingChecked } from '../settings-helpers.js';
import { appStore } from '../state.js';
import * as prism from '../prism.js';
import { queueSmartConfigWrite } from './auto-switch.js';

const webrtcQueue = createSerialQueue();

/** @type {HTMLInputElement | null} */
let boundToggle = null;
let committedEnabled = false;
let confirmingEnable = false;
let reloadUncertain = false;
let mismatchRequiresRebuild = false;
let lastKnownProtectionActive = false;
let uncertainGen = 0;
let coreGeneration = 0;
let resetGen = 0;
let busSubscribed = false;

class UncertainWebrtcReloadError extends Error {}

function isWebrtcActiveRightNow() {
    const mode = appStore.get('currentOutboundMode') || 'rule';
    return Boolean(appStore.get('isTunEnabled')) && mode === 'rule';
}

/** @param {HTMLInputElement | null} toggle @param {boolean} busy */
function setToggleBusy(toggle, busy) {
    if (!toggle) return false;
    const hadFocus = document.activeElement === toggle;
    toggle.disabled = busy;
    if (busy) toggle.setAttribute('aria-busy', 'true');
    else toggle.removeAttribute('aria-busy');
    return hadFocus;
}

/** @param {boolean} enabled */
async function persistWebrtcPreference(enabled) {
    await queueSmartConfigWrite(() => saveSettingChecked('webrtc_leak_protection', enabled));
    invalidateSettingsCache();
}

/** @param {boolean} enabled @param {any} result */
function notifyWebrtcApplied(enabled, result) {
    let doneMsg;
    /** @type {'success' | 'info' | 'warning'} */
    let tone = 'info';

    if (!enabled) {
        doneMsg = t('notifWebrtcDisabled') || 'WebRTC Leak Protection disabled';
    } else if (result?.webrtc_protection_active === false) {
        doneMsg = t('notifWebrtcSavedNoProxy')
            || 'WebRTC Leak Protection saved, but protection rules are currently inactive (profile or override may lack an eligible UDP proxy target or override the rules)';
        tone = 'warning';
    } else if (isWebrtcActiveRightNow()) {
        doneMsg = t('notifWebrtcEnabled') || 'WebRTC Leak Protection enabled';
        tone = 'success';
    } else {
        doneMsg = t('notifWebrtcEnabledNeedsTun')
            || 'WebRTC Leak Protection enabled; turn on TUN in Rule mode for it to take effect';
    }

    if (result?.runtime_restore_success === false) {
        const dnsWarn = t('dnsRestoreFailed') || 'DNS Leak Protection could not be restored';
        showNotification(`${doneMsg}\n${dnsWarn}`, 'warning');
        return;
    }
    showNotification(doneMsg, tone);
}

/** @param {boolean} enabled */
function markUncertain(enabled) {
    reloadUncertain = true;
    uncertainGen += 1;
    if (boundToggle) {
        boundToggle.checked = enabled;
        boundToggle.indeterminate = true;
    }
}

/**
 * Drain active connections when a confirmed rebuild changed live STUN routing.
 * Returns `false` if connection draining failed (caller should not emit a
 * normal success notice).
 *
 * @param {boolean} before
 * @param {boolean} enabled
 * @param {any} result
 * @param {boolean} silent
 * @param {number} coreGenAtStart
 * @param {boolean} wasProtectionActive
 * @param {boolean} hadPendingDrain
 * @returns {Promise<boolean>}
 */
async function drainConnectionsAfterRebuild(
    before,
    enabled,
    result,
    silent,
    coreGenAtStart,
    wasProtectionActive,
    hadPendingDrain,
) {
    const noLiveRoutingChange = coreGenAtStart !== coreGeneration
        || (!hadPendingDrain && (
            !isWebrtcActiveRightNow()
            || (!before && enabled && !wasProtectionActive && result?.webrtc_protection_active === false)
            || (before && !enabled && !wasProtectionActive && result?.webrtc_protection_active !== true)
        ));
    if (noLiveRoutingChange) return true;
    try {
        await closeAllConnections();
        return true;
    } catch (err) {
        if (coreGenAtStart !== coreGeneration) return true;
        settingsLogger.warn('Closing connections after WebRTC protection change failed', err);
        markUncertain(enabled);
        const closeWarn = t('notifWebrtcCloseConnectionsFailed')
            || 'Rules updated, but existing connections could not be closed and may keep using the previous route';
        if (silent) throw new UncertainWebrtcReloadError(closeWarn);
        showNotification(closeWarn, 'warning');
        return false;
    }
}

/** @param {boolean} enabled @param {any} result */
function notifyWebrtcSavedStopped(enabled, result) {
    if (enabled && result?.webrtc_protection_active === false) {
        showNotification(
            t('notifWebrtcSavedNoProxy')
                || 'WebRTC Leak Protection saved, but protection rules are currently inactive (profile or override may lack an eligible UDP proxy target or override the rules)',
            'warning',
        );
        return;
    }
    showNotification(
        t('notifWebrtcSaved') || 'WebRTC Leak Protection saved; takes effect when the core starts',
        'info',
    );
}

/**
 * @param {boolean} before
 * @param {boolean} enabled
 * @param {any} result
 * @param {boolean} silent
 * @param {number} coreGenAtStart
 * @param {boolean} wasProtectionActive
 * @param {boolean} hadPendingDrain
 */
async function handleRebuildResult(
    before,
    enabled,
    result,
    silent,
    coreGenAtStart,
    wasProtectionActive,
    hadPendingDrain,
) {
    const toggle = boundToggle;
    const reloaded = result?.status?.hot_reload_success ?? result?.hot_reload_success;
    const uncertain = (result?.status?.hot_reload_uncertain ?? result?.hot_reload_uncertain) === true;
    const reloadError = result?.status?.hot_reload_error ?? result?.hot_reload_error;
    const confirmed = reloaded === true || result?.core_reload_confirmed === true;

    if (!confirmed && uncertain) {
        committedEnabled = enabled;
        lastKnownProtectionActive = true;
        markUncertain(enabled);
        const message = reloadError || t('requireRestart') || 'Restart the core, then retry.';
        if (silent) throw new UncertainWebrtcReloadError(message);
        showNotification(message, 'warning');
        return;
    }

    if (!confirmed && reloadError) {
        throw new Error(String(reloadError));
    }

    committedEnabled = enabled;
    reloadUncertain = false;
    mismatchRequiresRebuild = false;
    lastKnownProtectionActive = enabled && result?.webrtc_protection_active !== false;
    if (toggle) {
        toggle.checked = enabled;
        toggle.indeterminate = false;
    }

    if (!confirmed) {
        if (!silent) notifyWebrtcSavedStopped(enabled, result);
        return;
    }

    const drained = await drainConnectionsAfterRebuild(
        before,
        enabled,
        result,
        silent,
        coreGenAtStart,
        wasProtectionActive,
        hadPendingDrain,
    );
    if (!drained) return;
    if (silent) {
        if (result?.runtime_restore_success === false) {
            // Connections were already drained; mark mismatchRequiresRebuild so
            // a later unrelated CONFIG_UPDATED reload does not drain again while
            // keeping reloadUncertain set for retry detection.
            mismatchRequiresRebuild = true;
            markUncertain(enabled);
            throw new UncertainWebrtcReloadError(
                t('dnsRestoreFailed') || 'DNS Leak Protection could not be restored',
            );
        }
        return;
    }
    notifyWebrtcApplied(enabled, result);
}

/**
 * @param {boolean} before
 * @param {boolean} enabled
 * @param {boolean} persisted
 * @returns {Promise<boolean>} true when rollback write failed and saved/running states diverge
 */
async function rollbackWebrtcPreference(before, enabled, persisted) {
    const toggle = boundToggle;
    if (!persisted) {
        if (toggle) {
            toggle.checked = before;
            toggle.indeterminate = reloadUncertain;
        }
        return false;
    }
    try {
        await persistWebrtcPreference(before);
        committedEnabled = before;
        if (toggle) {
            toggle.checked = before;
            toggle.indeterminate = reloadUncertain;
        }
        return false;
    } catch (rollbackErr) {
        settingsLogger.error('Failed to roll back WebRTC leak protection setting', rollbackErr);
        committedEnabled = enabled;
        mismatchRequiresRebuild = true;
        markUncertain(enabled);
        return true;
    }
}

/**
 * Persist and apply the WebRTC leak protection preference.
 * Must run inside `webrtcQueue`.
 *
 * @param {boolean} enabled
 * @param {{ silent?: boolean }} [options]
 */
async function applyWebrtcChoice(enabled, { silent = false } = {}) {
    const toggle = boundToggle;
    const before = committedEnabled;
    if (appStore.get('isNetworkUpdating')) {
        if (toggle) {
            toggle.checked = before;
            toggle.indeterminate = reloadUncertain;
        }
        const busyMsg = t('updNetworkBusy')
            || 'Another network change is in progress. Try again when it finishes.';
        if (silent) throw new Error(busyMsg);
        showNotification(busyMsg, 'warning');
        return;
    }
    const coreGenAtStart = coreGeneration;
    const wasProtectionActive = lastKnownProtectionActive;
    const hadPendingDrain = reloadUncertain && !mismatchRequiresRebuild;
    uncertainGen += 1;
    appStore.set?.('isNetworkUpdating', true);
    const hadFocus = setToggleBusy(toggle, true);
    let persisted = false;
    try {
        await persistWebrtcPreference(enabled);
        persisted = true;
        const result = await prism.rebuildWithOverrides();
        await handleRebuildResult(
            before,
            enabled,
            result,
            silent,
            coreGenAtStart,
            wasProtectionActive,
            hadPendingDrain,
        );
    } catch (err) {
        if (err instanceof UncertainWebrtcReloadError) throw err;
        const rollbackFailed = await rollbackWebrtcPreference(before, enabled, persisted);
        if (silent) throw err;
        const failPrefix = enabled
            ? (t('webrtcEnableFailed') || 'Failed to enable WebRTC Leak Protection')
            : (t('webrtcDisableFailed') || 'Failed to disable WebRTC Leak Protection');
        const detail = `${failPrefix}: ${toError(err).message}`;
        if (rollbackFailed) {
            const mismatchNote = t('notifWebrtcRollbackFailed')
                || 'Failed to roll back the saved setting; it is not applied to the running core yet';
            showNotification(`${detail}\n${mismatchNote}`, 'error');
        } else {
            showNotification(detail, 'error');
        }
    } finally {
        appStore.set?.('isNetworkUpdating', false);
        setToggleBusy(toggle, false);
        const focusDisplaced = !document.activeElement || document.activeElement === document.body;
        if (hadFocus && focusDisplaced && toggle && boundToggle === toggle) toggle.focus();
    }
}

function confirmEnableWebrtc() {
    return showConfirmModal(
        t('webrtcConfirmTitle') || 'Enable WebRTC Leak Protection?',
        t('webrtcConfirmLead')
            || 'Routes STUN UDP traffic on ports 3478 and 19302 through the active proxy group in Rule mode so sites cannot probe your real IP via direct-routed STUN servers on those ports while keeping voice/video calls usable.',
        {
            confirmText: t('webrtcConfirmEnableBtn') || 'Enable',
            points: [
                {
                    tone: 'success',
                    label: t('webrtcConfirmEffectLabel') || 'Effect: ',
                    text: t('webrtcConfirmEffectText')
                        || 'Routes standard STUN UDP traffic (ports 3478 and 19302) through the proxy in Rule mode without disabling browser WebRTC.',
                },
                {
                    tone: 'danger',
                    label: t('webrtcConfirmReqLabel') || 'Requires TUN: ',
                    text: t('webrtcConfirmReqText')
                        || 'Only effective with TUN mode enabled (System Proxy does not intercept browser UDP) and a node that supports UDP forwarding.',
                },
                {
                    tone: 'danger',
                    label: t('webrtcConfirmTradeoffLabel') || 'Trade-off: ',
                    text: t('webrtcConfirmTradeoffText')
                        || 'Direct-routed voice/video calls and P2P apps using STUN will also route through the proxy, which may add latency or cause stutter if node UDP is unstable.',
                },
            ],
        },
    );
}

function clearUncertainState() {
    if (!reloadUncertain) return;
    reloadUncertain = false;
    mismatchRequiresRebuild = false;
    if (boundToggle) {
        boundToggle.indeterminate = false;
        boundToggle.checked = committedEnabled;
    }
}

function ensureLifecycleListeners() {
    if (busSubscribed) return;
    busSubscribed = true;
    Bus.on(Events.CORE_RESTARTED, () => {
        coreGeneration += 1;
        lastKnownProtectionActive = committedEnabled;
        clearUncertainState();
    });
    Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => {
        if (data?.reloaded === true) {
            lastKnownProtectionActive = committedEnabled || reloadUncertain;
        }
        if (data?.reloaded !== true || !reloadUncertain || mismatchRequiresRebuild) return;
        const gen = uncertainGen;
        const coreGen = coreGeneration;
        void webrtcQueue.run(async () => {
            if (!reloadUncertain || gen !== uncertainGen || coreGen !== coreGeneration) return;
            try {
                await closeAllConnections();
                if (gen === uncertainGen && coreGen === coreGeneration) clearUncertainState();
            } catch (err) {
                if (gen !== uncertainGen || coreGen !== coreGeneration) return;
                settingsLogger.warn('Closing connections after delayed WebRTC confirmation failed', err);
                showNotification(
                    t('notifWebrtcCloseConnectionsFailed')
                        || 'Rules updated, but existing connections could not be closed and may keep using the previous route',
                    'warning',
                );
            }
        });
    });
}

/**
 * Initialize the WebRTC leak protection toggle in Settings.
 *
 * @param {boolean} initialEnabled
 */
export function initWebrtcLeakProtection(initialEnabled) {
    const toggle = /** @type {HTMLInputElement | null} */ (document.getElementById('webrtc-leak-toggle'));
    const sameToggle = Boolean(toggle && boundToggle === toggle);
    boundToggle = toggle;
    committedEnabled = Boolean(initialEnabled);
    if (!sameToggle) {
        confirmingEnable = false;
        reloadUncertain = false;
        mismatchRequiresRebuild = false;
        lastKnownProtectionActive = committedEnabled;
        uncertainGen += 1;
    }
    ensureLifecycleListeners();
    if (!toggle) return;

    toggle.checked = committedEnabled;
    toggle.indeterminate = reloadUncertain;
    toggle.onchange = async () => {
        if (toggle.disabled) return;
        const requested = toggle.checked;
        if (requested) {
            // Keep the switch visually in its committed state (including any
            // uncertain indeterminate state cleared by native activation) until
            // the user confirms the trade-offs.
            toggle.checked = committedEnabled;
            toggle.indeterminate = reloadUncertain;
            if (confirmingEnable) return;
            confirmingEnable = true;
            const genBeforeConfirm = resetGen;
            let confirmed = false;
            try {
                confirmed = await confirmEnableWebrtc();
            } finally {
                confirmingEnable = false;
            }
            if (boundToggle !== toggle) return;
            if (!confirmed || genBeforeConfirm !== resetGen) {
                toggle.checked = committedEnabled;
                toggle.indeterminate = reloadUncertain;
                return;
            }
            if (committedEnabled && !reloadUncertain && !mismatchRequiresRebuild) {
                toggle.checked = true;
                toggle.indeterminate = reloadUncertain;
                return;
            }
            toggle.checked = true;
        }
        await webrtcQueue.run(() => applyWebrtcChoice(requested));
    };
}

/**
 * Reset WebRTC leak protection back to its default (off) for Restore Defaults.
 *
 * @param {{ allowRebuild?: boolean }} [options]
 */
export async function resetWebrtcLeakProtection({ allowRebuild = true } = {}) {
    resetGen += 1;
    await webrtcQueue.run(async () => {
        const wasEnabled = committedEnabled || reloadUncertain || Boolean(boundToggle?.checked);
        if (wasEnabled) {
            if (!allowRebuild) {
                // Still persist `false` on disk so a later core restart in
                // Restore Defaults (such as disabling TUN) reads the reset
                // preference instead of resurrecting WebRTC rules, while
                // deferring the live rebuild until global overrides are cleared.
                await persistWebrtcPreference(false);
                committedEnabled = false;
                mismatchRequiresRebuild = true;
                markUncertain(false);
                throw new Error('Deferred WebRTC reset rebuild until global overrides are cleared');
            }
            await applyWebrtcChoice(false, { silent: true });
            return;
        }
        await persistWebrtcPreference(false);
        committedEnabled = false;
        reloadUncertain = false;
        mismatchRequiresRebuild = false;
        lastKnownProtectionActive = false;
        if (boundToggle) {
            boundToggle.checked = false;
            boundToggle.indeterminate = false;
        }
    });
}
