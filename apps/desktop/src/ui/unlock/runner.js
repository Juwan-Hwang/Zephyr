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
 * - Results live in memory for this session only, like the speed results.
 *
 * @module ui/unlock/runner
 */

import {
    unlockCheck, cancelUnlockChecks, speedTestPort, speedTestReadyGeneration, selectSpeedTestNode, SPECIAL_PROXY_NAMES,
} from '../../api.js';
import { withSpeedTestGroup, isSpeedTestRunning } from '../speed-test.js';
import { SERVICES, MAX_IN_FLIGHT } from './model.js';
import { proxyLogger as logger } from '../../utils/logger.js';


/**
 * @typedef {import('./model.js').UnlockResult} UnlockResult
 * @typedef {'queued' | 'running' | 'done' | 'failed' | 'cancelled'} ItemState
 * @typedef {{ id: string, state: ItemState, result?: UnlockResult, error?: string, startedAt?: number }} Item
 * @typedef {'queued' | 'running' | 'done' | 'cancelled' | 'error'} RunState
 * @typedef {'no_listener' | 'busy' | 'special' | 'selection' | 'generic'} RunError
 * @typedef {{ leaf: string, state: RunState, items: Map<string, Item>, startedAt?: number, finishedAt?: number, error?: RunError, errorDetail?: string }} NodeRun
 */

/** @type {Map<string, NodeRun>} */
const runs = new Map();
/** @type {string[]} */
const queue = [];
/** @type {{ leaf: string, cancelled: boolean } | null} */
let active = null;
let pumping = false;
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
    return { total, finished, failed, fraction: total ? finished / total : 0 };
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
        // A single-service retry keeps the other rows of the earlier run; with
        // no earlier run it checks just those services.
        const items = only && prev ? prev.items : newItems(only);
        if (only && prev) for (const id of only) items.set(id, { id, state: 'queued' });
        runs.set(leaf, { leaf, state: 'queued', items, startedAt: prev && only ? prev.startedAt : undefined });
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
    if (active) active.cancelled = true;
    emit(null);
    await cancelUnlockChecks();
}

async function pump() {
    if (pumping) return;
    pumping = true;
    try {
        while (queue.length) {
            const leaf = /** @type {string} */ (queue.shift());
            active = { leaf, cancelled: false };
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
 * @param {{ leaf: string, cancelled: boolean }} token
 */
async function runNode(leaf, token) {
    const run = runs.get(leaf);
    if (!run) return;
    const fail = (/** @type {RunError} */ error, /** @type {string} */ detail = '') => {
        run.state = 'error';
        run.error = error;
        run.errorDetail = detail;
        run.finishedAt = Date.now();
        for (const item of run.items.values()) if (item.state === 'queued') item.state = 'cancelled';
        emit(leaf);
    };
    if (SPECIAL_PROXY_NAMES.has(leaf.toUpperCase())) return fail('special');
    if (isSpeedTestRunning()) return fail('busy');
    run.state = 'running';
    run.startedAt ??= Date.now();
    emit(leaf);

    /** @type {number} */
    let generation;
    /** @type {number | null} */
    let port;
    try {
        generation = await speedTestReadyGeneration();
        port = await speedTestPort();
    } catch (err) {
        return fail('generic', String(err));
    }
    if (!port) return fail('no_listener');

    const ids = [...run.items.values()].filter((i) => i.state === 'queued').map((i) => i.id);
    let busy = false;
    try {
        await withSpeedTestGroup(async () => {
            if (token.cancelled) return;
            // A speed test started while the listener was looked up: its
            // precheck may be running now, outside this group turn.
            if (isSpeedTestRunning()) { busy = true; return; }
            await selectSpeedTestNode(leaf, generation);
            let next = 0;
            const worker = async () => {
                while (next < ids.length && !token.cancelled) {
                    const item = /** @type {Item} */ (run.items.get(ids[next++]));
                    item.state = 'running';
                    item.startedAt = Date.now();
                    emit(leaf);
                    try {
                        const [result] = await unlockCheck(/** @type {number} */ (port), leaf, generation, [item.id]);
                        if (token.cancelled) { item.state = 'cancelled'; continue; }
                        if (result) {
                            item.result = result;
                            item.state = 'done';
                            item.error = undefined;
                        } else {
                            item.state = 'failed';
                            item.error = 'empty';
                        }
                    } catch (err) {
                        item.state = token.cancelled ? 'cancelled' : 'failed';
                        item.error = String(err);
                    }
                    emit(leaf);
                }
            };
            await Promise.all(Array.from({ length: Math.min(MAX_IN_FLIGHT, ids.length) }, worker));
        });
    } catch (err) {
        // Selecting the node failed: not a member of the hidden group, or the core changed.
        return fail('selection', String(err));
    }
    if (busy) return fail('busy');
    for (const item of run.items.values()) if (item.state === 'queued' || item.state === 'running') item.state = 'cancelled';
    run.state = token.cancelled ? 'cancelled' : 'done';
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
    listeners.clear();
}
