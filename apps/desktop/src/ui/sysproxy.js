// @ts-check
/**
 * System proxy toggle logic.
 * Extracted from ui.js for modularity.
 */

import { invoke } from '../api.js';
import { getConfig } from '../kernel-client.js';
import { sysproxyLogger } from '../utils/logger.js';
import { showNotification } from './notifications.js';
import { translations, currentLang, t } from '../i18n.js';
import { updateTrayStatus } from './tray.js';
import { appStore } from './state.js';
import { COMMANDS } from '@zephyr/shared';
import { currentBypassString, strictBypassString } from './sysproxy-bypass.js';

export async function updateSysProxyUI() {
    const statusText = document.getElementById('proxy-status-text');
    const toggle = /** @type {HTMLInputElement|null} */ (document.getElementById('sys-proxy-toggle'));

    try {
        const isActive = await invoke(COMMANDS.GET_SYS_PROXY);

        appStore.set('isSysProxyEnabled', isActive);

        if (toggle && toggle.checked !== isActive) {
            toggle.checked = isActive;
        }

        if (!statusText) return;
        if (document.getElementById('app-main-container')?.classList.contains('core-down')) {
            statusText.dataset.i18n = 'coreNotRunning';
            statusText.textContent = t('coreNotRunning');
            statusText.classList.remove('text-accent');
            statusText.classList.add('text-[var(--text-muted)]');
            return;
        }

        // data-i18n follows the state, so a language switch keeps it.
        const key = isActive ? 'stateOn' : (appStore.get('noSubscription') ? 'sysProxyNeedsSubscription' : 'stateOff');
        statusText.dataset.i18n = key;
        if (isActive) {
            statusText.textContent = t('stateOn');
            statusText.classList.remove('text-[var(--text-muted)]');
            statusText.classList.add('text-accent');
        } else {
            statusText.textContent = appStore.get('noSubscription') ? t('sysProxyNeedsSubscription') : t('stateOff');
            statusText.classList.remove('text-accent');
            statusText.classList.add('text-[var(--text-muted)]');
        }
    } catch (err) {
        sysproxyLogger.error('Failed to update sys proxy UI', err);
    }
}

/** @type {Promise<void>} Serializes concurrent sys-proxy transitions. */
let _sysProxyChain = Promise.resolve();

/**
 * Queue an async operation inside the serialization chain.
 * @template T
 * @param {() => Promise<T>} fn
 * @returns {Promise<T>}
 */
function _enqueueSysProxy(fn) {
    /** @type {(value?: any) => void} */ let resolve = () => {};
    /** @type {(err: unknown) => void} */ let reject = () => {};
    const gate = new Promise((res, rej) => { resolve = res; reject = rej; });

    _sysProxyChain = _sysProxyChain.then(async () => {
        try {
            const result = await fn();
            resolve(result);
        } catch (err) {
            reject(err);
        }
    });

    return gate;
}

/**
 * Apply sys-proxy enable/disable to the backend and sync appStore.
 * Extracted from the toggle change handler so console-home can call it
 * directly without relying on DOM event dispatching.
 *
 * Concurrent calls are serialized via a promise chain to prevent
 * ENABLE/DISABLE commands from executing out of order.
 *
 * @param {boolean} enabled
 * @throws {unknown} Re-throws the backend error so callers can handle
 *   notification and UI rollback.
 */
export function setSysProxyEnabled(enabled) {
    return _enqueueSysProxy(() => _doSetSysProxyEnabled(enabled));
}

/**
 * Toggle the system proxy: read the current state inside the serialization
 * chain and flip it. Prevents the read-then-write race that occurs when
 * GET_SYS_PROXY is called outside the chain.
 *
 * @returns {Promise<boolean>} The new state.
 * @throws {unknown} Re-throws the backend error.
 */
export function toggleSysProxy() {
    return _enqueueSysProxy(async () => {
        const current = await invoke(COMMANDS.GET_SYS_PROXY);
        await _doSetSysProxyEnabled(!current);
        return !current;
    });
}

/**
 * Whether the system proxy is still one Zephyr turned on. Asked again right
 * before an automatic change: the tray's own System Proxy action runs in the
 * backend, outside this chain, and a user who turned the proxy off there
 * while this one waited on settings or the core keeps it off.
 * @returns {Promise<boolean>}
 */
async function _stillOwned() {
    return Boolean(await invoke(COMMANDS.IS_SYSPROXY_OWNED_ACTIVE));
}

/**
 * @param {boolean} enabled
 * @param {{ strictBypass?: boolean, noPortResult?: boolean, onlyIfOwned?: boolean }} [options]
 *   noPortResult: when the core has no HTTP listener, return false instead
 *   of throwing (the caller turns the proxy off itself)
 *   onlyIfOwned: enable only when the proxy is still Zephyr's at the moment
 *   of the change (an automatic follow or re-apply)
 * @returns {Promise<boolean | null>} false only when enabling found no HTTP
 *   listener and noPortResult was set; null when onlyIfOwned found the proxy
 *   no longer Zephyr's and changed nothing
 */
async function _doSetSysProxyEnabled(enabled, { strictBypass = false, noPortResult = false, onlyIfOwned = false } = {}) {
    if (enabled) {
        // Resolve the bypass list before reading the port so no await sits
        // between reading the active HTTP port and sending ENABLE_SYSPROXY.
        // Re-applying a saved bypass list requires a strict read so an
        // unreadable settings file never silently overwrites the OS with
        // built-in defaults; ordinary enabling keeps the null fallback.
        // With noPortResult an unreadable list only stops the enable: a core
        // with no HTTP listener left still has the proxy turned off. With
        // onlyIfOwned it fails only a proxy that is still Zephyr's.
        let bypass = null;
        /** @type {unknown} */
        let bypassError = null;
        try {
            bypass = strictBypass ? await strictBypassString() : await currentBypassString();
        } catch (err) {
            if (!noPortResult && !onlyIfOwned) throw err;
            bypassError = err;
        }
        /** @type {Record<string, any>} */
        const currentConfig = await getConfig();
        // Only `mixed-port` / `port`: the system HTTP and HTTPS settings need an
        // HTTP listener. Falling back to `socks-port` — or to a hardcoded 7890 —
        // would hand the OS an address it cannot use as an HTTP proxy, breaking
        // HTTP traffic in every other application. This mirrors the guard the
        // tray's System Proxy action applies.
        const currentPort = currentConfig?.['mixed-port'] || currentConfig?.port;
        if (!currentPort) {
            if (noPortResult) return false;
            // A proxy turned off or taken over meanwhile is left alone, not
            // reported as one that could not be enabled.
            if (onlyIfOwned && !(await _stillOwned())) return null;
            const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[currentLang]);
            throw new Error(
                t.sysProxyNoHttpPortError ||
                    'System proxy not enabled: the core exposes no HTTP proxy port. Enable a mixed or HTTP port in the profile.'
            );
        }
        // One short IPC call between the port read and the change: a later
        // reload that moves the port again follows it itself. Asked before an
        // unreadable bypass list fails the enable: a proxy turned off or
        // taken over meanwhile is left alone, not reported as a failed follow.
        if (onlyIfOwned && !(await _stillOwned())) return null;
        if (bypassError) throw bypassError;
        await invoke(COMMANDS.ENABLE_SYSPROXY, {
            server: `127.0.0.1:${currentPort}`,
            bypass,
        });
    } else {
        await invoke(COMMANDS.DISABLE_SYSPROXY);
    }

    appStore.set('isSysProxyEnabled', enabled);
    // Await UI refresh inside the serialized chain so a stale GET_SYS_PROXY
    // response from an earlier transition cannot overwrite a newer state.
    await updateSysProxyUI();
    return true;
}

/**
 * Refresh sys-proxy UI status inside the serialization chain.
 * Ensures status reads do not race with proxy transitions.
 * @returns {Promise<void>}
 */
export function refreshSysProxyStatus() {
    return _enqueueSysProxy(() => updateSysProxyUI());
}

/**
 * Restore the system proxy Zephyr owns (ownership marker present), serialized through
 * the same queue as setSysProxyEnabled/toggleSysProxy.
 *
 * This prevents a TOCTOU race where a user-initiated disable (which removes
 * ownership) could be interleaved with a tray.js recovery restore that reads
 * stale ownership state.  By routing through the queue, either:
 *  - the disable executes first (ownership removed → restore is a no-op error), or
 *  - the restore executes first (proxy re-enabled → disable then properly turns it off).
 *
 * @returns {Promise<void>}
 */
export function restoreSysProxy() {
    return _enqueueSysProxy(async () => {
        // Point the restore at the port the running core listens on: the marker
        // keeps the address of the core that set the proxy, and a later core
        // (a profile edited on disk before an administrator relaunch or a
        // restart) can listen elsewhere. A core with no HTTP listener gets no
        // system proxy, the same rule enabling it follows.
        // Resolve the bypass list before reading the port so no await sits
        // between reading the port and sending RESTORE_SYS_PROXY.
        const bypass = await currentBypassString();
        /** @type {Record<string, any>} */
        const currentConfig = await getConfig();
        const currentPort = currentConfig?.['mixed-port'] || currentConfig?.port;
        if (!currentPort) {
            sysproxyLogger.warn('System proxy not restored: the core exposes no HTTP proxy port');
            return;
        }
        await invoke(COMMANDS.RESTORE_SYS_PROXY, {
            server: `127.0.0.1:${currentPort}`,
            bypass,
        });
        appStore.set('isSysProxyEnabled', true);
        await updateSysProxyUI();
    });
}

/**
 * Apply a changed bypass list: when Zephyr's system proxy is on, enable it again
 * so the OS picks up the new list. Serialized with every other transition,
 * and the state is read inside the chain, so a proxy turned off meanwhile
 * stays off.
 * @returns {Promise<boolean>} whether the proxy was on and was re-applied
 * @throws {unknown} the backend error of the re-apply
 */
export function reapplySysProxyBypass() {
    return _enqueueSysProxy(async () => {
        // Only a proxy Zephyr turned on AND that still points at Zephyr's own
        // recorded endpoint: re-enabling another program's would point it at
        // Zephyr's port even when a stale ownership marker remains.
        const ownedActive = await invoke(COMMANDS.IS_SYSPROXY_OWNED_ACTIVE);
        if (!ownedActive) return false;
        return (await _doSetSysProxyEnabled(true, { strictBypass: true, onlyIfOwned: true })) === true;
    });
}

/**
 * The running core's HTTP listener moved or went away (a profile reloaded in
 * place changed its own ports): point a system proxy Zephyr turned on at the
 * new listener, or, when the core has none left, turn it off rather than
 * leave every other application on a port nothing answers. A proxy another
 * program set stays as is. Serialized with every other transition.
 * @returns {Promise<'followed' | 'disabled' | 'unchanged'>}
 * @throws {unknown} the backend error of the change
 */
export function followCoreHttpListener() {
    return _enqueueSysProxy(async () => {
        const ownedActive = await invoke(COMMANDS.IS_SYSPROXY_OWNED_ACTIVE);
        if (!ownedActive) return 'unchanged';
        // The port is read once, right before the change: a listener that
        // goes away between two reads would otherwise make the enable throw
        // and leave the proxy on the dead port.
        const enabled = await _doSetSysProxyEnabled(true, { strictBypass: true, noPortResult: true, onlyIfOwned: true });
        if (enabled) return 'followed';
        // Turned off from the tray (or taken over) while this waited.
        if (enabled === null || !(await _stillOwned())) return 'unchanged';
        await _doSetSysProxyEnabled(false);
        return 'disabled';
    });
}

export async function initProxyToggle() {
    const toggle = /** @type {HTMLInputElement|null} */ (document.getElementById('sys-proxy-toggle'));
    const statusText = document.getElementById('proxy-status-text');

    if (!toggle || !statusText) return;

    // Fetch initial status via the serialization chain to avoid a
    // duplicate GET_SYS_PROXY call (updateSysProxyUI reads it internally).
    try {
        await refreshSysProxyStatus();
        await updateTrayStatus();
    } catch (err) {
        sysproxyLogger.error('Failed to get initial sys proxy status', err);
    }

    toggle.addEventListener('change', async (e) => {
        const target = /** @type {HTMLInputElement} */ (e.target);
        const enabled = target.checked;
        // Hold the switch while the OS applies it (Windows can take a second) so a
        // second click can't queue a contradicting change.
        target.disabled = true;
        target.setAttribute('aria-busy', 'true');

        try {
            await setSysProxyEnabled(enabled);
        } catch (err) {
            sysproxyLogger.error('Failed to set sys proxy', err);
            const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[currentLang]);
            showNotification(`${t.errorPrefix || 'Error'}: ${err}`, 'error');
            // Refresh the actual backend state instead of assuming !enabled,
            // since another queued transition may have changed it.
            await refreshSysProxyStatus();
            // Ensure checkbox reflects the store even if GET_SYS_PROXY also
            // failed (updateSysProxyUI swallows read errors internally).
            target.checked = !!appStore.get('isSysProxyEnabled');
        } finally {
            target.disabled = false;
            target.removeAttribute('aria-busy');
        }
    });
}
