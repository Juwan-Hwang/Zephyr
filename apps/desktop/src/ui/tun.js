// @ts-check
/**
 * TUN toggle logic - manage TUN virtual adapter mode.
 * Extracted from ui.js for modularity.
 */

import { closeAllConnections, invoke, restartCore, setSecret, getConfig, getCurrentWindow, whileCoreReplaced, coreReplacements, coreReplacementInProgress } from '../api.js';
import { tunLogger } from '../utils/logger.js';
import { setWsSecret } from '../websocket.js';
import { showNotification, showConfirmModal } from './notifications.js';
import { translations, currentLang } from '../i18n.js';
import { appStore } from './state.js';
import { COMMANDS } from '@zephyr/shared';
import { postRestartRecovery, restartedProfile } from './lifecycle.js';
import { currentProfile } from './active-profile.js';
import { renderTunStatus } from './tun-status.js';
import { Bus, Events } from './events.js';
import { chooseWindowsTunPrivilege, INSTALLABLE_SERVICE_STATES, CORE_STOPPED_PREFIX } from './tun-privilege.js';

/**
 * The backend's answer when the user stopped the core before a root restart
 * ran (`core_process::CORE_STOPPED_BEFORE_START`).
 */
const CORE_STOPPED_BEFORE_START = 'core was stopped by the user before the start ran';
/** The backend's answer when the user stopped the core during the root restart (`CORE_STOPPED_MEANWHILE`). */
const CORE_STOPPED_MEANWHILE = 'core was stopped by the user meanwhile';
/** Marks a privilege-grant restart whose core came back running without TUN. */
const TUN_NOT_ACTIVE = 'TUN_NOT_ACTIVE';

// Records the TUN preference only, for callers that
// have already applied TUN to the running core themselves — `patch_settings`
// now rejects a non-null `tun_enabled`, which is the owner-path split this
// command exists to serve.
const RECORD_TUN_ENABLED = COMMANDS.RECORD_TUN_ENABLED;

/** Read TUN with the native identity that must still own its preference write. */
async function readTunObservation() {
    const instance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION);
    const config = await getConfig();
    const after = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION);
    if (!Number.isSafeInteger(instance) || instance !== after) throw new Error('TUN_RECORD_RETIRED: the observed core was replaced');
    return { config, instance };
}

/** @param {boolean} enable @param {(instance: number) => void} [onInstance] */
async function recordCurrentTun(enable, onInstance) {
    const expectedInstance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION);
    if (!Number.isSafeInteger(expectedInstance)) throw new Error('TUN_RECORD_RETIRED: core identity unavailable');
    onInstance?.(expectedInstance);
    await invoke(RECORD_TUN_ENABLED, { enable, alreadyApplied: true, expectedInstance });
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
 * Windows: TUN needs a core with administrator rights, the counterpart of
 * the macOS root restart and the Linux permission grant. Two ways get one:
 * the TUN service (Windows asks once to install it, then every start runs the
 * core through it, with no restart of Zephyr and no further prompt), or
 * relaunching the whole app as administrator. When the process is already
 * elevated it reports the failure itself (neither would help).
 *
 * @param {Record<string, string>} t
 * @param {(notice: string) => Promise<boolean>} restartIntoTun records TUN as on
 *   and restarts the core, which then runs through the service; false when
 *   TUN could not be recorded, so nothing was restarted.
 * @returns {Promise<boolean>} Whether the failure was reported here: true
 *   once this told the user something (or ran the chosen fix); false when
 *   elevation could not be checked, the window could not be shown for the
 *   prompt, or the user declined, so the caller reports the original failure.
 */
async function offerWindowsTunPrivilege(t, restartIntoTun) {
    const elevated = await invoke(COMMANDS.IS_PROCESS_ELEVATED).catch(() => null);
    if (elevated === true) {
        // Already administrator: "run as administrator" would be wrong advice.
        showNotification(t.tunFailedElevated || "Couldn't turn on TUN mode. Check the core log for details", 'error');
        return true;
    }
    if (elevated !== false) return false;
    // A standard account can't elevate as itself (nor install the service):
    // say so instead of offering a fix that fails.
    if (await invoke(COMMANDS.CAN_ELEVATE_AS_SELF).catch(() => null) === false) {
        showNotification(t.tunWindowsNotAdmin || 'TUN mode needs administrator rights, and this Windows account is not an administrator', 'error');
        return true;
    }
    /** @type {{ runningCorePrivileged?: boolean, serviceRunsCore?: boolean } | null} */
    const privilege = await invoke(COMMANDS.GET_TUN_PRIVILEGE).catch(() => null);
    if (privilege?.runningCorePrivileged === true) {
        // The core already runs with administrator rights (through the
        // service): restarting it would only drop connections.
        showNotification(t.tunFailedElevated || "Couldn't turn on TUN mode. Check the core log for details", 'error');
        return true;
    }
    const service = await invoke(COMMANDS.GET_TUN_SERVICE_STATUS).catch(() => null);
    if (service?.state === 'ready' && privilege?.serviceRunsCore !== false) {
        // The service is installed for this account, but the running core was
        // started without it (it was installed after the start): a restart
        // runs the core through it, with no prompt.
        await restartIntoTun(t.tunServiceRestarting || 'Restarting the core through the TUN service...');
        return true;
    }
    // A prompt in a window that stayed hidden would hold the switch forever.
    if (!(await revealMainWindow())) return false;
    /** @type {'service' | 'relaunch' | null} */
    let choice;
    if (privilege?.serviceRunsCore !== false && INSTALLABLE_SERVICE_STATES.has(service?.state)) {
        choice = await chooseWindowsTunPrivilege(t, { outdated: service?.state === 'outdated' });
    } else {
        // No service to offer (a portable build, its status is unknown, or the
        // service would not run this core: a legacy core name or a core folder
        // on a network share, so installing it could not turn TUN on): the
        // administrator relaunch is the only way.
        const relaunch = await showConfirmModal(
            'TUN',
            t.tunWindowsAdminPrompt || 'TUN mode needs administrator rights. Restart Zephyr as administrator?'
        );
        choice = relaunch ? 'relaunch' : null;
    }
    // Declined: the failure may not be about rights at all, so report it as is.
    if (choice === 'service') return installServiceForTun(t, restartIntoTun);
    if (choice === 'relaunch') {
        await relaunchAsAdminForTun(t);
        return true;
    }
    return false;
}

/**
 * Start the core again after a service change stopped the one the service
 * ran (it now runs through the new service, or locally without it).
 * @param {Record<string, string>} t
 * @param {string} failedNotice
 */
async function restartStoppedCore(t, failedNotice) {
    try {
        const coreResult = await restartOnCurrentProfile();
        if (coreResult?.secret) {
            setSecret(coreResult.secret);
            setWsSecret(coreResult.secret);
        }
    } catch (restartErr) {
        tunLogger.error('Core restart after a TUN service change failed', restartErr);
        showNotification(failedNotice, 'error');
    }
}

/**
 * Install the TUN service (one UAC prompt), then restart the core with TUN.
 * @param {Record<string, string>} t
 * @param {(notice: string) => Promise<boolean>} restartIntoTun
 * @returns {Promise<boolean>} always true: the outcome was reported here.
 */
async function installServiceForTun(t, restartIntoTun) {
    /** @type {{ coreStopped?: boolean } | null} */
    let status;
    try {
        status = await invoke(COMMANDS.INSTALL_TUN_SERVICE);
    } catch (err) {
        tunLogger.error('TUN service install failed', err);
        if (err === 'canceled') {
            showNotification(t.tunAuthCanceled || 'Authorization canceled', 'error');
        } else if (err === 'not_admin_user') {
            showNotification(t.tunWindowsNotAdmin || 'TUN mode needs administrator rights, and this Windows account is not an administrator', 'error');
        } else {
            showNotification(t.tunServiceInstallFailed || 'Could not install the TUN service. You can restart Zephyr as administrator instead.', 'error');
        }
        if (typeof err === 'string' && err.startsWith(CORE_STOPPED_PREFIX)) {
            // An update that failed half way stopped the core the old
            // service ran: start it again (now without the service).
            Bus.emit(Events.TUN_SERVICE_CHANGED);
            await restartStoppedCore(t, t.tunServiceChangeRestartFailed || 'The TUN service change failed and the core stopped; it could not be restarted');
        }
        return true;
    }
    Bus.emit(Events.TUN_SERVICE_CHANGED);
    const restarted = await restartIntoTun(t.tunServiceInstalled || 'TUN service installed. Restarting core...');
    // TUN could not be recorded, so nothing was restarted: an update that
    // stopped the core the old service ran must still bring it back.
    if (!restarted && status?.coreStopped) {
        await restartStoppedCore(t, t.tunServiceInstallRestartFailed || 'The TUN service was installed, but the core failed to restart');
    }
    return true;
}

/**
 * Relaunch Zephyr as administrator with TUN recorded as on.
 * @param {Record<string, string>} t
 */
async function relaunchAsAdminForTun(t) {
    try {
        // On success the app exits and the elevated instance starts with TUN on.
        await invoke(COMMANDS.RESTART_AS_ADMIN, { enableTun: true });
    } catch (err) {
        tunLogger.error('Windows elevated relaunch failed', err);
        if (err === 'canceled') {
            showNotification(t.tunAuthCanceled || 'Authorization canceled', 'error');
        } else if (err === 'not_admin_user') {
            showNotification(t.tunWindowsNotAdmin || 'TUN mode needs administrator rights, and this Windows account is not an administrator', 'error');
        } else if (typeof err === 'string' && err.startsWith('pref_save_failed')) {
            showNotification(t.tunPrefSaveFailedNotEnabled, 'warning');
        } else {
            showNotification(t.tunWindowsRelaunchFailed || 'Could not restart as administrator', 'error');
        }
    }
}

/**
 * Restart the core on the profile it is running, as the other restarts do:
 * when that file fails to load and the core falls back to another profile
 * (or the minimal config), keep and report the fallback, and run recovery
 * for the profile that actually loaded rather than the requested one.
 * @returns {Promise<any>} what restartCore returned
 */
export async function restartOnCurrentProfile() {
    const settings = await invoke(COMMANDS.GET_SETTINGS);
    const requested = currentProfile(settings, 'config.yaml');
    const coreResult = await restartCore(requested, settings.custom_args || []);
    // Imported lazily, as the proxies page restart does, so loading this
    // module does not load the subscription settings with it.
    const { keepFallbackProfile } = await import('./settings/subscriptions.js');
    await keepFallbackProfile(coreResult, requested);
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

    /**
     * Attempt to recover from a TUN root-start failure by restarting the core.
     */
    async function recoverFromRootStartFailure() {
        try {
            await restartOnCurrentProfile();
        } catch (recoverErr) {
            tunLogger.error('recovery failed', recoverErr);
        }
    }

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

        /**
         * After a privilege grant (the Linux permission, the Windows TUN
         * service): record TUN as on and restart the core, which now gets
         * the rights it lacked. A failed restart records TUN off again and
         * brings the core back without it.
         * @param {string} grantedNotice what the grant did, shown before the restart
         * @returns {Promise<boolean>} false when TUN could not be recorded as
         *   on, so nothing was restarted
         */
        const restartIntoTun = async (grantedNotice) => {
            try {
                // Recorded *before* anything is restarted, and a
                // failure here ends the flow rather than continuing.
                //
                // The restart regenerates `run_config.yaml` from the
                // stored preference, and `prepare_runtime_config`
                // lets `tun_enabled` override whatever the live patch
                // wrote. So with this write failed, restarting would
                // set `tun.enable: false` and bring the core up
                // without TUN — the restart would undo the change it
                // was meant to apply, and the toggle would then claim
                // TUN is on while the running core has no TUN.
                //
                // Letting it throw is not an option either:
                // `catch (retryErr)` would record `false` (correct),
                // but it also runs a fallback restart — and the core
                // was never stopped in this path, so that restarts a
                // healthy core and blames it for a settings write.
                // Leaving the core as it is keeps the state exactly
                // as it was before the privilege grant.
                await invoke(RECORD_TUN_ENABLED, { enable: true, alreadyApplied: false });
            } catch (recordErr) {
                tunLogger.error('failed to record tun_enabled after the privilege grant', recordErr);
                showNotification(
                    t.tunPrefSaveFailedNotEnabled,
                    'warning'
                );
                return false;
            }
            showNotification(grantedNotice, 'success');
            try {
                try { await invoke(COMMANDS.STOP_CORE); } catch (_) {}
                const coreResult = await restartOnCurrentProfile();
                if (coreResult?.secret) {
                    setSecret(coreResult.secret);
                    setWsSecret(coreResult.secret);
                }
                // Best-effort, as on the normal TUN path: the core
                // is up with TUN by now, so a rejection here must
                // not reach the retry-failure handling below.
                await closeAllConnections().catch((e) =>
                    tunLogger.warn('closeAllConnections failed after TUN retry', e)
                );
                // A started core is not proof of TUN: if the TUN service
                // went away after the grant, the core starts locally with
                // TUN forced off. Only a core that says TUN is on is
                // reported as on; one that says off is a failure, and an
                // unreadable answer leaves the state unknown (the
                // preference stays on, and the next status sync settles it).
                const running = await getConfig().catch(() => null);
                const tunNow = /** @type {any} */ (running)?.tun?.enable;
                if (tunNow === false) {
                    throw new Error(`${TUN_NOT_ACTIVE}: the restarted core runs without TUN`);
                }
                if (tunNow !== true) {
                    tunLogger.warn('TUN state unreadable after the privilege-grant restart');
                    showUnknown();
                    return true;
                }

                appStore.set('isTunEnabled', true);
                toggle.checked = true;
                toggle.indeterminate = false;
                delete toggle.dataset.tunUnknown;
                renderTunStatus(statusText, true);
                showNotification(t.tunEnabled, 'success');
            } catch (retryErr) {
                const reason = String(/** @type {any} */ (retryErr)?.message ?? retryErr);
                if (reason.includes(CORE_STOPPED_BEFORE_START) || reason.includes(CORE_STOPPED_MEANWHILE)) {
                    // The user stopped the core while this restart ran:
                    // nothing failed, and nothing is started again. TUN stays
                    // recorded as on for their next start, and the grant
                    // lets that start apply it, so the switch shows the
                    // preference as the stopped-state alignment and the
                    // tray do (a next click then turns it off).
                    appStore.set('isTunEnabled', true);
                    toggle.checked = true;
                    toggle.indeterminate = false;
                    delete toggle.dataset.tunUnknown;
                    renderTunStatus(statusText, true);
                    return true;
                }
                tunLogger.error('TUN retry failed after the privilege grant', retryErr);
                // The retry did not bring TUN up, so record the
                // preference as off rather than leaving it at the
                // value written before the attempt.
                //
                try {
                    await recordCurrentTun(false);
                } catch (recordErr) {
                    tunLogger.error('failed to record tun_enabled=false after retry failure', recordErr);
                    showNotification(t.tunPrefSaveFailedOff, 'warning');
                    // Only the native applied marker proves the
                    // in-memory preference is off despite a disk failure.
                    if (!String(recordErr).includes('TUN_RECORD_APPLIED:')) {
                        showUnknown();
                        return true;
                    }
                }
                // A core that came back running without TUN is already the
                // fallback: starting it again would only drop its
                // connections a second time.
                if (!reason.includes(TUN_NOT_ACTIVE)) {
                    try {
                        await restartOnCurrentProfile();
                    } catch (restartErr) {
                        tunLogger.error('Core restart without TUN also failed', restartErr);
                    }
                }
                showNotification(t.tunFailed || 'TUN mode failed after permission grant', 'error');
            }
            return true;
        };

        try {
            // On macOS, handle TUN mode with root privileges
            if (isMac) {
                if (enable) {
                    try {
                        // The root core replaces the running one: switches
                        // made for the core before it are not sent to it.
                        const result = await whileCoreReplaced(
                            () => invoke(COMMANDS.RESTART_AS_ROOT, { enableTun: true }));
                        if (result) {
                            setSecret(result);
                            setWsSecret(result);
                        }
                        // This privileged replacement bypasses restartCore's
                        // event. Restore runtime overlays using the new secret.
                        Bus.emit(Events.CORE_RESTARTED);
                    } catch (authErr) {
                        // A stop of the user's during the restart is no failure.
                        if (authErr !== CORE_STOPPED_BEFORE_START && authErr !== CORE_STOPPED_MEANWHILE) {
                            tunLogger.error('authErr', authErr);
                        }
                        if (authErr === 'canceled') {
                            showNotification(t.tunAuthCanceled || 'Authorization canceled', 'error');
                        } else if (authErr === CORE_STOPPED_BEFORE_START || authErr === CORE_STOPPED_MEANWHILE) {
                            // The user stopped the core while this restart
                            // waited: nothing was started, nothing failed.
                        } else if (typeof authErr === 'string' && authErr.startsWith('root_start_failed')) {
                            // The backend prefixes the marker and appends the
                            // detail, so this must be a prefix match: the script
                            // has already killed the user's core, and this branch
                            // is what runs the recovery for it.
                            showNotification(t.tunStartFailed || 'TUN failed to start, recovering...', 'error');
                            await recoverFromRootStartFailure();
                        } else {
                            showNotification(t.tunAuthFailed || 'Authorization failed', 'error');
                        }
                        if (wasUnknown) showUnknown();
                        else {
                            toggle.checked = false;
                            renderTunStatus(statusText, false);
                        }
                        return;
                    }
                    // Recording the preference is a separate step from the
                    // privileged restart, and must not be reported as an
                    // authorization failure: if the write fails after the root TUN
                    // core is already running, the core *is* in TUN mode while
                    // `settings.json` still says otherwise. Unchecking the toggle
                    // would then make the UI disagree with the running core, and
                    // the stale flag would send the next start down the non-TUN
                    // path — which re-prompts for administrator rights to kill the
                    // core this very toggle just started.
                    tunWriteGeneration = coreReplacements();
                    try {
                        await recordCurrentTun(true, (instance) => { tunWriteInstance = instance; });
                    } catch (recordErr) {
                        tunRuntimeUnconfirmed = String(recordErr).includes('TUN_UPDATE_UNCONFIRMED');
                        if (tunRuntimeUnconfirmed) throw recordErr;
                        if (/TUN_RECORD_RETIRED|TUN_RECORD_UNCONFIRMED/.test(String(recordErr))) throw recordErr;
                        tunLogger.error('failed to record tun_enabled after root restart', recordErr);
                        committedWithLaterFailure = true;
                        showNotification(
                            t.tunPrefSaveFailed,
                            'warning'
                        );
                    }
                } else {
                    // Whether the backend already committed the new state. Once
                    // `DISABLE_CMD` has returned, TUN is off in `settings.json`
                    // and the root core is gone — a later failure cannot undo
                    // that, and reporting the toggle as enabled again would
                    // misdescribe state the user cannot act on while sending the
                    // next start down the TUN path. Only a failure of the
                    // disable itself restores the enabled UI.
                    let disableCommitted = false;
                    try {
                        // No preference write here. `disable_tun_cmd` records it
                        // itself once the verified kill has succeeded.
                        //
                        // Order was the real problem: writing first meant a
                        // cancelled administrator dialog left `settings.json`
                        // and `run_config.yaml` claiming TUN was off while the
                        // root core kept running and holding the ports, and the
                        // next start then took the non-TUN path and re-prompted.
                        // `false` means TUN is off but `settings.json` could
                        // not be updated: still a committed disable, so warn
                        // without restoring the enabled toggle.
                        const preferenceSaved = await invoke(COMMANDS.DISABLE_CMD);
                        disableCommitted = true;
                        if (preferenceSaved === false) {
                            committedWithLaterFailure = true;
                            showNotification(t.tunPrefSaveFailedOff, 'warning');
                        }
                        await new Promise(r => setTimeout(r, 1500));

                        await new Promise(r => setTimeout(r, 1000));
                        await restartOnCurrentProfile();
                    } catch (restartErr) {
                        tunLogger.error('failed to disable TUN', restartErr);
                        if (disableCommitted) {
                            // TUN is already off and the root core is gone. Keep
                            // that state, report the restart failure, and skip
                            // the success notice below — falling through to the
                            // outer catch here would put the toggle back to
                            // enabled and contradict the backend.
                            committedWithLaterFailure = true;
                            showNotification(t.tunRestartAfterDisableFailed, 'warning');
                        } else {
                            // The disable itself failed — most often a cancelled
                            // administrator dialog, with the root TUN core still
                            // running. Only here is the enabled state still the
                            // truth, so the outer catch restores the toggle.
                            throw restartErr;
                        }
                    }
                }
            } else {
                // Share the native config lock with full DNS overlay reloads.
                tunWriteGeneration = coreReplacements();
                const instance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION).catch(() => {
                    throw new Error('TUN_RECORD_UNCONFIRMED: core identity unavailable');
                });
                if (!Number.isSafeInteger(instance)) throw new Error('TUN_RECORD_UNCONFIRMED: core identity unavailable');
                tunWriteInstance = instance;
                if (!currentTunWrite()) {
                    if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                    return;
                }
                await invoke(COMMANDS.APPLY_RUNTIME_TUN, { enable, expectedInstance: tunWriteInstance });
                tunWriteAcknowledged = true;

                const observation = await readTunObservation().catch((error) => {
                    if (String(error).includes('TUN_RECORD_RETIRED')) throw error;
                    throw new Error('TUN_UPDATE_UNCONFIRMED: the applied state could not be read');
                });
                if (!currentTunWrite()) {
                    if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                    return;
                }
                /** @type {{tun?: {enable?: boolean}}} */
                const typedConfig = /** @type {{tun?: {enable?: boolean}}} */ (observation.config);
                if (typeof typedConfig?.tun?.enable !== 'boolean') {
                    throw new Error('TUN_UPDATE_UNCONFIRMED: the applied state could not be read');
                }
                if (typedConfig?.tun?.enable !== enable) {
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
                // the toggle would make it disagree with the running core. Same
                // handling as the macOS branch.
                try {
                    await invoke(RECORD_TUN_ENABLED, { enable, alreadyApplied: true, expectedInstance: observation.instance });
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
            }

            if (!currentTunWrite()) {
                    if (statusText?.dataset.i18n === 'configuringTun') showUnknown();
                    return;
                }
            // Best-effort: TUN is committed by now, and the core may be down
            // after a committed disable whose restart failed. A rejection here
            // must not reach the outer catch, which would revert the toggle.
            await closeAllConnections().catch((e) =>
                tunLogger.warn('closeAllConnections failed after TUN change', e)
            );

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
                // A write may have landed on the previous core. Display the
                // current core's observation, or unknown, without guessing.
                if (coreReplacementInProgress()) { showUnknown(); return; }
                const coreAtRead = coreReplacements();
                const observation = await readTunObservation().catch(() => null);
                const actual = /** @type {any} */ (observation?.config)?.tun?.enable;
                if (coreReplacementInProgress() || coreReplacements() !== coreAtRead) {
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
                        await invoke(RECORD_TUN_ENABLED, { enable: actual, alreadyApplied: true, expectedInstance: observation?.instance });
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
            const isWindows = ua.includes('windows');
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
                    try {
                        await invoke(COMMANDS.GRANT_LINUX_PERMISSION);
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
                        await restartIntoTun(t.tunLinuxPermissionGranted || 'Permission granted. Restarting core...');
                    }
                }
            } else if (!(isWindows && enable && await offerWindowsTunPrivilege(t, restartIntoTun).catch((e) => {
                // The prompt itself failed (window or modal error): still
                // tell the user TUN did not start.
                tunLogger.warn('Windows TUN privilege prompt failed', e);
                return false;
            }))) {
                // Both messages are about turning TUN on (and the advice
                // in them about rights); a failed disable gets its own.
                if (enable) showNotification(isMac ? t.tunFailedMac : t.tunFailed, 'error');
                else showNotification(t.tunToggleFailed || 'TUN toggle failed', 'error');
            }

        } finally {
            if (spinner) spinner.classList.add('hidden');
            syncTunMirrors();
            appStore.set('isNetworkUpdating', false);
        }
    };
}
