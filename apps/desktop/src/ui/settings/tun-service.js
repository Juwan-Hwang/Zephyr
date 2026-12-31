// @ts-check
/**
 * Settings: the Windows TUN service row. Shows whether the service is
 * installed for this account and lets the user install, update or remove it
 * (each through one UAC prompt). The TUN switch offers the install too; this
 * row follows it through `Events.TUN_SERVICE_CHANGED`.
 */

import { inspectTunService, installTunService, uninstallTunService } from '../../kernel-client.js';
import { translations } from '../../i18n.js';
import { appStore } from '../state.js';
import { Bus, Events } from '../events.js';
import { showNotification, showConfirmModal } from '../notifications.js';
import { INSTALLABLE_SERVICE_STATES } from '../tun-privilege.js';
import { settingsLogger } from '../../utils/logger.js';

/** The i18n key describing each service state. */
const STATE_KEYS = /** @type {Record<string, string>} */ ({
    ready: 'tunServiceStateReady',
    not_installed: 'tunServiceStateNotInstalled',
    not_authorized: 'tunServiceStateNotAuthorized',
    outdated: 'tunServiceStateOutdated',
    unavailable: 'tunServiceStateUnavailable',
});

/** @returns {Record<string, string>} */
function strings() {
    const all = /** @type {any} */ (translations);
    return all[appStore.get('currentLang')] || all.en || {};
}

/**
 * Wire the row. Hidden off Windows and where the service cannot be used
 * (a portable build).
 */
export function initTunServiceSetting() {
    const item = document.getElementById('tun-service-item');
    const stateText = document.getElementById('tun-service-state');
    const installBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('tun-service-install-btn'));
    const installLabel = document.getElementById('tun-service-install-label');
    const uninstallBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('tun-service-uninstall-btn'));
    if (!item || !stateText || !installBtn || !installLabel || !uninstallBtn) return;
    if (!navigator.userAgent.includes('Windows')) {
        item.style.display = 'none';
        return;
    }

    let busy = false;
    /** @param {{ state?: string, version?: string | null } | null} status */
    const render = (status) => {
        const state = status?.state;
        item.style.display = state === 'unsupported' ? 'none' : '';
        // The Settings search matches row text and skips hidden rows: filter
        // again under a query already typed, once the row shows its new
        // visibility and status text.
        const refilter = () => {
            const search = /** @type {HTMLInputElement|null} */ (document.getElementById('settings-search'));
            if (search?.value) search.dispatchEvent(new Event('input'));
        };
        if (state === 'unsupported') {
            refilter();
            return;
        }
        const key = (state && STATE_KEYS[state]) || 'tunServiceStateUnavailable';
        const t = strings();
        stateText.dataset.i18n = key;
        stateText.textContent = t[key] || key;
        stateText.title = status?.version ? `v${status.version}` : '';
        const installable = INSTALLABLE_SERVICE_STATES.has(state ?? '');
        installBtn.classList.toggle('hidden', !installable);
        const labelKey = state === 'outdated' ? 'tunServiceUpdateAction' : 'tunServiceInstallAction';
        installLabel.dataset.i18n = labelKey;
        installLabel.textContent = t[labelKey] || labelKey;
        uninstallBtn.classList.toggle('hidden', !state || state === 'not_installed');
        refilter();
    };
    // Status probes are not serialized: only the newest one is shown, so an
    // older reply arriving late never brings back a state already replaced.
    let renderSeq = 0;
    const refresh = async () => {
        const seq = ++renderSeq;
        // A failed probe reads as unavailable, which keeps Install and Remove
        // offered (as for a service that does not answer).
        const status = await inspectTunService().catch(() => ({ state: 'unavailable' }));
        if (seq === renderSeq) render(status);
    };
    /** @param {{ state?: string, version?: string | null } | null} status */
    const show = (status) => {
        renderSeq++;
        render(status);
    };
    /**
     * Service maintenance cannot transfer a running device. Hold the network
     * lock as every other core change does, and wait for
     * none: while a profile switch or another network change runs, it says so
     * and does nothing.
     * @param {() => Promise<void>} action
     */
    const run = async (action) => {
        if (busy) return;
        if (appStore.get('isNetworkUpdating')) {
            const t = strings();
            showNotification(t.updNetworkBusy || 'Another network change is in progress. Try again when it finishes.', 'warning');
            return;
        }
        busy = true;
        appStore.set('isNetworkUpdating', true);
        installBtn.disabled = true;
        uninstallBtn.disabled = true;
        try {
            await action();
        } finally {
            busy = false;
            appStore.set('isNetworkUpdating', false);
            installBtn.disabled = false;
            uninstallBtn.disabled = false;
        }
    };

    installBtn.onclick = () => run(async () => {
        const t = strings();
        try {
            const status = await installTunService();
            if (status?.state !== 'ready') throw new Error('Service unavailable');
            show(status);
            showNotification(t.tunServiceInstalledNotice || 'TUN service installed', 'success');
        } catch (err) {
            settingsLogger.error('TUN service install failed', err);
            if (err === 'canceled') {
                showNotification(t.tunAuthCanceled || 'Authorization canceled', 'error');
            } else if (err === 'not_admin_user') {
                showNotification(t.tunWindowsNotAdmin || 'TUN mode needs administrator rights, and this Windows account is not an administrator', 'error');
            } else {
                showNotification(t.tunWindowsServiceFailed || 'Could not install the TUN service', 'error');
            }
            await refresh();
        }
    });

    uninstallBtn.onclick = async () => {
        if (busy) return;
        const t = strings();
        const confirmed = await showConfirmModal(
            t.tunServiceTitle || 'TUN service',
            t.tunServiceUninstallConfirm || 'Remove the TUN service? Windows asks for permission. Afterwards TUN mode needs Zephyr to run as administrator.',
            { danger: true, confirmText: t.tunServiceUninstallAction || 'Remove' },
        );
        if (!confirmed) return;
        await run(async () => {
            try {
                await uninstallTunService();
            } catch (err) {
                settingsLogger.error('TUN service removal failed', err);
                showNotification(
                    err === 'canceled' ? (t.tunAuthCanceled || 'Authorization canceled') : (t.tunServiceUninstallFailed || 'Could not remove the TUN service'),
                    'error',
                );
                await refresh();
                return;
            }
            showNotification(t.tunServiceUninstalled || 'TUN service removed', 'success');
            await refresh();
        });
    };

    Bus.on(Events.TUN_SERVICE_CHANGED, () => { void refresh(); });
    void refresh();
}
