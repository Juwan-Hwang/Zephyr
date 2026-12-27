// @ts-check
import { activateExtensionProfile, currentKernelSession, listKernels } from '../../kernel-client.js';
import { t } from '../../i18n.js';
import { Bus, Events } from '../events.js';
import { showConfirmModal, showNotification } from '../notifications.js';
import { transferProgress } from './progress.js';

/** Each switch owns only its preparation ticket. Cancelling here never
 * cancels an independent install or assumes a handoff has been reversed.
 * @param {string} kind @param {AbortController} controller
 */
function progress(kind, controller) {
    const card = document.createElement('aside');
    card.className = 'fixed bottom-6 end-6 z-[var(--z-toast)] glass-card flex items-center gap-3 p-3 text-sm';
    const status = document.createElement('span');
    status.setAttribute('role', 'status');
    status.textContent = kind + ' · ' + t('updStagePreparing');
    const cancel = document.createElement('button');
    cancel.type = 'button';
    cancel.className = 'btn btn-secondary';
    cancel.textContent = t('kernelExtCancel');
    cancel.addEventListener('click', () => {
        cancel.disabled = true;
        controller.abort();
    }, { once: true });
    card.append(status, cancel);
    let closed = false;
    const update = async () => {
        if (closed || controller.signal.aborted) return;
        if (!card.isConnected) document.body.append(card);
        try {
            const rows = await listKernels();
            if (closed || controller.signal.aborted) return;
            const row = Array.isArray(rows) && rows.find(item => item?.kind === kind);
            status.textContent = kind + ' · ' + ((row && transferProgress(row)) || t('checking'));
        } catch { /* Inventory is optional. The host still owns activation. */ }
        if (!closed && !controller.signal.aborted) timer = setTimeout(update, 900);
    };
    let timer = setTimeout(update, 400);
    return () => {
        closed = true;
        clearTimeout(timer);
        card.remove();
        Bus.emit(Events.KERNEL_INVENTORY_CHANGED);
    };
}

/** Only counts and known categories may reach this dialog. The host has
 * already discarded the plan. Retry starts at intent resolution again.
 * @param {any} reason
 */
function repairMessage(reason) {
    const loss = reason?.profile_loss;
    const audit = reason?.audit;
    const lines = [];
    if (loss && typeof loss.retain === 'boolean'
        && [loss.dropped, loss.stale, loss.impacts].every(n => Number.isSafeInteger(n) && n >= 0)) {
        if (loss.dropped) lines.push(t('kernelExtDropped', { n: loss.dropped }));
        if (loss.stale) lines.push(t('kernelExtStale', { n: loss.stale }));
        if (loss.impacts) lines.push(t('kernelExtImpacts', { n: loss.impacts }));
        if (loss.retain && !lines.length) lines.push(t('kernelExtIncomplete'));
    } else if (audit?.section === 'rule' && Number.isSafeInteger(audit.index) && audit.index >= 0
        && ['implicit_direct', 'protection_lost', 'rejection_weakened', 'rule_target_lost', 'path_unknown'].includes(audit.code)) {
        lines.push(t('kernelExtUnsafeRule', { n: audit.index + 1 }));
    }
    return lines.join(' · ');
}

/** @param {string} profile */
export async function activateWithProgress(profile) {
    const before = currentKernelSession();
    for (;;) {
        try {
            return await attempt(profile);
        } catch (error) {
            const reason = error && typeof error === 'object' && 'reason' in error ? error.reason : null;
            const message = repairMessage(reason);
            if (message && before && before === currentKernelSession()) {
                const retry = await showConfirmModal(t('kernelExtIncomplete'), message, { confirmText: t('kernelExtRetry') });
                if (before !== currentKernelSession()) throw new Error(t('kernelExtOperationError'));
                if (!retry) return { session: before, fallbackOccurred: true };
                continue;
            }
            const state = reason && typeof reason === 'object' && 'state' in reason ? reason.state : null;
            if (state === 'rebuild_profile') throw new Error(t('kernelReapplyProfile'));
            if (state === 'build') throw new Error(t('kernelExtRepair'));
            if (state === 'missing_build') throw new Error(t('kernelExtMissing'));
            throw new Error(t('kernelExtOperationError'));
        }
    }
}

/** @param {string} profile */
async function attempt(profile) {
    const controller = new AbortController();
    const before = currentKernelSession();
    /** @type {(() => void) | undefined} */
    let close;
    try {
        const session = await activateExtensionProfile(profile, controller.signal, kind => {
            close = progress(kind, controller);
        });
        return session && { session, fallbackOccurred: false };
    } catch (error) {
        const current = currentKernelSession();
        if (error instanceof DOMException && error.name === 'AbortError' && before && before === current) {
            return { session: before, fallbackOccurred: true };
        }
        if (error instanceof Error && error.message === 'KERNEL_PROFILE_ROLLED_BACK'
            && current && current.activeConfig === before?.activeConfig) {
            showNotification(t('kernelRolledBack'), 'warning');
            return { session: current, fallbackOccurred: true };
        }
        throw error;
    } finally {
        close?.();
    }
}
