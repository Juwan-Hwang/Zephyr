// @ts-check
import { editInactiveKernel } from '../../kernel-client.js';
import { validRun } from '../../kernel-client/session.js';
import { t } from '../../i18n.js';
import { appStore } from '../state.js';
import { showNotification } from '../notifications.js';

/** Only show independently writable choices available from this desktop.
 * Opening the disclosure performs no I/O. Saving never launches a process.
 * @param {string} name @param {string|null} before @param {() => void} refresh
 */
export function inactiveKernelEditor(name, before, refresh) {
    const info = appStore.get('kernelInfo');
    if (!info || info.runtimeUnconfirmed !== false || !validRun(info.run) || info.native
        || info.profileOverrideKnown !== true || !Array.isArray(info.families)
        || !Array.isArray(info.activationTargets) || !info.activationTargets.length) return null;
    const choices = new Map();
    for (const family of info.families) {
        if (typeof family?.kind !== 'string' || !family.kind || typeof family.displayName !== 'string') continue;
        if (family.independentDefault === true && (family.kind === info.kind || info.activationTargets.includes(family.kind))) {
            choices.set(family.kind, family.displayName);
        }
    }
    if (!choices.size) return null;
    const root = document.createElement('details');
    root.className = 'mt-2 text-xs text-[var(--text-secondary)]';
    root.addEventListener('click', event => event.stopPropagation());
    const summary = document.createElement('summary');
    const inherited = t('kernelInherited');
    const saved = before ? choices.get(before) ?? t('kernelUnconfirmed') : inherited;
    summary.textContent = [t('advanced'), t('kernelProfile'), saved].join(' · ');
    const select = document.createElement('select');
    select.setAttribute('aria-label', t('kernelProfile'));
    select.className = 'mt-2 rounded-lg bg-[var(--zephyr-bg-muted)] px-3 py-2';
    /** @param {string} value @param {string} label */
    const add = (value, label, disabled = false) => {
        const option = document.createElement('option');
        option.value = value;
        option.textContent = label;
        option.disabled = disabled;
        select.append(option);
    };
    add('', inherited);
    if (before && !choices.has(before)) add(before, saved, true);
    for (const [kind, label] of choices) add(kind, label);
    select.value = before ?? '';
    const save = document.createElement('button');
    save.className = 'btn btn-secondary ms-2';
    save.type = 'button';
    save.textContent = t('save');
    save.disabled = true;
    select.addEventListener('change', () => { save.disabled = (select.value || null) === before; });
    save.addEventListener('click', async () => {
        const after = select.value || null;
        if (save.disabled || !root.isConnected || select.selectedIndex < 0 || after === before || (after && !choices.has(after))) return;
        if (appStore.get('isNetworkUpdating')) {
            showNotification(t('updNetworkBusy'), 'warning');
            return;
        }
        save.disabled = select.disabled = true;
        try {
            await editInactiveKernel(name, before, after, info.run);
            showNotification(t('settingApplied'), 'success');
        } catch {
            showNotification(t('kernelExtOperationError'), 'error');
        } finally {
            refresh();
        }
    });
    root.append(summary, select, save);
    return root;
}
