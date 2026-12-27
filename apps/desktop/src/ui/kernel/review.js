// @ts-check
import { cancelKernelPreflight, switchKernel } from '../../kernel-client.js';
import { t } from '../../i18n.js';
import { showNotification } from '../notifications.js';

/** Preparation never grants launch authority. A session change, timeout or
 * dismissal discards the plan. Once submitted, only the host can reconcile it.
 * @param {HTMLElement} root @param {() => boolean} current
 * @param {(signal: AbortSignal) => Promise<any>} prepare @param {() => void} reset
 */
export function reviewSwitch(root, current, prepare, reset) {
    const abort = new AbortController();
    const status = document.createElement('p');
    status.className = 'text-xs text-[var(--text-secondary)]';
    status.setAttribute('role', 'status');
    status.textContent = t('checking');
    const buttons = document.createElement('div');
    buttons.className = 'flex flex-wrap gap-2 mt-2';
    const cancel = document.createElement('button');
    const apply = document.createElement('button');
    cancel.type = apply.type = 'button';
    cancel.className = 'btn btn-secondary';
    cancel.textContent = t('kernelExtCancel');
    apply.className = 'btn btn-primary';
    apply.textContent = t('restartCore');
    apply.hidden = true;
    buttons.append(cancel, apply);
    root.replaceChildren(status, buttons);
    let id = '';
    let submitted = false;
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    const active = () => !abort.signal.aborted && current();
    const dismiss = () => {
        if (abort.signal.aborted) return;
        abort.abort();
        clearTimeout(timer);
        if (id && !submitted) void cancelKernelPreflight(id).catch(() => {});
        root.replaceChildren();
        reset();
    };
    cancel.addEventListener('click', () => { if (!submitted) dismiss(); });
    apply.addEventListener('click', async () => {
        if (submitted || !active() || !id || apply.hidden) return;
        submitted = apply.disabled = cancel.disabled = true;
        clearTimeout(timer);
        status.textContent = t('restartingCore');
        try {
            const receipt = await switchKernel(id);
            if (receipt?.status !== 'observing') showNotification(t('kernelExtOperationError'), 'error');
        } catch {
            if (active()) showNotification(t('kernelExtOperationError'), 'error');
        } finally {
            dismiss();
        }
    });
    void prepare(abort.signal).then(ready => {
        if (!active()) {
            if (ready?.planId) void cancelKernelPreflight(ready.planId).catch(() => {});
            return;
        }
        if (ready?.status === 'saved') return dismiss();
        id = ready?.planId;
        if (!id || !Number.isSafeInteger(ready.expiresInSeconds) || ready.expiresInSeconds < 1) throw new Error('Invalid plan');
        status.textContent = [ready.kind, ready.version, t('updCoreHint')].join(' · ');
        apply.hidden = false;
        timer = setTimeout(dismiss, ready.expiresInSeconds * 1000);
    }).catch(() => {
        if (active()) showNotification(t('kernelExtOperationError'), 'error');
        dismiss();
    });
    return dismiss;
}
