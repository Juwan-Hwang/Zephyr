// @ts-check
import { cancelKernelInstall, checkKernelUpdate, installKernel, listKernels, preflightKernelVersion, setNodeFederation, uninstallKernel } from '../../kernel-client.js';
import { confirmedStopped, validRun } from '../../kernel-client/session.js';
import { reviewSwitch } from './review.js';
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

const release = /^v\d{1,20}\.\d{1,20}\.\d{1,20}$/;
const digest = /^[a-f0-9]{64}$/;
const versions = new Intl.Collator('en', { numeric: true });

/** @param {string} kind @param {string} action @param {string} label @param {string} [tag] @param {string} [archive] */
function command(kind, action, label, tag, archive) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'btn btn-secondary';
    button.textContent = label;
    Object.assign(button.dataset, { kind, action });
    if (tag) {
        button.dataset.tag = tag;
        button.setAttribute('aria-label', `${label} ${tag}`);
    }
    if (archive) button.dataset.archive = archive;
    return button;
}

/** Only host-verified archives are selectable. The latest hint is discovery only.
 * @param {HTMLElement} line @param {any} row @param {boolean} transferring
 */
function builds(line, row, transferring) {
    const { kind, latest, installedArchives, pinnedVersion, activeArchive } = row;
    if (!installedArchives || row.inventoryIssue || row.pinnedDownloadBytes === null) return;
    const info = appStore.get('kernelInfo');
    const blocked = new Set();
    const issues = Array.isArray(row.storageIssues) ? row.storageIssues : [];
    const pending = Array.isArray(row.unverifiedUpdates) ? row.unverifiedUpdates : [];
    for (const entry of [...issues, ...pending]) {
        const tag = entry?.latestTag;
        if (typeof tag !== 'string' || !release.test(tag)) continue;
        const archive = entry.archiveSha256;
        const cleanup = entry.cleanupOnly === true;
        if (!cleanup) blocked.add(tag);
        const corrupt = entry.failure === 'KERNEL_REINSTALL_REQUIRED' && entry.repair === 'uninstall-and-reinstall';
        const item = document.createElement('div');
        item.className = 'flex w-full flex-wrap items-center gap-2 text-xs text-[var(--text-secondary)]';
        const identified = typeof archive === 'string' && digest.test(archive);
        item.textContent = `${tag}${identified ? ` · ${archive.slice(0, 12)}` : ''} · ${t(corrupt ? 'kernelExtRepair' : 'subVersionUnverified')}`;
        if (!transferring && identified && archive !== activeArchive && tag !== pinnedVersion
            && (corrupt || typeof entry.cleanupOnly === 'boolean')) {
            item.append(command(kind, cleanup ? 'cleanup-update' : 'remove-update', t('kernelExtUninstall'), tag, archive));
        }
        line.append(item);
    }
    const installed = Object.keys(installedArchives).filter(tag => release.test(tag)
        && !blocked.has(tag) && digest.test(installedArchives[tag])).sort(versions.compare).reverse();
    const current = info?.kind === kind && !info.native && !info.federated && info.runtimeUnconfirmed === false
        && validRun(info.run) && installed.find(tag => tag === info.version && installedArchives[tag] === activeArchive);
    if (!transferring) line.append(command(kind, 'check', t('checkUpdate')));
    const tags = [...installed];
    if (latest && release.test(latest.tag) && !blocked.has(latest.tag) && !tags.includes(latest.tag)) tags.unshift(latest.tag);
    for (const tag of tags) {
        const archive = installedArchives[tag];
        const item = document.createElement('div');
        item.className = 'flex w-full flex-wrap items-center gap-2 text-xs text-[var(--text-secondary)]';
        const label = document.createElement('span');
        label.dir = 'auto';
        item.append(label);
        if (installed.includes(tag)) {
            label.textContent = `${tag} · ${t(current === tag ? 'kernelRunning' : 'kernelExtInstalled')}`;
            if (!transferring && current && current !== tag) {
                const rollback = versions.compare(tag, current) < 0;
                item.append(command(kind, 'version', t(rollback ? 'kernelPreviewRollback' : 'ruleLibraryPreview'), tag, archive));
            }
            if (!transferring && tag !== pinnedVersion && archive !== activeArchive) {
                item.append(command(kind, 'remove-update', t('kernelExtUninstall'), tag, archive));
            }
        } else {
            const compatible = latest.compatibility?.status === 'supported';
            label.textContent = `${tag} · ${t(!compatible ? 'kernelCatalogBlocked' : latest.newerThanPin ? 'updAvailable' : 'kernelExtMissing')}`;
            if (compatible && latest.newerThanPin === true && !transferring) {
                item.append(command(kind, 'update', t('kernelExtInstall'), tag));
            }
        }
        line.append(item);
    }
}

/** @param {HTMLElement} [repair] Startup recovery only exposes the pinned helper. */
export function initKernelExtensions(repair) {
    const root = repair ? document.createElement('div') : document.getElementById('kernel-extensions');
    if (!root) return () => {};
    const federation = repair ? document.createElement('label') : document.getElementById('kernel-federation');
    if (repair && federation) {
        const input = document.createElement('input');
        input.type = 'checkbox';
        input.disabled = true;
        federation.append(input, ` ${t('kernelFederation')} · ${t('kernelFederationDetails')}`);
        repair.append(root, federation);
    }

    /** @type {Map<string, string>} */
    const tickets = new Map();
    const review = document.createElement('div');
    root.after(review);
    /** @type {(() => void) | undefined} */
    let discard;
    const toggle = federation?.querySelector('input');
    const assignments = repair ? null : document.getElementById('kernel-node-assignments');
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
        for (const button of root.querySelectorAll('button[data-action="install"], button[data-action="check"], button[data-action="update"]')) {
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
            || (!!repair && !confirmedStopped(info))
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
                if (repair && row.federationHelper !== true) continue;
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
                const pinIssue = Array.isArray(row.storageIssues) && row.storageIssues.find((/** @type {any} */ issue) =>
                    issue?.latestTag === null && issue.version === row.pinnedVersion);
                const repairPin = pinIssue?.failure === 'KERNEL_REINSTALL_REQUIRED' && pinIssue.repair === 'uninstall-and-reinstall';
                if (pinIssue && !transfer) {
                    state.textContent = t(repairPin ? 'kernelExtRepair' : 'subVersionUnverified');
                } else if (progress === 'failed') {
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
                if (row.activationSupported === false || row.balancerAccess === 'no_private_transport') {
                    const notice = document.createElement('p');
                    notice.className = 'text-xs text-[var(--text-secondary)]';
                    notice.textContent = t(row.activationSupported === false ? 'kernelExtInstallOnly' : 'kernelExtNoPrivateTransport');
                    details.append(notice);
                }
                const action = document.createElement('button');
                action.type = 'button';
                action.className = 'btn btn-secondary';
                action.dataset.kind = row.kind;
                if (ticket && ['downloading', 'verifying', 'publishing', 'inspecting'].includes(progress)) {
                    action.dataset.action = 'cancel';
                    action.textContent = t('kernelExtCancel');
                } else if ((row.installed || repairPin) && !row.inventoryIssue) {
                    action.dataset.action = 'uninstall';
                    action.textContent = t('kernelExtUninstall');
                } else {
                    action.dataset.action = 'install';
                    action.textContent = t('kernelExtInstall');
                    if (Number.isSafeInteger(row.pinnedDownloadBytes) && row.pinnedDownloadBytes > 0) {
                        action.textContent += ` · ${formatBytes(row.pinnedDownloadBytes)}`;
                    }
                    action.dataset.unavailable = String(Boolean(row.inventoryIssue || pinIssue) || row.pinnedDownloadBytes === null);
                }
                const transferring = ['downloading', 'verifying', 'publishing', 'inspecting'].includes(progress);
                const activePin = row.activeArchive && row.activeArchive === row.installedArchives?.[row.pinnedVersion];
                if (action.dataset.action === 'cancel' || (!transferring && !activePin)) line.append(action);
                if (!repair) builds(line, row, transferring);
                if (transferring) polling = true;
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
        const { kind, action, tag, archive } = target.dataset;
        if (!kind || !action) return;
        if (action === 'version' && tag && archive) {
            const info = appStore.get('kernelInfo');
            if (!info || info.kind !== kind || !validRun(info.run)) return;
            discard?.();
            const current = () => !disposed && appStore.get('kernelInfo') === info;
            discard = reviewSwitch(review, current,
                signal => preflightKernelVersion(kind, tag, archive, info.run, signal),
                () => { discard = undefined; });
            return;
        }
        target.dataset.pending = 'true';
        target.disabled = true;
        try {
            if (action === 'install') tickets.set(kind, await installKernel(kind));
            else if (action === 'check') await checkKernelUpdate(kind);
            else if (action === 'update' && tag) tickets.set(kind, await installKernel(kind, tag));
            else if ((action === 'remove-update' || action === 'cleanup-update') && tag && archive) {
                await uninstallKernel(kind, tag, { archiveSha256: archive, cleanupOnly: action === 'cleanup-update' });
            }
            else if (action === 'cancel') {
                const ticket = tickets.get(kind);
                if (ticket) await cancelKernelInstall(kind, ticket);
                tickets.delete(kind);
            } else if (action === 'uninstall') await uninstallKernel(kind);
        } catch {
            if (!disposed) showNotification(t(action === 'check' ? 'updCheckFailed' : 'kernelExtOperationError'), 'error');
        } finally {
            await render();
            delete target.dataset.pending;
            target.disabled = false;
            syncGrant();
        }
    };
    const unwatch = appStore.watchEach('kernelInfo', () => {
        discard?.();
        syncGrant();
        void render();
    });
    const off = Bus.on(Events.KERNEL_INVENTORY_CHANGED, render);
    const offLanguage = Bus.on(Events.LANGUAGE_CHANGED, render);
    root.addEventListener('click', click);
    void render();
    return () => {
        disposed = true;
        discard?.();
        review.remove();
        unwatch();
        off();
        offLanguage();
        toggle?.removeEventListener('change', changeGrant);
        if (timer) clearTimeout(timer);
        root.removeEventListener('click', click);
        repair?.replaceChildren();
    };
}
