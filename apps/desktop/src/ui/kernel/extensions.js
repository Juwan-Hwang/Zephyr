// @ts-check
import { cancelKernelInstall, installKernel, listKernels, setNodeFederation, uninstallKernel } from '../../kernel-client.js';
import { Bus, Events } from '../events.js';
import { appStore } from '../state.js';
import { t } from '../../i18n.js';
import { openUrl } from '../../api.js';
import { formatBytes } from '../../utils/format.js';
import { transferProgress } from './progress.js';
import { showNotification } from '../notifications.js';

/** @param {{sourceRepo?: string, pinnedVersion?: string, license?: string}} row */
function pinnedSource({ sourceRepo, pinnedVersion, license }) {
    if (!sourceRepo || !/^[a-z0-9-]+\/[a-z0-9-]+$/i.test(sourceRepo)
        || !pinnedVersion || !/^v[0-9]+\.[0-9]+\.[0-9]+$/.test(pinnedVersion)) return null;
    const terms = new Map([
        ['Gpl3', 'GPL-3.0'], ['Mpl2', 'MPL-2.0'],
        ['Gpl3OrLaterWithNameClause', `GPL-3.0-or-later (${t('kernelNameClause')})`],
    ]).get(license ?? '');
    if (!terms) return null;
    const source = document.createElement('button');
    source.type = 'button';
    source.className = 'text-xs text-[var(--text-secondary)] underline';
    source.textContent = `${t('kernelPinnedSource')} · ${pinnedVersion}`;
    source.addEventListener('click', () => {
        openUrl(`https://github.com/${sourceRepo}/tree/${pinnedVersion}`)
            .catch(() => showNotification(t('kernelExtOperationError'), 'error'));
    });
    const metadata = document.createElement('p');
    metadata.className = 'text-xs text-[var(--text-muted)]';
    metadata.append(terms, ' · ', source);
    return metadata;
}

/** Expose pinned, verified extension maintenance without enabling devtools. */
export function initKernelExtensions() {
    const root = document.getElementById('kernel-extensions');
    if (!root) return () => {};

    /** @type {Map<string, string>} */
    const tickets = new Map();
    const federation = document.getElementById('kernel-federation');
    const toggle = federation?.querySelector('input');
    const assignments = document.getElementById('kernel-node-assignments');
    let installed = false;
    /** @type {string | undefined} */
    let trayInventory;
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
        if (assignments) {
            const counts = info?.nodeAssignments;
            const current = !federation.hidden && info?.federated === true && info.run
                && info.runtimeUnconfirmed === false && Number.isSafeInteger(counts?.primary)
                && counts.primary >= 0 && Number.isSafeInteger(counts.helper) && counts.helper > 0;
            assignments.textContent = current
                ? t('kernelNodeAssignments', { primary: counts.primary, helper: counts.helper }) : '';
            assignments.hidden = !current;
        }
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
            const available = rows.filter(row => row?.installed === true && !row.inventoryIssue).map(row => row.kind).join(',');
            if (available !== trayInventory) {
                trayInventory = available;
                Bus.emit(Events.KERNEL_INVENTORY_READY);
            }
            installed = rows.some(row => row?.federationHelper === true && row.installed === true && !row.inventoryIssue);
            root.replaceChildren();
            for (const row of rows) {
                if (!row || typeof row.kind !== 'string') continue;
                const source = pinnedSource(row);
                const line = document.createElement('div');
                line.className = 'flex flex-wrap items-center justify-between gap-3 border-t border-[var(--zephyr-bg-muted)] py-3';
                const details = document.createElement('div');
                details.className = 'min-w-0';
                const title = document.createElement('p');
                title.className = 'text-sm font-semibold text-[var(--text-primary)]';
                title.textContent = source ? row.kind : `${row.kind} · ${row.pinnedVersion}`;
                details.append(title);
                if (source) details.append(source);
                line.append(details);
                root.append(line);
                if (row.bundled) continue;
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
                details.append(state);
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
                    if (Number.isSafeInteger(row.pinnedDownloadBytes) && row.pinnedDownloadBytes > 0) {
                        action.textContent += ` · ${formatBytes(row.pinnedDownloadBytes)}`;
                    }
                    action.dataset.unavailable = String(Boolean(row.inventoryIssue) || row.pinnedDownloadBytes === null);
                }
                line.append(action);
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
    const offLanguage = Bus.on(Events.LANGUAGE_CHANGED, syncGrant);
    root.addEventListener('click', click);
    void render();
    return () => {
        disposed = true;
        unwatch();
        off();
        offLanguage();
        toggle?.removeEventListener('change', changeGrant);
        if (timer) clearTimeout(timer);
        root.removeEventListener('click', click);
    };
}
