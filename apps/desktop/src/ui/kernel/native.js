import { activateNativeKernel, preflightNativeKernel, previewNativeKernel } from '../../kernel-client.js';
import { t } from '../../i18n.js';
import { showNotification } from '../notifications.js';
import { appStore } from '../state.js';

/** Run an explicitly selected native document through its host-owned checks. */
export function initNativeKernelAction() {
    const button = document.getElementById('kernel-run-native');
    if (!(button instanceof HTMLButtonElement)) return () => {};

    let active = false;
    const sync = () => {
        button.disabled = active || appStore.get('kernelInfo')?.disconnectProtection === 'required_unavailable';
    };
    const unwatch = appStore.watchEach('kernelInfo', sync);
    sync();
    const run = async () => {
        if (button.disabled || active) return;
        active = true;
        button.disabled = true;
        try {
            const preview = await previewNativeKernel();
            const ready = await preflightNativeKernel(preview.operationId);
            const receipt = await activateNativeKernel(ready.planId);
            if (receipt?.status !== 'observing') throw new Error('Native activation rolled back');
            showNotification(t('kernelNativeStarted'), 'success');
        } catch {
            showNotification(t('kernelNativeFailed'), 'error');
        } finally {
            active = false;
            sync();
        }
    };

    button.addEventListener('click', run);
    return () => {
        unwatch();
        button.removeEventListener('click', run);
    };
}
