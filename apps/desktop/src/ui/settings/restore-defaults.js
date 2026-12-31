// @ts-check
import { hostedResetTarget } from '../../kernel-client.js';
import { translations } from '../../i18n.js';
import { appStore } from '../state.js';
import { showConfirmModal, showNotification } from '../notifications.js';

/** @param {HTMLElement} button
 * @param {(target: import('../../kernel-client.js').HostedReset|null, t: any) => Promise<void>} reset */
export function bindRestoreDefaults(button, reset) {
    // A second reset must not take switch clicks held by the first one.
    let running = false;
    button.onclick = async () => {
        if (running) return;
        running = true;
        try {
            const t = /** @type {any} */ (translations)[appStore.get('currentLang')];
            let target = null;
            if (/^(win|mac)/i.test(navigator.platform) || /windows/i.test(navigator.userAgent)) {
                try {
                    target = await hostedResetTarget();
                } catch {
                    showNotification(t.kernelRecoveryWarning, 'error');
                    return;
                }
                if (!target) {
                    showNotification(t.restoreDefaultsRequiresBundled, 'warning');
                    return;
                }
            }
            const confirmed = await showConfirmModal(
                t.restoreDefaultsConfirmTitle || 'Restore default settings?',
                t.restoreDefaultsConfirmLead || 'This only resets the preferences on this page; you can change them again anytime.',
                {
                    danger: true,
                    confirmText: t.restoreDefaultsBtn || 'Restore defaults',
                    points: [
                        { tone: 'danger', label: t.restoreDefaultsResetsLabel || 'Resets: ', text: [t.restoreDefaultsResetsList, t.webrtcLeakProtection, t.sysProxyBypass, t.sysProxyBypassLocal, t.latencyTestUrl, t.speedTestSetting, t.speedTestFile, t.speedTestMaxSecs, t.showExitIp].filter(Boolean).join(', ') },
                        { tone: 'success', label: t.restoreDefaultsKeepsLabel || 'Keeps: ', text: t.restoreDefaultsKeepsList || '' },
                    ],
                }
            );
            if (confirmed) await reset(target, t);
        } finally {
            running = false;
        }
    };
}
