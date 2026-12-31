// @ts-check
import { kernelDiagnostics } from '../../kernel-client.js';
import { t } from '../../i18n.js';
import { Bus, Events } from '../events.js';
import { appStore } from '../state.js';
import { showNotification } from '../notifications.js';
import { copyToClipboard } from '../tray.js';
import { repairMessage } from './review-details.js';

const phases = new Map([
    ['prepare', 'kernelPhasePrepare'], ['handoff', 'kernelPhaseHandoff'],
    ['verify', 'kernelPhaseVerify'], ['recover', 'kernelPhaseRecover'],
]);
const hints = new Map([
    ['ready', 'kernelExtChecked'], ['stable', 'kernelApplied'], ['stopped', 'kernelStopped'],
    ['rolled_back', 'kernelRolledBack'], ['restored', 'kernelApplied'], ['build', 'kernelExtRepair'],
    ['recovery_failed', 'kernelRecoveryWarning'], ['frozen', 'kernelRecoveryWarning'],
    ['incompatible', 'kernelReviewRoutes'], ['check', 'kernelReviewRoutes'],
    ['dependency', 'kernelReviewRoutes'], ['permission', 'kernelReviewRoutes'],
    ['stale', 'kernelExtRetry'], ['busy', 'kernelExtRetry'], ['unavailable', 'retry'],
    ['start_failed', 'kernelReviewRoutes'],
]);

/** @param {any} item */
function operation(item) {
    const row = document.createElement('li');
    row.className = 'border-t border-[var(--border-color)] pt-2 space-y-1 break-words';
    const title = document.createElement('strong');
    title.textContent = [item.undo && t('kernelUndoSwitch'), item.target ?? t('kernelUnconfirmed'),
        item.current && t('kernelRunning')].filter(Boolean).join(' · ');
    row.append(title);
    for (const step of item.steps) {
        const line = document.createElement('div');
        line.className = 'flex flex-wrap justify-between gap-2 text-[var(--text-secondary)]';
        const name = document.createElement('span');
        name.textContent = t(phases.get(step.phase) ?? 'kernelUnconfirmed');
        const value = document.createElement('bdi');
        value.dir = 'ltr';
        value.textContent = `${step.code} · ${step.ms} ms`;
        line.append(name, value);
        row.append(line);
    }
    const hint = hints.get(item.steps.at(-1)?.code);
    const losses = repairMessage({ profile_loss: { ...item.counts, retain: item.counts?.retained } });
    const advice = document.createElement('p');
    const location = repairMessage({ audit: item.audit });
    advice.textContent = [item.audit?.code, location, losses, hint && t(hint)].filter(Boolean).join(' · ');
    row.append(advice);

    // Only a host-projected snapshot is eligible. Never stringify the local
    // row, read back DOM text, or fetch a new result on a clipboard click.
    const snapshot = item.preview;
    if (typeof snapshot !== 'string' || !snapshot) return row;
    const details = document.createElement('details');
    const label = document.createElement('summary');
    label.className = 'cursor-pointer text-[var(--text-secondary)]';
    label.textContent = t('kernelSummaryPreview');
    const preview = document.createElement('pre');
    preview.dir = 'ltr';
    preview.className = 'select-text whitespace-pre-wrap break-all my-2';
    preview.textContent = snapshot;
    const copy = document.createElement('button');
    copy.type = 'button';
    copy.className = 'btn btn-secondary';
    copy.textContent = t('copy');
    copy.addEventListener('click', async () => {
        if (!details.open || !details.isConnected || copy.disabled) return;
        copy.disabled = true;
        try {
            if (await copyToClipboard(snapshot)) showNotification(t('copyEnvCopied'), 'success');
        } catch {
            showNotification(t('copyFailed'), 'error');
        } finally {
            copy.disabled = false;
        }
    });
    details.append(label, preview, copy);
    row.append(details);
    return row;
}

export function initKernelDiagnostics() {
    const root = document.getElementById('kernel-diagnostics');
    const list = root?.querySelector('ol');
    const refresh = root?.querySelector('button');
    if (!(root instanceof HTMLDetailsElement) || !list || !refresh) return () => {};
    let revision = 0;
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    const load = async () => {
        const request = ++revision;
        clearTimeout(timer);
        if (!root.open) {
            list.replaceChildren();
            return;
        }
        const message = document.createElement('li');
        message.textContent = t('checking');
        if (!list.childElementCount) list.append(message);
        try {
            const items = await kernelDiagnostics();
            if (request !== revision || !root.open || list.querySelector('details[open]')) return;
            if (!Array.isArray(items)) throw new TypeError();
            if (items.length === 0) {
                message.textContent = t('kernelTimelineEmpty');
                list.replaceChildren(message);
                return;
            }
            list.replaceChildren(...items.map(operation));
            if (items.some(item => item.steps.at(-1)?.code === 'pending')) timer = setTimeout(load, 1500);
        } catch {
            if (request !== revision || !root.open || list.querySelector('details[open]')) return;
            message.textContent = t('kernelExtOperationError');
            list.replaceChildren(message);
        }
    };
    const reload = () => {
        list.replaceChildren();
        void load();
    };
    const changed = () => {
        if (root.open && !list.querySelector('details[open]')) void load();
    };
    /** @param {Event} event */
    const resume = event => {
        if (event.target instanceof HTMLDetailsElement && !event.target.open && list.contains(event.target)) changed();
    };
    const offSession = appStore.watchEach('kernelInfo', changed);
    const offLocale = Bus.on(Events.I18N_APPLIED, reload);
    root.addEventListener('toggle', reload);
    list.addEventListener('toggle', resume, true);
    refresh.addEventListener('click', reload);
    if (root.open) reload();
    return () => {
        ++revision;
        clearTimeout(timer);
        offSession();
        offLocale();
        root.removeEventListener('toggle', reload);
        list.removeEventListener('toggle', resume, true);
        refresh.removeEventListener('click', reload);
        list.replaceChildren();
    };
}
