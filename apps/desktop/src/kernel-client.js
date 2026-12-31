// @ts-check
/**
 * Public controller surface. Preserve function identity for traffic and
 * connections, including cancellation, retries and subscription handles.
 * Host commands unrelated to the kernel stay in api.js.
 */
import { COMMANDS } from '@zephyr/shared';
import { confirmedStopped, validRun, covers } from './kernel-client/session.js';
import {
    invoke, invokeWithStartTicket, refreshKernelSession, currentKernelSession,
    readingKernelSession, coreReplacementInProgress, canFollowRun, replaceControllerSession,
    ownsWriteRun, whileCoreReplaced, attachStartedCore, getConfig,
} from './api.js';

export const transport = 'direct-clash';

export function kernelDiagnostics() {
    return invoke(COMMANDS.KERNEL_DIAGNOSTICS);
}

/** @param {string[]} names */
export function analyzeProfileKernels(names) {
    return invoke(COMMANDS.ANALYZE_PROFILE_KERNELS, { names });
}

/** @param {import('./kernel-client/session.js').RunRef} run
 * @param {'status' | {apply: number} | {defer: number}} [request] */
export function kernelRefresh(run, request = 'status') {
    return invoke(COMMANDS.KERNEL_REFRESH, { run, request });
}

/** A wake event can arrive after a profile switch. Only an authenticated
 * snapshot of that exact ordinary run may start profile recovery.
 * @param {unknown} run
 */
export function ownsResume(run) {
    const current = currentKernelSession()?.info;
    return validRun(run) && current?.caps?.control === 'ClashMihomo' && validRun(current.run)
        && covers(current.run, run) && covers(run, current.run);
}

/** @param {unknown} run */
export async function resumedSession(run) {
    if (!validRun(run) || !canFollowRun(run) || coreReplacementInProgress()) return null;
    const session = await refreshKernelSession();
    return session && session === currentKernelSession() && !coreReplacementInProgress() && ownsResume(run) ? session : null;
}

/** Events identify the operation that finished. A rollback and a retry
 * describe the retired run, never the one we should attach to. No event
 * field is trusted as a credential, a receipt or a profile.
 * @param {'kernel-exited'|'kernel-transition'|'heartbeat'} source
 * @param {any} payload
 */
export async function reconcileKernelSession(source, payload) {
    const previous = currentKernelSession()?.info;
    const live = previous?.run;
    if (source === 'heartbeat') {
        if (payload?.state === 'revoked') {
            // Only invalidate the exact generation the host inspected. A late
            // result cannot close a replacement on the same controller port.
            if (!validRun(payload.run) || !live || !covers(live, payload.run) || !covers(payload.run, live)) return;
            if (coreReplacementInProgress()) return replaceControllerSession(null);
            await refreshKernelSession({ invalidate: true, notify: true });
            return;
        }
        if (!payload || readingKernelSession() || coreReplacementInProgress()) return;
        if (payload.state === 'active') {
            if (!validRun(payload.run) || (live && (!covers(payload.run, live) || covers(live, payload.run)))) return;
        } else if (!['unconfirmed', 'stopped'].includes(payload.state)
            || previous?.evidence?.level === payload.state) return;
    } else {
        const exit = source === 'kernel-exited';
        if (exit && payload?.owner?.role !== 'primary') return;
        const run = exit ? payload.owner.run : payload?.run;
        if (!validRun(run)) {
            // A failed cold recovery can have no published generation.
            if (exit || live || readingKernelSession() || payload?.status !== 'recovery_failed') return;
        } else if (!canFollowRun(run)) return;
        if (exit && live && run.instance === live.instance) {
            // A restart will acquire its own session from the launch receipt.
            // Retire the old requests without racing it for the startup lock.
            if (coreReplacementInProgress()) return replaceControllerSession(null);
            await refreshKernelSession({ invalidate: true, notify: true });
            return;
        }
        if (coreReplacementInProgress()) return;
    }
    await refreshKernelSession({ notify: true });
}

export function getKernelInfo() {
    return invoke(COMMANDS.GET_KERNEL_INFO);
}

/** The native dialog owns the warning and consent.
 * @param {string} language
 */
export async function releaseDisconnectRequirement(language) {
    return await invoke(COMMANDS.RELEASE_DISCONNECT_REQUIREMENT, { language }) === true;
}

export async function restoreDisconnectProtection() {
    const session = currentKernelSession();
    const info = session?.info;
    if (!info || info.disconnectProtection !== 'disabled' || info.runtimeUnconfirmed
        || coreReplacementInProgress() || readingKernelSession()) throw new Error('Stale kernel session');
    const run = info.run;
    if (!validRun(run) && !confirmedStopped(info)) throw new Error('Unconfirmed kernel session');
    const expectedInstance = run ? run.instance : await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION);
    if (!Number.isSafeInteger(expectedInstance) || expectedInstance < 0 || session !== currentKernelSession()
        || coreReplacementInProgress() || readingKernelSession()) throw new Error('Stale kernel session');
    await invoke(COMMANDS.RESTORE_DISCONNECT_PROTECTION, { run, expectedInstance });
}

/** @param {string} language */
export async function acceptOrdinaryStart(language) {
    return await invoke(COMMANDS.ACCEPT_ORDINARY_START, { language }) === true;
}

/** The caller retains the run that supplied its visible group list. Never
 * resubmit an old member index to a replacement process or retry a write
 * after an ambiguous response.
 * @param {import('./kernel-client/session.js').RunRef} run
 * @param {{action: 'read' | 'automatic', group: number} | {action: 'pin', group: number, member: number}} request
 * @returns {Promise<number | null>}
 */
export async function kernelBalancer(run, request) {
    const session = currentKernelSession();
    const info = session?.info;
    const current = () => session === currentKernelSession() && !coreReplacementInProgress()
        && !readingKernelSession() && validRun(run) && validRun(info?.run)
        && covers(run, info.run) && covers(info.run, run)
        && info.caps?.control === 'LocalRpc' && info.evidence?.level === 'routed_ready'
        && info.runtimeUnconfirmed === false && info.native === false;
    if (!current()) throw new Error('Stale kernel session');
    if (!Number.isSafeInteger(request.group) || request.group < 0
        || !['pin', 'read', 'automatic'].includes(request.action)
        || (request.action === 'pin' && (!Number.isSafeInteger(request.member) || request.member < 0))) {
        throw new Error('Invalid selection');
    }
    const result = await invoke(COMMANDS.KERNEL_BALANCER, { run, request });
    if (!current()) throw new Error('Stale kernel session');
    if (result !== null && (!Number.isSafeInteger(result) || result < 0)) throw new Error('Unconfirmed selection');
    if ((request.action === 'pin' && result !== request.member)
        || (request.action === 'automatic' && result !== null)) throw new Error('Unconfirmed selection');
    return result;
}

/** @typedef {string} Family A family ID supplied by KernelInfo.families. */
/** @typedef {{action: 'set_default', kind: Family} | {action: 'set_override', profile: string, kind: Family} | {action: 'clear_override', profile: string}} PreferenceEdit */
/** @typedef {PreferenceEdit | {action: 'activate', profile: string} | {action: 'edit_inactive', profile: string, before: Family|null, after: Family|null}} Preference */
/** @typedef {{action: 'set_federation', previous: boolean, enabled: boolean}} FederationEdit */
/** @typedef {{action: 'clear_matching', profile: string, kind: Family}} ClearMatching */
let editingPreference = false;

/** Capture the visible generation before sending an intent. A pending handoff
 * has no durable effect and must never be rendered as a saved preference.
 * @param {Preference | FederationEdit | ClearMatching} change
 * @param {{signal?: AbortSignal}} [preview]
 */
async function editPreference(change, preview) {
    if (preview?.signal?.aborted) throw new DOMException('Preflight cancelled', 'AbortError');
    const session = currentKernelSession();
    const info = session?.info;
    if (editingPreference || readingKernelSession() || coreReplacementInProgress() || !info
        || info.runtimeUnconfirmed || info.profileOverrideKnown !== true
        || (!confirmedStopped(info) && !validRun(info.run))) {
        throw new Error('KERNEL_PREFERENCE_BUSY');
    }
    if (change.action === 'set_federation' && info.nodeFederation !== change.previous) {
        throw new Error('KERNEL_PREFERENCE_STALE');
    }
    if (change.action === 'clear_matching' && (!validRun(info.run) || info.native || session?.activeConfig !== change.profile
        || info.kind !== change.kind || info.default?.kind !== change.kind || info.profileOverride !== change.kind)) {
        throw new Error('KERNEL_PREFERENCE_STALE');
    }
    editingPreference = true;
    try {
        const result = await invoke(COMMANDS.SET_KERNEL_PREFERENCE, { change, run: info.run });
        if (currentKernelSession() !== session || coreReplacementInProgress() || readingKernelSession()) {
            throw new Error('KERNEL_PREFERENCE_STALE');
        }
        if (result?.status === 'requires_handoff') {
            if (change.action === 'set_federation' || change.action === 'edit_inactive' || change.action === 'clear_matching') throw new Error('KERNEL_PREFERENCE_UNKNOWN');
            if (!preview) return result;
            if (!validRun(info.run)) throw new Error('KERNEL_PREFERENCE_STALE');
            const ready = await managedPreflight({ action: 'preference', change, run: info.run }, preview.signal);
            if (currentKernelSession() !== session || coreReplacementInProgress() || readingKernelSession()
                || ready?.kind !== result.target?.kind || preview.signal?.aborted) {
                if (ready?.planId) await discardPreflight(ready.planId);
                if (preview.signal?.aborted) throw new DOMException('Preflight cancelled', 'AbortError');
                throw new Error('KERNEL_PREFERENCE_STALE');
            }
            return { status: 'prepared', ready };
        }
        if (result?.status !== 'saved') throw new Error('KERNEL_PREFERENCE_UNKNOWN');
        const updated = await refreshKernelSession({ notify: true, preferenceOnly: true });
        const run = updated?.info.run;
        if (!updated || currentKernelSession() !== updated || coreReplacementInProgress()
            || (change.action === 'set_federation' && updated.info.nodeFederation !== change.enabled)
            || (change.action === 'clear_matching' && (updated.activeConfig !== change.profile || updated.info.kind !== change.kind
                || updated.info.default?.kind !== change.kind || updated.info.profileOverrideKnown !== true || updated.info.profileOverride !== null))
            || (info.run ? !validRun(run) || !covers(run, info.run) || !covers(info.run, run) : !confirmedStopped(updated.info))) {
            throw new Error('KERNEL_PREFERENCE_STALE');
        }
        return result;
    } finally {
        editingPreference = false;
    }
}

/** Save an explicit preference if it cannot affect this run. Otherwise
 * prepare the same intent against the original run and await user review.
 * Cancellation applies to preparation only. It cannot undo a saved edit.
 * @param {PreferenceEdit} change
 * @param {AbortSignal} [signal]
 */
export function preflightKernelPreference(change, signal) {
    return editPreference(Object.freeze({ ...change }), { signal });
}

/** @param {Family} kind */
export function setDefaultKernel(kind) {
    return editPreference({ action: 'set_default', kind });
}

/** @param {string} profile @param {Family} kind */
export function clearMatchingOverride(profile, kind) {
    return editPreference({ action: 'clear_matching', profile, kind });
}

/** @param {boolean} enabled */
export function setNodeFederation(enabled) {
    return editPreference({ action: 'set_federation', previous: !enabled, enabled });
}

/** @param {string} profile @param {Family|null} kind */
export function setProfileKernel(profile, kind) {
    return editPreference(kind === null
        ? { action: 'clear_override', profile }
        : { action: 'set_override', profile, kind });
}

/** A subscription card may be older than the session, or than another
 * profile edit. The host compares the stored family inside its write guard.
 * @param {string} profile @param {Family|null} before @param {Family|null} after
 * @param {import('./kernel-client/session.js').RunRef|null} run
 */
export async function editInactiveKernel(profile, before, after, run) {
    const session = currentKernelSession();
    const live = session?.info.run;
    const matches = run === null ? confirmedStopped(session?.info)
        : validRun(run) && validRun(live) && covers(live, run) && covers(run, live);
    if (!matches || !session || session.activeConfig === profile || before === after) throw new Error('KERNEL_PREFERENCE_STALE');
    return editPreference({ action: 'edit_inactive', profile, before, after });
}

/** @param {string} profile */
export function resolveProfileActivation(profile) {
    return editPreference({ action: 'activate', profile });
}

/** Resolve a profile once at the shared subscription, home and tray entry.
 * Only the host can commit the profile and its session. A null result leaves
 * same-family activation with the ordinary profile loader.
 * @param {string} profile @param {AbortSignal} [signal]
 * @param {(kind: string) => void} [preparing]
 */
export async function activateExtensionProfile(profile, signal, preparing) {
    const session = currentKernelSession();
    const info = session?.info;
    if (!session || !validRun(info.run) || !info.activationTargets?.length || session.activeConfig === profile) return null;
    const result = await resolveProfileActivation(profile);
    const kind = result?.target?.kind;
    if (result?.status !== 'requires_handoff' || !kind || result.target.flavor !== 'release'
        || currentKernelSession() !== session || signal?.aborted) throw new Error('KERNEL_PREFERENCE_STALE');
    if (kind === info.kind && info.evidence?.level === 'applied') return null;
    if (!info.activationTargets.includes(kind)) throw new Error('KERNEL_PREFERENCE_UNSUPPORTED');
    preparing?.(kind);
    /** @type {Promise<boolean> | undefined} */
    let cancellation;
    let cancel = () => {};
    const abort = () => cancel();
    signal?.addEventListener('abort', abort, { once: true });
    let receipt;
    try {
        receipt = await invokeWithStartTicket(COMMANDS.ACTIVATE_KERNEL_PROFILE, { profile, kind, run: info.run }, ticket => {
            cancel = () => { cancellation ??= discardPreflight(ticket); };
            if (signal?.aborted) cancel();
        });
        if (!validRun(receipt?.run) || receipt.run.session !== info.run.session || receipt.run.instance <= info.run.instance) {
            throw new Error('Invalid profile receipt');
        }
    } catch (error) {
        // A rejected plan has not retired the process. A failed status read
        // must not tear down a working controller in response to cancellation.
        if (error && typeof error === 'object' && 'status' in error && error.status === 'blocked') {
            if (signal?.aborted && await cancellation === true && currentKernelSession() === session) {
                throw new DOMException('Preparation cancelled', 'AbortError');
            }
        } else if (currentKernelSession() === session) {
            await refreshKernelSession({ invalidate: true, notify: true });
        }
        throw error;
    } finally {
        signal?.removeEventListener('abort', abort);
    }
    const next = await refreshKernelSession({ invalidate: true, receipt: receipt.run, notify: true });
    if (!next || !validRun(next.info.run) || !covers(receipt.run, next.info.run) || !covers(next.info.run, receipt.run)) {
        throw new Error('KERNEL_PREFERENCE_STALE');
    }
    if (receipt.status === 'rolled_back' && next.activeConfig === session.activeConfig && next.info.kind === info.kind) {
        throw new Error('KERNEL_PROFILE_ROLLED_BACK');
    }
    if (receipt.status !== 'observing' || next.activeConfig !== profile || next.info.kind !== kind) {
        throw new Error('KERNEL_PROFILE_ACTIVATION_FAILED');
    }
    return next;
}

export function listKernels() {
    return invoke(COMMANDS.LIST_KERNELS);
}

/** A device grant belongs to one bundled run, never to the desktop process.
 * @param {import('./kernel-client/session.js').RunRef} run
 * @param {boolean} enable
 * @param {AbortSignal} signal
 */
export async function switchBundledTun(run, enable, signal) {
    const previous = currentKernelSession();
    if (!previous?.activeConfig || !ownsWriteRun(run) || signal.aborted) throw new Error('Stale TUN request');
    let cancel = () => {};
    const abort = () => cancel();
    signal.addEventListener('abort', abort, { once: true });
    try {
        const { receipt, started } = await whileCoreReplaced(async () => {
            const receipt = await invokeWithStartTicket(COMMANDS.SWITCH_BUNDLED_TUN, { run, enable }, id => {
                cancel = () => { void discardPreflight(id); };
                if (signal.aborted) cancel();
            });
            if (!validRun(receipt?.run) || receipt.run.session !== run.session || receipt.run.instance <= run.instance
                || !['observing', 'rolled_back'].includes(receipt.status)) throw new Error('Invalid TUN receipt');
            return { receipt, started: await attachStartedCore(receipt) };
        });
        const actual = receipt.status === 'observing' ? enable : !enable;
        const fact = currentKernelSession()?.facts.tunEnabled;
        if (!ownsWriteRun(receipt.run) || started.active_config !== previous.activeConfig
            || fact?.value !== actual || fact.source !== (actual ? 'observed' : 'kernel')) {
            throw new Error('Unconfirmed TUN handoff');
        }
        return { run: receipt.run, activeConfig: started.active_config, actual };
    } catch (error) {
        // A rejected preparation cannot have retired the previous process.
        if (!(error && typeof error === 'object' && 'status' in error && error.status === 'blocked')
            && currentKernelSession() === previous) {
            await refreshKernelSession({ invalidate: true, notify: true });
        }
        throw error;
    } finally {
        signal.removeEventListener('abort', abort);
    }
}

/** Capture before showing the reset confirmation. Only a confirmed stop can
 * authorize the no-run path; extensions have no bundled write handle either.
 * @typedef {{run: import('./kernel-client/session.js').RunRef|null, expectedInstance: number}} HostedReset
 */
/** @returns {Promise<HostedReset|null>} */
export async function hostedResetTarget() {
    if (coreReplacementInProgress()) throw new Error('TUN_RECORD_RETIRED');
    const session = await refreshKernelSession({ preferenceOnly: true });
    if (!session || session !== currentKernelSession() || coreReplacementInProgress()) throw new Error('TUN_RECORD_RETIRED');
    const run = session.info.run;
    if (validRun(run)) return ownsWriteRun(run) ? { run, expectedInstance: run.instance } : null;
    if (!confirmedStopped(session.info)) throw new Error('TUN_RECORD_RETIRED');
    const expectedInstance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION);
    if (!Number.isSafeInteger(expectedInstance) || expectedInstance < 0 || session !== currentKernelSession()
        || coreReplacementInProgress()) throw new Error('TUN_RECORD_RETIRED');
    return { run: null, expectedInstance };
}

/** @param {HostedReset} expected */
export async function recheckResetTarget(expected) {
    const current = await hostedResetTarget().catch(() => null);
    if (!current || current.expectedInstance !== expected.expectedInstance) return false;
    return expected.run ? ownsWriteRun(expected.run) : current.run === null;
}

// Linux still disables TUN by rewriting the config and restarting. Only
// share the final, locked device check with the hosted platforms.
export async function clearInlineTunIfOff() {
    const target = await hostedResetTarget();
    if (!target) throw new Error('TUN_RECORD_RETIRED');
    if (target.run) {
        const config = /** @type {any} */ (await getConfig());
        if (!ownsWriteRun(target.run) || typeof config?.tun?.enable !== 'boolean') {
            throw new Error('TUN_UPDATE_UNCONFIRMED');
        }
        if (config.tun.enable) return false;
    }
    await invoke(COMMANDS.RESET_HOSTED_TUN, target);
    if (coreReplacementInProgress() || (target.run ? !ownsWriteRun(target.run) : !confirmedStopped(currentKernelSession()?.info))) {
        throw new Error('TUN_RECORD_RETIRED');
    }
    return true;
}

/** @param {HostedReset} target @param {AbortSignal} signal */
export async function resetHostedTun({ run, expectedInstance }, signal) {
    const stale = () => new Error('TUN_RECORD_RETIRED');
    if (signal.aborted || coreReplacementInProgress()) throw stale();
    if (!run) {
        const session = await refreshKernelSession();
        if (!Number.isSafeInteger(expectedInstance) || expectedInstance < 0 || !confirmedStopped(session?.info)
            || signal.aborted || coreReplacementInProgress() || session !== currentKernelSession()) throw stale();
        await invoke(COMMANDS.RESET_HOSTED_TUN, { run: null, expectedInstance });
        if (session !== currentKernelSession() || coreReplacementInProgress()) throw stale();
        return null;
    }
    if (!ownsWriteRun(run)) throw stale();
    const session = await refreshKernelSession();
    const fact = session?.facts.tunEnabled;
    if (signal.aborted || !ownsWriteRun(run) || session !== currentKernelSession()
        || typeof fact?.value !== 'boolean' || fact.source !== (fact.value ? 'observed' : 'kernel')) throw stale();
    const handoff = fact.value ? await switchBundledTun(run, false, signal) : null;
    const expected = handoff?.run ?? run;
    if (signal.aborted || handoff?.actual || !ownsWriteRun(expected)) throw stale();
    await invoke(COMMANDS.RESET_HOSTED_TUN, { run: expected, expectedInstance: expected.instance });
    if (!ownsWriteRun(expected)) throw stale();
    return handoff;
}

/** A connection attempt can start an installed Windows service. Only call
 * on an explicit request. Inventory and preflight must stay read-only. */
export function connectTunService() {
    return invoke(COMMANDS.GET_TUN_SERVICE_STATUS);
}

export function inspectTunService() {
    return invoke(COMMANDS.GET_TUN_SERVICE_STATUS, { passive: true });
}

export function installTunService() {
    return invoke(COMMANDS.INSTALL_TUN_SERVICE);
}

export function uninstallTunService() {
    return invoke(COMMANDS.UNINSTALL_TUN_SERVICE);
}

/** @param {string} kind */
export function checkKernelUpdate(kind) {
    return invoke(COMMANDS.CHECK_KERNEL_UPDATE, { kind });
}

/**
 * @param {string} kind
 * @param {string} [latestTag]
 */
export function installKernel(kind, latestTag) {
    return invoke(COMMANDS.INSTALL_KERNEL, latestTag === undefined ? { kind } : { kind, latestTag });
}

/**
 * @param {string} kind
 * @param {string} [latestTag]
 * @param {{archiveSha256: string, cleanupOnly: boolean}} [slot]
 */
export function uninstallKernel(kind, latestTag, slot) {
    const target = latestTag === undefined ? { kind } : { kind, latestTag };
    return invoke(COMMANDS.UNINSTALL_KERNEL, slot === undefined ? target : {
        ...target, archiveSha256: slot.archiveSha256, cleanupOnly: slot.cleanupOnly,
    });
}

/**
 * @param {string} kind
 * @param {string} ticket
 */
export function cancelKernelInstall(kind, ticket) {
    return invoke(COMMANDS.CANCEL_KERNEL_INSTALL, { kind, ticket });
}

/** Opens the host's file picker and consent dialog. */
export function previewNativeKernel() {
    return invoke(COMMANDS.PREVIEW_NATIVE_KERNEL);
}

/** @param {string} operationId */
export function preflightNativeKernel(operationId) {
    return invoke(COMMANDS.PREFLIGHT_NATIVE_KERNEL, { operationId });
}

/** Request a separate host confirmation for a checked, local document.
 * Only the backend can supply the published generation. A failed restoration
 * is an error and must never look like a successful rollback.
 * @param {string} planId
 */
export function activateNativeKernel(planId) {
    return activatePlan(COMMANDS.ACTIVATE_NATIVE_KERNEL, planId);
}

/** Request handoff of an explicitly prepared managed switch.
 * @param {string} planId
 */
export function switchKernel(planId) {
    return activatePlan(COMMANDS.SWITCH_KERNEL, planId);
}

/** The destination and any conditional preference edits stay with the host.
 * @param {import('./kernel-client/session.js').RunRef} run
 */
export async function undoKernelSwitch(run) {
    const info = currentKernelSession()?.info;
    if (!validRun(run) || !validRun(info?.run) || info.canUndoSwitch !== true || info.runtimeUnconfirmed
        || !covers(info.run, run) || !covers(run, info.run) || readingKernelSession() || coreReplacementInProgress()) {
        throw new Error('Stale kernel session');
    }
    let receipt;
    try {
        receipt = await invoke(COMMANDS.UNDO_KERNEL_SWITCH, {
            run: { session: run.session, instance: run.instance, apply: run.apply },
        });
        if (!validRun(receipt) || receipt.session !== run.session || receipt.instance <= run.instance) {
            throw new Error('Invalid undo receipt');
        }
    } catch (error) {
        if (!(error && typeof error === 'object' && 'status' in error && error.status === 'blocked')
            && currentKernelSession()?.info === info) {
            await refreshKernelSession({ invalidate: true, notify: true });
        }
        throw error;
    }
    const restored = await refreshKernelSession({ invalidate: true, receipt, notify: true });
    return !!restored && validRun(restored.info.run) && covers(receipt, restored.info.run) && covers(restored.info.run, receipt);
}

/** @param {string} command
 * @param {string} planId
 */
async function activatePlan(command, planId) {
    if (typeof planId !== 'string' || !planId) throw new TypeError('Missing kernel plan');
    let receipt;
    try {
        receipt = await invoke(command, { planId });
    } catch (error) {
        if (error && typeof error === 'object' && 'status' in error && error.status === 'blocked') {
            if ('reason' in error && error.reason && typeof error.reason === 'object'
                && 'state' in error.reason && error.reason.state === 'rebuild_profile') return rebuildRequired();
        } else {
            await refreshKernelSession({ invalidate: true, notify: true });
        }
        throw error;
    }
    await refreshKernelSession({ invalidate: true, receipt: receipt.run, notify: true });
    return receipt;
}

// No automatic reload. The profile on disk may have changed.
async function rebuildRequired() {
    const { t } = await import('./i18n.js');
    throw Object.assign(new Error(t('kernelReapplyProfile')), {
        status: 'blocked', reason: { state: 'rebuild_profile' },
    });
}

/** @param {string} id The pending operation ID or its completed plan ID. */
export function cancelKernelPreflight(id) {
    return invoke(COMMANDS.CANCEL_KERNEL_PREFLIGHT, { id });
}

/** @param {string} planId @param {number} node Original zero-based source slot. */
export function probeKernel(planId, node) {
    if (!planId || !Number.isSafeInteger(node) || node < 0) throw new TypeError('Invalid probe');
    return invoke(COMMANDS.PROBE_KERNEL, { planId, node });
}

/** Check the confirmed profile. Only the host can choose its source and grants.
 * @param {string} kind
 * @param {AbortSignal} [signal]
 */
export function preflightKernel(kind, signal) {
    return managedPreflight({ action: 'check', kind }, signal);
}

/** Preview the active profile and its live choices for a later switch.
 * @param {string} kind
 * @param {import('./kernel-client/session.js').RunRef} run
 * @param {AbortSignal} [signal]
 */
export function preflightKernelSwitch(kind, run, signal) {
    if (!validRun(run)) return Promise.reject(new Error('Stale kernel session'));
    return managedPreflight({ action: 'switch', kind, run }, signal);
}

/** The coordinates select a host receipt, never a download or executable path.
 * @param {string} kind @param {string} tag @param {string} archive
 * @param {import('./kernel-client/session.js').RunRef} run @param {AbortSignal} signal
 */
export async function preflightKernelVersion(kind, tag, archive, run, signal) {
    const session = currentKernelSession();
    const current = () => session && session === currentKernelSession() && session.info.kind === kind
        && !session.info.native && !session.info.federated && session.info.runtimeUnconfirmed === false
        && !readingKernelSession() && !coreReplacementInProgress() && validRun(run) && validRun(session.info.run)
        && covers(run, session.info.run) && covers(session.info.run, run);
    if (!current() || !/^v\d+\.\d+\.\d+$/.test(tag) || !/^[a-f0-9]{64}$/.test(archive)) throw new Error('Invalid build');
    const ready = await managedPreflight({ action: 'version', kind, tag, archive, run }, signal);
    if (!current() || !ready?.planId || ready.kind !== kind || ready.version !== tag
        || ready.managed?.intent !== 'restart' || signal.aborted) {
        if (ready?.planId) await discardPreflight(ready.planId);
        throw new Error('Stale kernel version');
    }
    return ready;
}

/** A static choice requires a distinct preview and a fresh process. The
 * host resolves the indices from its own immutable source generation.
 * @param {import('./kernel-client/session.js').RunRef} run
 * @param {number} group @param {number} member @param {AbortSignal} [signal]
 */
export async function preflightStaticChoice(run, group, member, signal) {
    const session = currentKernelSession();
    const entry = session?.routedMenu?.groups.find(item => item.slot === group);
    const current = () => session && currentKernelSession() === session && !readingKernelSession()
        && !coreReplacementInProgress() && validRun(run) && validRun(session.info.run)
        && covers(run, session.info.run) && covers(session.info.run, run);
    if (!current() || entry?.kind !== 'static' || !Number.isSafeInteger(member)
        || member < 0 || member >= entry.members.length || member === entry.selected) throw new Error('Invalid selection');
    const ready = await managedPreflight({ action: 'select', group, member, run }, signal);
    if (!current() || !ready?.planId || ready.kind !== session?.info.kind || ready.managed?.intent !== 'restart'
        || ready.managed.selectorDefaults?.changed !== 1 || signal?.aborted) {
        if (ready?.planId) await discardPreflight(ready.planId);
        throw new Error('Stale kernel session');
    }
    return ready;
}

/** @param {string} id */
async function discardPreflight(id) {
    try { return await cancelKernelPreflight(id); }
    catch { return false; } // The host expires abandoned plans independently.
}

/** @param {{action: 'check', kind: Family} | {action: 'switch', kind: Family, run: import('./kernel-client/session.js').RunRef} | {action: 'version', kind: Family, tag: string, archive: string, run: import('./kernel-client/session.js').RunRef} | {action: 'select', group: number, member: number, run: import('./kernel-client/session.js').RunRef} | {action: 'preference', change: Preference, run: import('./kernel-client/session.js').RunRef}} intent
 * @param {AbortSignal} [signal]
 */
async function managedPreflight(intent, signal) {
    const aborted = () => new DOMException('Preflight cancelled', 'AbortError');
    if (signal?.aborted) throw aborted();
    /** @type {string | undefined} */
    let ticket;
    /** @type {Promise<boolean> | undefined} */
    let cancellation;
    const cancel = () => {
        if (ticket) cancellation ??= discardPreflight(ticket);
    };
    signal?.addEventListener('abort', cancel, { once: true });
    try {
        const ready = await invokeWithStartTicket(COMMANDS.PREFLIGHT_KERNEL, { intent }, id => {
            ticket = id;
            if (signal?.aborted) cancel();
        });
        if (signal?.aborted) {
            // Completion can beat the ticket or race a failed cancellation.
            if (!await cancellation) await discardPreflight(ready.planId);
            throw aborted();
        }
        return ready;
    } catch (error) {
        if (signal?.aborted) throw aborted();
        if (intent.action !== 'check' && error && typeof error === 'object'
            && 'state' in error && error.state === 'rebuild_profile') return rebuildRequired();
        throw error;
    } finally {
        signal?.removeEventListener('abort', cancel);
    }
}

export {
    currentKernelSession, refreshKernelSession,
    getConfig, getProxies, getProxiesMerged,
    getProxyProviders, getProxyRecord, switchProxy, switchProxyResult,
    getConnections, closeConnection, closeAllConnections, testProxy, restartCore,
} from './api.js';
export { connectTraffic, forceReconnect } from './websocket.js';
