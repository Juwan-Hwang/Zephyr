// @ts-check
/**
 * TUN toggle logic - manage TUN virtual adapter mode.
 * Extracted from ui.js for modularity.
 */

import { invoke, getCurrentWindow, coreReplacements, coreReplacementInProgress, bundledWriteRun, ownsWriteRun, refreshKernelSession } from '../api.js';
import { restartCore, getConfig, switchBundledTun, connectTunService, installTunService } from '../kernel-client.js';
import { tunLogger } from '../utils/logger.js';
import { showNotification, showConfirmModal } from './notifications.js';
import { translations, currentLang, t as translate } from '../i18n.js';
import { appStore } from './state.js';
import { COMMANDS } from '@zephyr/shared';
import { postRestartRecovery, restartedProfile } from './lifecycle.js';
import { renderTunStatus } from './tun-status.js';
import { Bus, Events } from './events.js';

// Records the TUN preference only, for callers that
// have already applied TUN to the running core themselves — `patch_settings`
// now rejects a non-null `tun_enabled`, which is the owner-path split this
// command exists to serve.
const RECORD_TUN_ENABLED = COMMANDS.RECORD_TUN_ENABLED;

/** Only after a foreground TUN or protection retry. The native installer
 * returns a fresh handshake, not just the elevated command's exit status.
 * @param {() => boolean} [current]
 */
export async function requestWindowsTunService(current = () => true) {
    if (!/windows/i.test(navigator.userAgent) && !/^win/i.test(navigator.platform)) return;
    const status = await connectTunService();
    if (status?.state === 'ready') return;
    if (!['not_installed', 'outdated', 'not_authorized'].includes(status?.state)) throw new Error('Service unavailable');
    if (!current() || !await showConfirmModal('Zephyr TUN', `${translate('kernelExtInstall')}: Zephyr Windows Service`) || !current()) {
        throw new Error('canceled');
    }
    if ((await installTunService())?.state !== 'ready') throw new Error('Service unavailable');
    Bus.emit(Events.TUN_SERVICE_CHANGED);
}

/** Read TUN with the native identity that must still own its preference write. */
async function readTunObservation() {
    const instance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION);
    const config = await getConfig();
    const after = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION);
    if (!Number.isSafeInteger(instance) || instance !== after) throw new Error('TUN_RECORD_RETIRED: the observed core was replaced');
    return { config, instance };
}

/** Re-syncs every mirrored TUN switch from the home toggle (see `mirrorTunToggle`). */
/** @type {Set<() => void>} */
const mirrorSyncs = new Set();

export function syncTunMirrors() {
    for (const sync of mirrorSyncs) sync();
}

/**
 * Drive a secondary TUN switch (the console page's) through the home toggle.
 *
 * The home toggle owns the whole flow: authorisation, errors, rollback and the
 * success notice. A secondary switch only forwards the user's click to it and
 * then follows the settled state. Subscribing to `appStore.isTunEnabled` alone
 * is not enough: a failed switch rolls back without changing the store (it was
 * `false` before and is `false` after), so no change event fires and a switch
 * bound only to the store kept showing TUN as on after a failed start, e.g.
 * without administrator rights. Hence the explicit re-read once a switch
 * settles (and on rollback, via `syncTunMirrors`).
 *
 * The re-read takes the store, not the home checkbox: once a switch settles the
 * two agree, but the console is built before startup binds the home checkbox,
 * which until then reads unchecked even with TUN on.
 *
 * @param {HTMLInputElement} toggle
 * @returns {() => void} Detaches the switch.
 */
export function mirrorTunToggle(toggle) {
    const home = () => /** @type {HTMLInputElement|null} */ (document.getElementById('tun-proxy-toggle'));
    const sync = () => {
        toggle.checked = !!appStore.get('isTunEnabled');
        toggle.indeterminate = home()?.indeterminate === true;
        toggle.dispatchEvent(new Event('tun-state-synced'));
    };
    // Mounted while a switch is already in flight: the subscription below
    // only reports changes, so start from the current state.
    if (appStore.get('isNetworkUpdating')) {
        toggle.disabled = true;
        toggle.setAttribute('aria-busy', 'true');
    }
    const unsubs = [
        // A store change carries the new state (tray, Restore Defaults) even
        // before the home toggle has caught up.
        appStore.subscribe('isTunEnabled', sync),
        // No second click while a switch is in flight; re-read when it settles.
        appStore.subscribe('isNetworkUpdating', (/** @type {boolean} */ busy) => {
            toggle.disabled = !!busy;
            if (busy) toggle.setAttribute('aria-busy', 'true');
            else toggle.removeAttribute('aria-busy');
            if (!busy) sync();
        }),
    ];
    const onChange = () => {
        const el = home();
        // Before initTunToggle has wired the home switch a click there does
        // nothing: put this one back rather than show a change that never ran.
        if (!el?.onchange) { sync(); return; }
        el.checked = toggle.checked;
        el.dispatchEvent(new Event('change', { bubbles: true }));
    };
    toggle.addEventListener('change', onChange);
    toggle.disabled = !!appStore.get('isNetworkUpdating');
    mirrorSyncs.add(sync);
    sync();
    return () => {
        toggle.removeEventListener('change', onChange);
        mirrorSyncs.delete(sync);
        for (const off of unsubs) off();
    };
}

/**
 * Show the main window before a prompt the user must answer. A switch started
 * from the tray while the window is closed to the tray would otherwise wait on
 * an invisible dialog, keeping every later switch blocked until it is opened.
 *
 * @returns {Promise<boolean>} False when the window could not be shown and is
 *   still hidden: the caller must not open a prompt nobody can see.
 */
async function revealMainWindow() {
    // This webview's own window, shown in place: `show_main_window` could
    // recreate it (stale heartbeat) and drop the flow that is running here.
    let win;
    try {
        win = getCurrentWindow();
        await win.show();
    } catch (err) {
        tunLogger.warn('could not show the window for the TUN prompt', err);
        // Already on screen (only the show call failed): the prompt is visible.
        return win ? await win.isVisible().catch(() => false) : false;
    }
    try {
        await win.setFocus();
    } catch (err) {
        tunLogger.warn('could not focus the window for the TUN prompt', err);
    }
    return true;
}

/**
 * @param {{run: import('../kernel-client/session.js').RunRef, stops: number}} retry Authorized Linux restart.
 * @returns {Promise<any>} what restartCore returned
 */
async function restartOnCurrentProfile(retry) {
    await refreshKernelSession({ notify: true });
    if (!ownsWriteRun(retry.run) || !Number.isSafeInteger(retry.stops) || retry.stops < 0) throw new Error('TUN_RECORD_RETIRED');
    const coreResult = await restartCore('', [], retry);
    const requested = coreResult.active_config ?? '';
    const recovery = await postRestartRecovery(restartedProfile(coreResult, requested));
    // The restart itself worked; say what did not come back, as the other
    // restarts do.
    if (recovery?.failed) {
        const t = /** @type {any} */ (translations)[currentLang] || {};
        showNotification(t.restartRecoveryWarn || 'The core restarted, but some proxy choices, patches or overrides couldn’t be restored.', 'warning');
    }
    return coreResult;
}

export function initTunToggle() {
    const toggle = /** @type {HTMLInputElement|null} */ (document.getElementById('tun-proxy-toggle'));
    const statusText = document.getElementById('tun-status-text');
    const spinner = document.getElementById('tun-spinner');
    if (!toggle) return;

    toggle.onchange = async () => {
        if (appStore.get('isNetworkUpdating')) {
            toggle.checked = !toggle.checked;
            return;
        }

        const enable = toggle.checked;
        const wasUnknown = toggle.dataset.tunUnknown === '1';
        const priorValue = Boolean(appStore.get('isTunEnabled'));
        /** @type {Record<string, string>} */
        const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[currentLang]);
        if (toggle.dataset.tunUnconfirmedInstance !== undefined) {
            toggle.checked = priorValue;
            toggle.indeterminate = true;
            showNotification(`${t.unknown || 'Unknown'}\n${t.requireRestart || 'Restart the core, then retry.'}`, 'warning');
            syncTunMirrors();
            return;
        }
        const showUnknown = () => {
            toggle.checked = Boolean(appStore.get('isTunEnabled'));
            toggle.indeterminate = true;
            toggle.dataset.tunUnknown = '1';
            if (statusText) {
                statusText.textContent = t.unknown || 'Unknown';
                statusText.dataset.i18n = 'unknown';
                statusText.classList.remove('text-accent');
            }
        };
        const isMac = navigator.platform.toLowerCase().includes('mac');
        const isWindows = navigator.userAgent.toLowerCase().includes('windows') || /^win/i.test(navigator.platform);
        appStore.set('isNetworkUpdating', true);

        // Show loading state
        if (spinner) spinner.classList.remove('hidden');
        if (statusText) {
            statusText.textContent = t.configuringTun;
            // Keep the i18n key in step so a language switch mid-toggle
            // re-translates "configuring" instead of the previous state.
            statusText.dataset.i18n = 'configuringTun';
            statusText.classList.add('text-accent');
        }

        // Set when the requested state was committed but a later step failed. The UI
        // keeps the committed state and suppresses the success notice rather than
        // claiming the whole operation worked.
        let committedWithLaterFailure = false;
        let tunWriteAcknowledged = false;
        let tunRuntimeUnconfirmed = false;
        /** @type {number|null} */
        let tunWriteGeneration = null;
        /** @type {number|null} */
        let tunWriteInstance = null;
        const currentTunWrite = () => tunWriteGeneration === null
            || (tunWriteGeneration === coreReplacements() && !coreReplacementInProgress());

        const initialRun = bundledWriteRun();
        const switchHosted = async () => {
            const controller = new AbortController();
            const cancel = () => controller.abort();
            window.addEventListener('pagehide', cancel, { once: true });
            let submitted = false;
            try {
                if (!initialRun || !await revealMainWindow() || !ownsWriteRun(initialRun) || controller.signal.aborted) {
                    throw new Error('TUN prompt unavailable');
                }
                if (isWindows && enable) {
                    const current = () => ownsWriteRun(initialRun) && !controller.signal.aborted;
                    await requestWindowsTunService(current);
                    if (!current()) throw new Error('canceled');
                }
                submitted = true;
                const result = await switchBundledTun(initialRun, enable, controller.signal);
                if (!ownsWriteRun(result.run)) throw new Error('Superseded TUN handoff');
                toggle.checked = result.actual;
                toggle.indeterminate = false;
                delete toggle.dataset.tunUnknown;
                appStore.set('isTunEnabled', result.actual);
                renderTunStatus(statusText, result.actual);
                Bus.emit(Events.CORE_RESTARTED, { activeConfig: result.activeConfig, trafficUpdated: true, prepared: true, dnsOverlay: false });
                if (result.actual !== enable) showNotification(t.kernelRolledBack, 'warning');
                else showNotification(enable ? t.tunEnabled : t.tunDisabled, 'success');
            } catch (err) {
                const blocked = err && typeof err === 'object' && 'status' in err && err.status === 'blocked';
                if (statusText?.dataset.i18n === 'configuringTun') {
                    if ((!submitted || blocked) && initialRun && ownsWriteRun(initialRun) && !wasUnknown) {
                        toggle.checked = priorValue;
                        toggle.indeterminate = false;
                        renderTunStatus(statusText, priorValue);
                    } else showUnknown();
                }
                const state = blocked && /** @type {any} */ (err).reason?.state;
                if (state === 'cancelled' || /^(Error: )?canceled$/.test(String(err))) showNotification(t.tunAuthCanceled, 'info');
                else if (state === 'rebuild_profile') showNotification(t.kernelReapplyProfile, 'warning');
                else if (submitted && !blocked) showNotification(t.kernelRecoveryWarning, 'warning');
                else showNotification(isMac ? t.tunToggleFailed : t.tunWindowsServiceFailed, 'error');
            } finally {
                window.removeEventListener('pagehide', cancel);
            }
        };
        /** @param {import('../kernel-client/session.js').RunRef|null} run */
        const applyLiveTun = async run => {
            // Share the native config lock with full DNS overlay reloads.
            tunWriteGeneration = coreReplacements();
            const instance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION).catch(() => {
                throw new Error('TUN_RECORD_UNCONFIRMED: core identity unavailable');
            });
            if (!Number.isSafeInteger(instance)) throw new Error('TUN_RECORD_UNCONFIRMED: core identity unavailable');
            if (!run || run.instance !== instance) throw new Error('TUN_RECORD_RETIRED');
            tunWriteInstance = instance;
            if (!currentTunWrite()) throw new Error('TUN_RECORD_RETIRED');
            // The native writer reads the switch before releasing the config lock.
            // A null result acknowledges the PATCH, but needs a follow-up read.
            const actual = await invoke(COMMANDS.APPLY_RUNTIME_TUN, { enable, run });
            tunWriteAcknowledged = true;
            if (!currentTunWrite() || !ownsWriteRun(run)) throw new Error('TUN_RECORD_RETIRED');
            if (typeof actual !== 'boolean') {
                throw new Error('TUN_UPDATE_UNCONFIRMED: the applied state could not be read');
            }
            if (actual !== enable) {
                throw new Error(t.tunRejected || "Core rejected TUN mode change");
            }
            // Recorded only now that the core has confirmed the change.
            // Writing it earlier would leave `settings.json` holding a value
            // the core refused, and `start_core_inner` injects that flag into
            // every later `run_config.yaml` — so each start would try to bring
            // TUN up again, on a platform where the user may have declined the
            // permission prompt or where the core lacks the rights.
            //
            // A preference-write failure at this point must not roll the UI
            // back either: the core has already made the change, so reverting
            // the toggle would make it disagree with the running core.
            try {
                await invoke(RECORD_TUN_ENABLED, { enable, alreadyApplied: true, expectedInstance: instance, run });
            } catch (recordErr) {
                tunRuntimeUnconfirmed = String(recordErr).includes('TUN_UPDATE_UNCONFIRMED');
                if (tunRuntimeUnconfirmed) throw recordErr;
                if (/TUN_RECORD_RETIRED|TUN_RECORD_UNCONFIRMED/.test(String(recordErr))) throw recordErr;
                tunLogger.error('failed to record tun_enabled after core confirmed TUN', recordErr);
                committedWithLaterFailure = true;
                showNotification(
                    enable ? t.tunPrefSaveFailed : t.tunPrefSaveFailedOff,
                    'warning'
                );
            }
        };

        try {
            if (isWindows || isMac) {
                await switchHosted();
                return;
            }
            await applyLiveTun(initialRun);
            if (!currentTunWrite()) {
                if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                return;
            }
            appStore.set('isTunEnabled', enable);

            if (!committedWithLaterFailure) {
                showNotification(enable ? t.tunEnabled : t.tunDisabled, 'success');
            }

            toggle.indeterminate = false;
            delete toggle.dataset.tunUnknown;
            renderTunStatus(statusText, enable);
        } catch (err) {
            // The prompts below replace this error with their own message: keep it in the log.
            tunLogger.error(`TUN ${enable ? 'enable' : 'disable'} failed`, err);
            const reason = String(err);
            if (reason.includes('TUN_UPDATE_UNCONFIRMED') && (!tunWriteAcknowledged || tunRuntimeUnconfirmed)) {
                // A failed restart can advance the renderer's generation while
                // the original native process and its unanswered write survive.
                toggle.dataset.tunUnconfirmedInstance = tunWriteInstance === null ? 'unknown' : String(tunWriteInstance);
            }
            if (!currentTunWrite()) {
                if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                return;
            }
            if (reason.includes('TUN_RECORD_RETIRED')) {
                if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                return;
            }
            if (reason.includes('TUN_RECORD_UNCONFIRMED')) {
                showUnknown();
                showNotification(t.unknown || 'Unknown', 'warning');
                return;
            }
            if (reason.includes('TUN_UPDATE_POISONED')) {
                if (wasUnknown) showUnknown();
                else {
                    toggle.checked = priorValue;
                    toggle.indeterminate = false;
                    renderTunStatus(statusText, priorValue);
                }
                showNotification(t.requireRestart || 'Restart the application, then retry.', 'warning');
                return;
            }
            if (reason.includes('TUN_UPDATE_UNCONFIRMED')) {
                if (!tunWriteAcknowledged || tunRuntimeUnconfirmed) {
                    // A timed-out PATCH can land after a subsequent GET. Only
                    // a confirmed replacement ends this uncertain write.
                    toggle.dataset.tunUnconfirmedInstance = tunWriteInstance === null ? 'unknown' : String(tunWriteInstance);
                    showUnknown();
                    showNotification(`${t.unknown || 'Unknown'}\n${t.requireRestart || 'Restart the core, then retry.'}`, 'warning');
                    return;
                }
                // Never credit the previous write with a replacement's answer.
                if (coreReplacementInProgress()) { showUnknown(); return; }
                const coreAtRead = coreReplacements();
                const observation = await readTunObservation().catch(() => null);
                const actual = /** @type {any} */ (observation?.config)?.tun?.enable;
                if (coreReplacementInProgress() || coreReplacements() !== coreAtRead
                    || !initialRun || !ownsWriteRun(initialRun) || (observation && observation.instance !== tunWriteInstance)) {
                    if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                    return;
                }
                toggle.indeterminate = typeof actual !== 'boolean';
                if (typeof actual === 'boolean') {
                    if (actual !== enable) {
                        delete toggle.dataset.tunUnknown;
                        toggle.checked = actual;
                        toggle.indeterminate = false;
                        appStore.set('isTunEnabled', actual);
                        renderTunStatus(statusText, actual);
                        showNotification(t.tunRejected || 'Core rejected TUN mode change', 'error');
                        return;
                    }
                    try {
                        await invoke(RECORD_TUN_ENABLED, { enable: actual, alreadyApplied: true, expectedInstance: observation?.instance, run: initialRun });
                    } catch (recordErr) {
                        tunLogger.error('failed to record TUN after follow-up confirmation', recordErr);
                        if (coreReplacementInProgress() || coreReplacements() !== coreAtRead) {
                            if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                            return;
                        }
                        if (String(recordErr).includes('TUN_UPDATE_UNCONFIRMED')) {
                            toggle.dataset.tunUnconfirmedInstance = tunWriteInstance === null ? 'unknown' : String(tunWriteInstance);
                            showUnknown();
                            showNotification(`${t.unknown || 'Unknown'}\n${t.requireRestart || 'Restart the core, then retry.'}`, 'warning');
                            return;
                        }
                        if (/TUN_RECORD_RETIRED|TUN_RECORD_UNCONFIRMED/.test(String(recordErr))) {
                            if (currentTunWrite()) showUnknown();
                            return;
                        }
                        showNotification(actual ? t.tunPrefSaveFailed : t.tunPrefSaveFailedOff, 'warning');
                    }
                    if (coreReplacementInProgress() || coreReplacements() !== coreAtRead) {
                        if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                        return;
                    }
                    delete toggle.dataset.tunUnknown;
                    toggle.checked = actual;
                    toggle.indeterminate = false;
                    appStore.set('isTunEnabled', actual);
                    renderTunStatus(statusText, actual);
                } else {
                    showUnknown();
                    showNotification(t.unknown || 'Unknown', 'warning');
                }
                return;
            }
            if (reason.includes('TUN_UPDATE_BUSY')) {
                if (wasUnknown) showUnknown();
                else {
                    toggle.checked = priorValue;
                    toggle.indeterminate = false;
                    renderTunStatus(statusText, priorValue);
                }
                showNotification(t.consoleSubUpdateBusy || 'Another network change is in progress. Try again shortly.', 'warning');
                return;
            }
            if (wasUnknown) showUnknown();
            else {
                toggle.checked = !enable;
                appStore.set('isTunEnabled', !enable);
                renderTunStatus(statusText, !enable);
            }
            // The prompts below keep the switch busy; show the rollback now.
            syncTunMirrors();

            const ua = navigator.userAgent.toLowerCase();
            const isLinux = ua.includes('linux');
            // Window still hidden: report the failure below instead of a prompt nobody sees.
            if (isLinux && enable && await revealMainWindow()) {
                const grantPermission = await showConfirmModal(
                    'TUN',
                    t.tunLinuxPermissionPrompt ||
                    'TUN mode requires network capabilities and polkit rules.\nGrant permission now?'
                );
                if (!grantPermission) {
                    showNotification(t.tunAuthCanceled || 'Authorization canceled', 'info');
                }
                if (grantPermission) {
                    let permissionGranted = false;
                    let stops;
                    try {
                        stops = await invoke(COMMANDS.GRANT_LINUX_PERMISSION, { run: initialRun });
                        permissionGranted = true;
                    } catch (grantErr) {
                        tunLogger.error('Linux TUN permission grant failed', grantErr);
                        if (grantErr === 'canceled') {
                            showNotification(t.tunAuthCanceled || 'Authorization canceled', 'error');
                        } else {
                            showNotification(t.tunLinuxPermissionFailed || 'Failed to grant permission', 'error');
                        }
                    }

                    if (permissionGranted) {
                        if (!initialRun || initialRun.instance !== tunWriteInstance || !currentTunWrite()) {
                            showUnknown();
                            return;
                        }
                        showNotification(t.tunLinuxPermissionGranted || 'Permission granted. Restarting core...', 'success');
                        // Linux picks up file capabilities on exec. Keep the old
                        // preference through admission and enable TUN on the new
                        // process only after confirming ownership. No extra stop
                        // or fallback restart may interrupt a surviving process.
                        tunWriteAcknowledged = false;
                        try {
                            const started = await restartOnCurrentProfile({ run: initialRun, stops });
                            const next = bundledWriteRun();
                            if (!next || next.session !== initialRun.session || next.instance <= initialRun.instance
                                || next.instance !== started.run?.instance) throw new Error('TUN_RECORD_RETIRED');
                            await applyLiveTun(next);
                            if (!currentTunWrite()) throw new Error('TUN_RECORD_RETIRED');
                            appStore.set('isTunEnabled', true);
                            toggle.checked = true;
                            toggle.indeterminate = false;
                            delete toggle.dataset.tunUnknown;
                            renderTunStatus(statusText, true);
                            if (!committedWithLaterFailure) showNotification(t.tunEnabled, 'success');
                        } catch (retryErr) {
                            const message = String(retryErr);
                            if (message.includes('TUN_UPDATE_UNCONFIRMED') && (!tunWriteAcknowledged || tunRuntimeUnconfirmed)) {
                                toggle.dataset.tunUnconfirmedInstance = String(tunWriteInstance);
                            }
                            if (!ownsWriteRun(initialRun) || /TUN_RECORD_RETIRED|UNCONFIRMED/.test(message)) showUnknown();
                            showNotification(t.tunFailed || 'TUN mode failed after permission grant', 'error');
                        }
                    }
                }
            } else {
                // Both messages are about turning TUN on (and the advice
                // in them about rights); a failed disable gets its own.
                if (enable) showNotification(t.tunFailed, 'error');
                else showNotification(t.tunToggleFailed || 'TUN toggle failed', 'error');
            }

        } finally {
            if (spinner) spinner.classList.add('hidden');
            syncTunMirrors();
            appStore.set('isNetworkUpdating', false);
        }
    };
}
