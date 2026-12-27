import { activateNativeKernel, preflightNativeKernel, previewNativeKernel } from '../../kernel-client.js';
import { t } from '../../i18n.js';
import { showNotification } from '../notifications.js';

/** Run an explicitly selected native document through its host-owned checks. */
export function initNativeKernelAction() {
    const button = document.getElementById('kernel-run-native');
    if (!(button instanceof HTMLButtonElement)) return () => {};

    let active = false;
    const run = async () => {
        if (active) return;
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
            button.disabled = false;
        }
    };

    button.addEventListener('click', run);
    return () => button.removeEventListener('click', run);
}
