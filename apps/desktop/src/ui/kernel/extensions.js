// @ts-check
import { cancelKernelInstall, installKernel, listKernels, setNodeFederation, uninstallKernel } from '../../kernel-client.js';
import { Bus, Events } from '../events.js';
import { appStore } from '../state.js';
import { t } from '../../i18n.js';
import { transferProgress } from './progress.js';
import { showNotification } from '../notifications.js';

/** Expose pinned, verified extension maintenance without enabling devtools. */
export function initKernelExtensions() {
    const root = document.getElementById('kernel-extensions');
    if (!root) return () => {};

    /** @type {Map<string, string>} */
    const tickets = new Map();
    const federation = document.getElementById('kernel-federation');
    const toggle = federation?.querySelector('input');
    let installed = false;
    let saving = false;
    let busy = false;
    let pending = false;
    let disposed = false;
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;

    const syncGrant = () => {
        if (disposed) return;
        const info = appStore.get('kernelInfo');
        const blocked = info?.disconnectProtection === 'required_unavailable';
        for (const button of root.querySelectorAll('button[data-action="install"]')) {
            if (button instanceof HTMLButtonElement) button.disabled = blocked || button.dataset.unavailable === 'true' || button.dataset.pending === 'true';
        }
        if (!toggle || !federation) return;
        federation.hidden = typeof info?.nodeFederation !== 'boolean';
        toggle.checked = info?.nodeFederation === true;
        toggle.disabled = saving || federation.hidden || info?.runtimeUnconfirmed !== false
            || info?.profileOverrideKnown !== true || ((!installed || blocked) && !toggle.checked);
    };
    const changeGrant = async () => {
        if (!toggle || toggle.disabled || saving) return;
        const enabled = toggle.checked;
        saving = true;
        syncGrant();
        try {
            await setNodeFederation(enabled);
        } catch {
            if (!disposed) showNotification(t('kernelExtOperationError'), 'error');
        } finally {
            saving = false;
            syncGrant();
        }
    };
    const unwatch = appStore.watchEach('kernelInfo', syncGrant);
    toggle?.addEventListener('change', changeGrant);
    syncGrant();

    const render = async () => {
        if (disposed) return;
        if (busy) { pending = true; return; }
        clearTimeout(timer);
        busy = true;
        let polling = false;
        try {
            const rows = await listKernels();
            if (!Array.isArray(rows) || disposed) return;
            installed = rows.some(row => row?.federationHelper === true && row.installed === true && !row.inventoryIssue);
            root.replaceChildren();
            for (const row of rows) {
                if (!row || row.bundled || typeof row.kind !== 'string') continue;
                const line = document.createElement('div');
                line.className = 'flex flex-wrap items-center justify-between gap-3 border-t border-[var(--zephyr-bg-muted)] py-3';
                const details = document.createElement('div');
                details.className = 'min-w-0';
                const title = document.createElement('p');
                title.className = 'text-sm font-semibold text-[var(--text-primary)]';
                title.textContent = `${row.kind} · ${row.pinnedVersion}`;
                const state = document.createElement('p');
                state.className = 'text-2xs text-[var(--text-muted)]';
                const ticket = tickets.get(row.kind);
                const progress = typeof row.progress === 'string' ? row.progress : 'idle';
                const transfer = transferProgress(row);
                if (progress === 'failed') {
                    state.textContent = t('kernelExtOperationError');
                    if (ticket) showNotification(t('kernelExtOperationError'), 'error');
                } else if (transfer) {
                    state.textContent = transfer;
                } else if (row.inventoryIssue) {
                    state.textContent = t('kernelExtRepair');
                } else {
                    state.textContent = row.installed ? t('kernelExtInstalled') : t('kernelExtMissing');
                }
                details.append(title, state);
                if (row.balancerAccess === 'no_private_transport') {
                    const notice = document.createElement('p');
                    notice.className = 'text-xs text-[var(--text-secondary)]';
                    notice.textContent = t('kernelExtNoPrivateTransport');
                    details.append(notice);
                }
                const action = document.createElement('button');
                action.type = 'button';
                action.className = 'btn btn-secondary';
                action.dataset.kind = row.kind;
                if (ticket && ['downloading', 'verifying', 'publishing', 'inspecting'].includes(progress)) {
                    action.dataset.action = 'cancel';
                    action.textContent = t('kernelExtCancel');
                } else if (row.installed && !row.inventoryIssue) {
                    action.dataset.action = 'uninstall';
                    action.textContent = t('kernelExtUninstall');
                } else {
                    action.dataset.action = 'install';
                    action.textContent = t('kernelExtInstall');
                    action.dataset.unavailable = String(Boolean(row.inventoryIssue));
                }
                line.append(details, action);
                root.append(line);
                if (['downloading', 'verifying', 'publishing', 'inspecting'].includes(progress)) polling = true;
                else if (ticket) tickets.delete(row.kind);
            }
            syncGrant();
        } catch {
            if (!disposed) showNotification(t('kernelExtInventoryError'), 'error');
        } finally {
            busy = false;
            if (!disposed && (pending || polling)) timer = setTimeout(render, pending ? 0 : 900);
            pending = false;
        }
    };

    /** @param {MouseEvent} event */
    const click = async (event) => {
        const target = event.target instanceof Element ? event.target.closest('button[data-action][data-kind]') : null;
        if (!(target instanceof HTMLButtonElement) || target.disabled) return;
        const kind = target.dataset.kind;
        const action = target.dataset.action;
        if (!kind || !action) return;
        target.dataset.pending = 'true';
        target.disabled = true;
        try {
            if (action === 'install') tickets.set(kind, await installKernel(kind));
            else if (action === 'cancel') {
                const ticket = tickets.get(kind);
                if (ticket) await cancelKernelInstall(kind, ticket);
                tickets.delete(kind);
            } else if (action === 'uninstall') await uninstallKernel(kind);
            await render();
        } catch {
            showNotification(t('kernelExtOperationError'), 'error');
        } finally {
            delete target.dataset.pending;
            target.disabled = false;
            syncGrant();
        }
    };
    const off = Bus.on(Events.KERNEL_INVENTORY_CHANGED, render);
    root.addEventListener('click', click);
    void render();
    return () => {
        disposed = true;
        unwatch();
        off();
        toggle?.removeEventListener('change', changeGrant);
        if (timer) clearTimeout(timer);
        root.removeEventListener('click', click);
    };
}
