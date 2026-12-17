// @ts-check
/**
 * Unlock check runs: the queue of nodes, the checks in flight, the results.
 *
 * - One node at a time: every check goes through the hidden speed-test group,
 *   which points at one node, so the node holds the group (withSpeedTestGroup)
 *   for its whole run, the way the download test and the exit lookup do.
 * - Inside a node, at most MAX_IN_FLIGHT checks run at once, one service per
 *   `unlock_check` call (`only: [id]`), so each row fills in as its own answer
 *   lands instead of all of them after the slowest.
 * - Cancel stops the backend checks (unlock_check_cancel, which leaves the
 *   exit-address lookups alone) and marks what had not answered as cancelled.
 * - A single service can be checked again on its own (retryService).
 * - A run belongs to the adapter it checked (its core id): when a provider
 *   replaces the node under the same name, its results are dropped
 *   (reconcileUnlockResults, forgetUnlockNode).
 * - A speed test takes priority: a run stops starting checks once one
 *   starts, and the checks it interrupted are not counted as failures.
 * - Results live in memory for this session only, like the speed results.
 *
 * @module ui/unlock/runner
 */

import {
    unlockCheck, unlockCheckGeneration, cancelUnlockChecks, speedTestPort, speedTestReadyGeneration, selectSpeedTestNode,
    getProxyRecord, SPECIAL_PROXY_NAMES,
} from '../../api.js';
import { withSpeedTestGroup, isSpeedTestRunning, onSpeedTestChange } from '../speed-test.js';
import { SERVICES, MAX_IN_FLIGHT } from './model.js';
import { proxyLogger as logger } from '../../utils/logger.js';


/**
 * @typedef {import('./model.js').UnlockResult} UnlockResult
 * @typedef {'queued' | 'running' | 'done' | 'failed' | 'cancelled'} ItemState
 * @typedef {{ id: string, state: ItemState, result?: UnlockResult, error?: string, startedAt?: number }} Item
 * @typedef {'queued' | 'running' | 'done' | 'cancelled' | 'error'} RunState
 * @typedef {'no_listener' | 'busy' | 'special' | 'selection' | 'generic'} RunError
 * @typedef {{ leaf: string, state: RunState, items: Map<string, Item>, startedAt?: number, finishedAt?: number, error?: RunError, errorDetail?: string, nodeId?: string, previous?: NodeRun }} NodeRun
 */

/** @type {Map<string, NodeRun>} */
const runs = new Map();
/** @type {string[]} */
const queue = [];
/**
 * The running node. `abort` ends its controller reads when it is stopped.
 * @typedef {{ leaf: string, cancelled: boolean, abort: AbortController }} RunToken
 */
/** @type {RunToken | null} */
let active = null;
let pumping = false;
/**
 * The backend Stop last sent (unlock_check_cancel bumps the generation): a
 * run reads its generation only after it lands, so a Stop sent just before
 * the run cannot arrive late and cancel it.
 * @type {Promise<void>}
 */
let backendStop = Promise.resolve();

/** Send the backend Stop; resolves once it has landed (or failed). */
function stopBackend() {
    const sent = backendStop.then(() => cancelUnlockChecks()).then(() => {}, (err) => { logger.warn('unlock stop failed', err); });
    backendStop = sent;
    return sent;
}
/** @type {Set<(leaf: string | null) => void>} */
const listeners = new Set();

/** @param {string | null} leaf */
function emit(leaf) {
    for (const fn of listeners) {
        try { fn(leaf); } catch (err) { logger.warn('listener failed', err); }
    }
}

/**
 * Called when any run changes (the node's name, or null for several).
 * @param {(leaf: string | null) => void} fn
 * @returns {() => void}
 */
export function onUnlockChange(fn) {
    listeners.add(fn);
    return () => { listeners.delete(fn); };
}

/** @param {string} leaf @returns {NodeRun | undefined} */
export function unlockRunOf(leaf) {
    return runs.get(leaf);
}

/** Whether a check is running or waiting. */
export function isUnlockBusy() {
    return !!active || queue.length > 0;
}

/** The node being checked now, if any. */
export function activeUnlockLeaf() {
    return active?.leaf ?? null;
}

/** Nodes waiting their turn, in order. */
export function queuedUnlockLeaves() {
    return [...queue];
}

/**
 * Progress of one run.
 * @param {NodeRun | undefined} run
 */
export function progressOf(run) {
    const items = run ? [...run.items.values()] : [];
    const total = items.length;
    const finished = items.filter((i) => i.state === 'done' || i.state === 'failed' || i.state === 'cancelled').length;
    const failed = items.filter((i) => i.state === 'failed').length;
    const cancelled = items.filter((i) => i.state === 'cancelled').length;
    return { total, finished, failed, cancelled, fraction: total ? finished / total : 0 };
}

/** @param {any} node @returns {string | undefined} */
function adapterId(node) {
    return typeof node?.id === 'string' && node.id.trim() ? node.id : undefined;
}

/**
 * Drop the results of nodes a provider snapshot shows were replaced (same
 * name, another adapter id). A run with no id recorded is left alone.
 * @param {Record<string, any>} proxies
 */
export function reconcileUnlockResults(proxies) {
    let changed = false;
    for (const [leaf, run] of runs) {
        if (!run.nodeId || !Object.prototype.hasOwnProperty.call(proxies, leaf)) continue;
        const now = adapterId(proxies[leaf]);
        // A snapshot without an id says nothing about replacement.
        if (!now || run.nodeId === now) continue;
        changed = forgetUnlockNode(leaf, false) || changed;
    }
    if (changed) emit(null);
}

/**
 * Forget one node's results (its adapter was replaced). A run in progress for
 * it is stopped.
 * @param {string} leaf
 * @param {boolean} [notify]
 * @returns {boolean} whether there was anything to forget
 */
export function forgetUnlockNode(leaf, notify = true) {
    if (!runs.has(leaf)) return false;
    const i = queue.indexOf(leaf);
    if (i >= 0) queue.splice(i, 1);
    if (active?.leaf === leaf) {
        active.cancelled = true;
        active.abort.abort();
        void stopBackend();
    }
    runs.delete(leaf);
    if (notify) emit(leaf);
    return true;
}

/** @param {string[] | null | undefined} only */
function newItems(only) {
    const ids = only && only.length ? only : SERVICES.map((s) => s.id);
    return new Map(ids.map((id) => [id, /** @type {Item} */ ({ id, state: 'queued' })]));
}

/**
 * Check `leaves` (in order) for every service, or only `only`.
 * A node already queued, or running and not stopped, is left as it is; one
 * whose run was just stopped is queued again behind it.
 * @param {string[]} leaves
 * @param {{ only?: string[] }} [opts]
 */
export function startUnlockCheck(leaves, { only } = {}) {
    for (const leaf of leaves) {
        if (!leaf || queue.includes(leaf) || (active?.leaf === leaf && !active.cancelled)) continue;
        const prev = runs.get(leaf);
        // A single-service retry keeps copies of the other rows of the earlier
        // run (the earlier run's teardown must not touch the new records);
        // with no earlier run it checks just those services.
        const keep = only && prev;
        const items = keep
            ? new Map([...prev.items].map(([k, v]) => [k, { ...v }]))
            : newItems(only);
        if (keep) for (const id of only) items.set(id, { id, state: 'queued' });
        runs.set(leaf, {
            leaf, state: 'queued', items,
            startedAt: keep ? prev.startedAt : undefined,
            nodeId: keep ? prev.nodeId : undefined,
            // Restored if the run is turned away before it starts (a speed
            // test is running): a refused check never erases earlier results.
            previous: prev && { ...prev, previous: undefined },
        });
        queue.push(leaf);
        emit(leaf);
    }
    void pump();
}

/**
 * Check one service of `leaf` again (keeps the node's other results).
 * @param {string} leaf
 * @param {string} id
 */
export function retryService(leaf, id) {
    startUnlockCheck([leaf], { only: [id] });
}

/** Stop the running node and drop the queue. */
export async function cancelUnlockCheck() {
    for (const leaf of queue.splice(0)) {
        const run = runs.get(leaf);
        if (run) {
            for (const item of run.items.values()) if (item.state === 'queued') item.state = 'cancelled';
            run.state = 'cancelled';
        }
    }
    if (active) {
        active.cancelled = true;
        active.abort.abort();
    }
    emit(null);
    await stopBackend();
}

async function pump() {
    if (pumping) return;
    pumping = true;
    try {
        while (queue.length) {
            const leaf = /** @type {string} */ (queue.shift());
            active = { leaf, cancelled: false, abort: new AbortController() };
            try {
                await runNode(leaf, active);
            } finally {
                active = null;
            }
        }
    } finally {
        pumping = false;
        emit(null);
    }
}

/**
 * @param {string} leaf
 * @param {RunToken} token
 */
async function runNode(leaf, token) {
    const run = runs.get(leaf);
    if (!run) return;
    const fail = (/** @type {RunError} */ error, /** @type {string} */ detail = '') => {
        run.state = 'error';
        run.error = error;
        run.errorDetail = detail;
        run.finishedAt = Date.now();
        for (const item of run.items.values()) if (item.state === 'queued' || item.state === 'running') item.state = 'cancelled';
        emit(leaf);
    };
    const previous = run.previous;
    delete run.previous;
    // Turned away before any check ran: the earlier results stay.
    const refuseBusy = () => {
        if (previous) {
            run.items = new Map([...previous.items].map(([k, v]) => [k, { ...v }]));
            run.startedAt = previous.startedAt;
            run.nodeId = previous.nodeId;
        }
        return fail('busy');
    };
    if (SPECIAL_PROXY_NAMES.has(leaf.toUpperCase())) return fail('special');
    if (isSpeedTestRunning()) return refuseBusy();
    run.state = 'running';
    run.startedAt ??= Date.now();
    emit(leaf);

    /** @type {number} */
    let generation;
    /** @type {number | null} */
    let port;
    /** @type {number | null} */
    let unlockGeneration;
    try {
        // Read before anything else: a Stop from here on reaches every check
        // of this run, even one that has not reached the backend yet.
        await backendStop;
        unlockGeneration = await unlockCheckGeneration().catch(() => null);
        generation = await speedTestReadyGeneration();
        port = await speedTestPort();
    } catch (err) {
        // Stop pressed while the setup calls were pending: a stopped run.
        if (token.cancelled) return finishCancelled(run, leaf);
        return fail('generic', String(err));
    }
    if (token.cancelled) return finishCancelled(run, leaf);
    if (!port) return fail('no_listener');
    // Without it, a Stop pressed before a check reaches the backend is lost.
    if (unlockGeneration == null) return fail('generic', 'unlock generation unavailable');

    /** @type {string[]} */
    let ids = [];
    let busy = false;
    /**
     * A speed test started during the run: it goes first, so the checks in
     * flight are stopped at once instead of holding its turn until they end.
     */
    let interrupted = false;
    const interrupt = () => {
        if (interrupted || token.cancelled || !isSpeedTestRunning()) return;
        interrupted = true;
        void stopBackend();
    };
    const stopping = () => {
        interrupt();
        return token.cancelled || interrupted;
    };
    const { signal } = token.abort;
    /** @type {(() => void) | undefined} */
    let unwatch;
    try {
        await withSpeedTestGroup(async () => {
            if (token.cancelled) return;
            // A speed test started while the listener was looked up: its
            // precheck may be running now, outside this group turn.
            if (isSpeedTestRunning()) { busy = true; return; }
            await selectSpeedTestNode(leaf, generation);
            // The adapter the results belong to. A failed read is retried
            // once (not after Stop); when both fail nothing is checked. A core
            // whose records carry no id gives nothing to tell a replacement
            // by, so its results are kept without one.
            const record = await getProxyRecord(leaf, signal).catch((err) => {
                if (token.cancelled) throw err;
                return getProxyRecord(leaf, signal);
            });
            if (token.cancelled) return;
            const id = adapterId(record);
            if (id && run.nodeId && run.nodeId !== id) {
                // A retry of a node replaced under the same name: the kept
                // rows were the old adapter's, so every service is checked again.
                for (const [key] of run.items) run.items.set(key, { id: key, state: 'queued' });
            }
            if (id) run.nodeId = id;
            ids = [...run.items.values()].filter((i) => i.state === 'queued').map((i) => i.id);
            unwatch = onSpeedTestChange(interrupt);
            let next = 0;
            const worker = async () => {
                while (next < ids.length && !stopping()) {
                    const item = /** @type {Item} */ (run.items.get(ids[next++]));
                    item.state = 'running';
                    item.startedAt = Date.now();
                    emit(leaf);
                    try {
                        const [result] = await unlockCheck(/** @type {number} */ (port), leaf, generation, [item.id], unlockGeneration);
                        if (stopping()) { item.state = 'cancelled'; continue; }
                        if (result) {
                            item.result = result;
                            item.state = 'done';
                            item.error = undefined;
                        } else {
                            item.state = 'failed';
                            item.error = 'empty';
                        }
                    } catch (err) {
                        // Stopped, or cut off by a speed test: not a failure of the service.
                        item.state = stopping() ? 'cancelled' : 'failed';
                        item.error = String(err);
                    }
                    emit(leaf);
                }
            };
            await Promise.all(Array.from({ length: Math.min(MAX_IN_FLIGHT, ids.length) }, worker));
        });
    } catch (err) {
        // Stop pressed while the node was being selected: a stopped run.
        if (token.cancelled) return finishCancelled(run, leaf);
        // Selecting the node failed: not a member of the hidden group, or the core changed.
        return fail('selection', String(err));
    } finally {
        unwatch?.();
    }
    // The late check found a speed test before any check was sent.
    if (busy) return refuseBusy();
    if (interrupted && !token.cancelled) return fail('busy');
    if (token.cancelled) return finishCancelled(run, leaf);
    // Replaced while it ran: these results belong to no current adapter.
    let after;
    let unverified = false;
    try {
        after = adapterId(await getProxyRecord(leaf, signal));
    } catch {
        if (token.cancelled) return finishCancelled(run, leaf);
        unverified = true;
    }
    if (run.nodeId && after && after !== run.nodeId) {
        if (runs.get(leaf) === run) runs.delete(leaf);
        emit(leaf);
        return;
    }
    if (run.nodeId && unverified) {
        // The adapter can no longer be confirmed: results that may be
        // another adapter's are withheld, and the run asks to be retried.
        for (const item of run.items.values()) {
            if (item.state === 'done' || item.state === 'failed' || item.state === 'running') {
                item.state = 'cancelled';
                item.result = undefined;
            }
        }
        return fail('generic', 'node identity could not be confirmed');
    }
    for (const item of run.items.values()) if (item.state === 'queued' || item.state === 'running') item.state = 'cancelled';
    run.state = token.cancelled ? 'cancelled' : 'done';
    run.finishedAt = Date.now();
    emit(leaf);
}

/**
 * @param {NodeRun} run
 * @param {string} leaf
 */
function finishCancelled(run, leaf) {
    for (const item of run.items.values()) if (item.state === 'queued' || item.state === 'running') item.state = 'cancelled';
    run.state = 'cancelled';
    run.finishedAt = Date.now();
    emit(leaf);
}

/**
 * Forget every result (core restart, reload, profile switch): the same node
 * names may now route elsewhere. A run in progress is stopped; it keeps
 * writing only to its own, now forgotten, record, and a new check of the
 * same node queues behind it instead of being dropped.
 */
export function resetUnlockResults() {
    if (isUnlockBusy()) void cancelUnlockCheck();
    runs.clear();
    emit(null);
}

/** Test hook. */
export function _resetForTests() {
    runs.clear();
    queue.length = 0;
    active = null;
    pumping = false;
    backendStop = Promise.resolve();
    listeners.clear();
}
