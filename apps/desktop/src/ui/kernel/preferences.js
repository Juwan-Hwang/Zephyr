// @ts-check
import { cancelKernelPreflight, clearMatchingOverride, currentKernelSession, preflightKernelPreference, preflightKernelSwitch, refreshKernelSession, setDefaultKernel, undoKernelSwitch } from '../../kernel-client.js';
import { confirmedStopped, validRun } from '../../kernel-client/session.js';
import { t } from '../../i18n.js';
import { appStore } from '../state.js';
import { Bus, Events } from '../events.js';
import { showNotification } from '../notifications.js';
import { reviewSwitch } from './review.js';

/** @typedef {{kind: string, displayName: string, independentDefault: boolean}} Family */
/** @param {HTMLSelectElement} select @param {string} value @param {string} label */
function add(select, value, label) {
    const item = document.createElement('option');
    item.value = value;
    item.textContent = label;
    item.dir = 'auto';
    select.append(item);
}

/** @param {any} ready @param {string} kind */
async function checkedTarget(ready, kind) {
    if (ready?.kind !== kind || ready?.managed?.intent !== 'activate') {
        if (ready?.planId) await cancelKernelPreflight(ready.planId);
        throw new Error('Unconfirmed target');
    }
    return ready;
}

/** A queued request is not consent to download an extension or restart. Keep
 * the queue paused until this review is dismissed or the run changes.
 * @param {string} kind
 */
export async function previewRequestedKernel(kind) {
    const session = currentKernelSession() ?? await refreshKernelSession({ notify: true });
    const info = session?.info;
    const family = Array.isArray(info?.families) && info.families.find((/** @type {Family} */ row) => row.kind === kind);
    const current = () => session === currentKernelSession() && info === appStore.get('kernelInfo');
    if (!family || !current() || !session?.activeConfig || info.native || info.profileOverrideKnown !== true
        || info.runtimeUnconfirmed !== false || !validRun(info.run) || info.kind === kind
        || !Array.isArray(info.handoffTargets) || !info.handoffTargets.includes(kind)) {
        showNotification(t(confirmedStopped(info) ? 'kernelStopped' : 'kernelExtOperationError'), 'warning');
        return;
    }
    const dialog = document.createElement('dialog');
    dialog.className = 'm-auto w-96 max-w-full rounded-lg bg-[var(--zephyr-bg-muted)] p-5 text-[var(--text-primary)]';
    dialog.setAttribute('aria-labelledby', 'kernel-request-title');
    const title = document.createElement('h2');
    title.id = 'kernel-request-title';
    title.className = 'font-semibold mb-2';
    title.textContent = `${t('kernelSessionOnly')} · ${family.displayName}`;
    const body = document.createElement('div');
    const hint = document.createElement('p');
    hint.className = 'text-sm mb-3';
    hint.textContent = t('kernelPreviewHint');
    const cancel = document.createElement('button');
    const preview = document.createElement('button');
    cancel.type = preview.type = 'button';
    cancel.className = 'btn btn-secondary me-2';
    preview.className = 'btn btn-primary';
    cancel.textContent = t('kernelExtCancel');
    preview.textContent = t('ruleLibraryPreview');
    body.append(hint, cancel, preview);
    dialog.append(title, body);
    document.body.append(dialog);
    try {
        dialog.showModal();
        await new Promise(resolve => {
            /** @type {() => void} */
            let dismiss;
            const unwatch = appStore.watchEach('kernelInfo', () => { if (!current()) dismiss(); });
            const finish = () => { unwatch(); resolve(undefined); };
            dismiss = finish;
            cancel.addEventListener('click', finish);
            dialog.addEventListener('cancel', event => { event.preventDefault(); dismiss(); });
            preview.addEventListener('click', () => {
                if (!current()) return finish();
                dismiss = reviewSwitch(body, current, async signal => {
                    try {
                        return await checkedTarget(await preflightKernelSwitch(kind, info.run, signal), kind);
                    } finally {
                        Bus.emit(Events.KERNEL_INVENTORY_CHANGED);
                    }
                }, finish);
            }, { once: true });
        });
    } finally {
        dialog.close();
        dialog.remove();
    }
}

/** An edit under an override saves only a default. A one-off switch never
 * writes either preference. The host independently resolves every intent. */
export function initKernelPreferences() {
    const root = document.getElementById('kernel-preferences');
    if (!root) return () => {};
    let epoch = 0;
    /** @type {(() => void) | undefined} */
    let discard;
    const render = () => {
        const generation = ++epoch;
        discard?.();
        root.replaceChildren();
        root.hidden = true;
        const session = currentKernelSession();
        if (!session || session.info !== appStore.get('kernelInfo')) return;
        const { info, activeConfig } = session;
        const stopped = confirmedStopped(info);
        if (info.runtimeUnconfirmed !== false || (!stopped && !validRun(info.run))) return;
        const current = () => generation === epoch && session === currentKernelSession();
        if (!stopped && info.canUndoSwitch === true) {
            const undo = document.createElement('button');
            undo.type = 'button';
            undo.className = 'btn btn-secondary mb-2';
            undo.textContent = t('kernelUndoSwitch');
            undo.addEventListener('click', async () => {
                if (!current() || undo.disabled) return;
                undo.disabled = true;
                discard?.();
                try {
                    if (!await undoKernelSwitch(info.run)) {
                        showNotification(t('kernelUndoUnconfirmed'), 'warning');
                    }
                } catch (error) {
                    if (!(error && typeof error === 'object' && 'reason' in error && error.reason
                        && typeof error.reason === 'object' && 'state' in error.reason && error.reason.state === 'cancelled')) {
                        showNotification(t('kernelExtOperationError'), 'error');
                    }
                } finally {
                    if (current()) undo.disabled = false;
                }
            });
            root.append(undo);
            root.hidden = false;
        }
        if (info.profileOverrideKnown !== true || !Array.isArray(info.families)
            || info.native || (!stopped && (!Array.isArray(info.handoffTargets) || !activeConfig))) return;
        /** @type {Family[]} */
        const families = info.families.filter((/** @type {Family} */ f) => typeof f?.kind === 'string' && f.kind && f.displayName);
        const targets = stopped ? [] : families.filter(f => info.handoffTargets.includes(f.kind) && f.kind !== info.kind);
        const profileTargets = targets.filter(f => f.kind !== info.profileOverride);
        const matching = !stopped && info.profileOverride === info.kind && info.default?.kind === info.kind;
        const inherit = matching || (info.profileOverride != null && targets.some(f => f.kind === info.default?.kind));
        const independent = stopped || info.profileOverride !== null;
        const defaults = (independent ? families.filter(f => f.independentDefault) : targets).filter(f => f.kind !== info.default?.kind);
        if (!targets.length && !defaults.length && !inherit) return;
        const details = document.createElement('details');
        const title = document.createElement('summary');
        title.className = 'text-sm font-semibold cursor-pointer';
        title.textContent = t('advanced');
        const controls = document.createElement('div');
        controls.className = 'flex flex-wrap items-center gap-2 mt-3';
        const scope = document.createElement('select');
        const family = document.createElement('select');
        scope.setAttribute('aria-label', t('advanced'));
        family.setAttribute('aria-label', t('kernelHeading'));
        for (const select of [scope, family]) select.className = 'min-w-0 max-w-full rounded-lg bg-[var(--zephyr-bg-muted)] px-3 py-2 text-sm';
        if (profileTargets.length || inherit) add(scope, 'profile', t('kernelProfile'));
        if (targets.length) add(scope, 'switch', t('kernelSessionOnly'));
        if (defaults.length) add(scope, 'default', t('kernelGlobal'));
        const submit = document.createElement('button');
        submit.type = 'button';
        submit.className = 'btn btn-secondary';
        const hint = document.createElement('p');
        hint.className = 'mt-2 text-xs text-[var(--text-secondary)]';
        const review = document.createElement('div');
        review.className = 'mt-2';
        const clearing = () => matching && scope.value === 'profile' && family.value === '';
        const update = () => {
            const save = independent && scope.value === 'default';
            submit.textContent = t(save || clearing() ? 'save' : 'ruleLibraryPreview');
            if (clearing()) hint.textContent = '';
            else if (stopped) hint.textContent = t('kernelStopped');
            else hint.textContent = t(save ? 'kernelDefaultOnly' : 'kernelPreviewHint');
        };
        const choose = () => {
            family.replaceChildren();
            if (scope.value === 'profile' && inherit) add(family, '', t('kernelInherited'));
            let choices = targets;
            if (scope.value === 'default') choices = defaults;
            if (scope.value === 'profile') choices = profileTargets;
            for (const item of choices) add(family, item.kind, item.displayName);
            update();
        };
        scope.addEventListener('change', choose);
        family.addEventListener('change', update);
        choose();
        const disable = (/** @type {boolean} */ busy) => { submit.disabled = family.disabled = scope.disabled = busy; };
        submit.addEventListener('click', () => {
            if (submit.disabled || !current() || family.selectedIndex < 0) return;
            const kind = family.value;
            const action = scope.value;
            disable(true);
            const clearProfile = clearing() ? activeConfig : null;
            if (clearProfile || (action === 'default' && independent)) {
                const save = clearProfile ? clearMatchingOverride(clearProfile, info.kind) : setDefaultKernel(kind);
                void save.then(result => {
                    if (result?.status !== 'saved') throw new Error('Preference no longer independent');
                }).catch(() => {
                    if (current()) showNotification(t('kernelExtOperationError'), 'error');
                }).finally(() => { if (current()) disable(false); });
                return;
            }
            if (stopped || !activeConfig) { disable(false); return; }
            discard = reviewSwitch(review, current, async signal => {
                try {
                    let ready;
                    if (action === 'switch') {
                        ready = await preflightKernelSwitch(kind, info.run, signal);
                    } else {
                        /** @type {import('../../kernel-client.js').PreferenceEdit} */
                        let change;
                        if (action === 'default') change = { action: 'set_default', kind };
                        else if (kind) change = { action: 'set_override', profile: activeConfig, kind };
                        else change = { action: 'clear_override', profile: activeConfig };
                        ready = (await preflightKernelPreference(change, signal))?.ready;
                    }
                    return await checkedTarget(ready, kind || info.default?.kind);
                } finally {
                    Bus.emit(Events.KERNEL_INVENTORY_CHANGED);
                }
            }, () => { if (current()) disable(false); });
        });
        controls.append(scope, family, submit);
        details.append(title, controls, hint, review);
        details.addEventListener('toggle', () => { if (current() && !details.open) discard?.(); });
        root.append(details);
        root.hidden = false;
    };
    const unwatch = appStore.watchEach('kernelInfo', render);
    const off = Bus.on(Events.I18N_APPLIED, render);
    render();
    return () => {
        ++epoch;
        discard?.();
        unwatch();
        off();
        root.replaceChildren();
        root.hidden = true;
    };
}
