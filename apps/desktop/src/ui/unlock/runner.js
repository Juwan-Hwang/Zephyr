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
 * - A run belongs to the adapter it checked (its core id). An answer is held
 *   back until a read of the node's record made after it landed shows that
 *   adapter; only then is it shown. When a provider replaces the node under
 *   the same name, its results are dropped (reconcileUnlockResults,
 *   forgetUnlockNode), and results are kept only while the node names the
 *   adapter they were saved under.
 * - A speed test takes priority: it is watched from the start of a run, the
 *   run stops starting checks once one starts, and the checks it interrupted
 *   are not counted as failures. A run that ends early keeps the rows it
 *   confirmed; the others fall back to the earlier results of the same adapter.
 * - Results live in memory for this session only, like the speed results.
 *
 * @module ui/unlock/runner
 */

import {
    unlockCheck,
    unlockCheckGeneration,
    cancelUnlockChecks,
    speedTestPort,
    speedTestReadyGeneration,
    selectSpeedTestNode,
    SPECIAL_PROXY_NAMES,
} from '../../api.js';
import { getProxyRecord } from '../../kernel-client.js';
import { withSpeedTestGroup, isSpeedTestRunning, onSpeedTestChange } from '../speed-test.js';
import { SERVICES, MAX_IN_FLIGHT } from './model.js';
import { proxyLogger as logger } from '../../utils/logger.js';


/**
 * @typedef {import('./model.js').UnlockResult} UnlockResult
 * @typedef {'queued' | 'running' | 'done' | 'failed' | 'cancelled'} ItemState
 * @typedef {{ id: string, state: ItemState, result?: UnlockResult, error?: string, startedAt?: number }} Item
 * @typedef {'queued' | 'running' | 'done' | 'cancelled' | 'error'} RunState
 * @typedef {'no_listener' | 'busy' | 'special' | 'selection' | 'identity' | 'generic'} RunError
 * @typedef {{ leaf: string, state: RunState, items: Map<string, Item>, startedAt?: number, finishedAt?: number, checkedAt?: number, error?: RunError, errorDetail?: string, nodeId?: string, idRead?: boolean, previous?: NodeRun, forgotten?: boolean }} NodeRun
 */

/**
 * What unlock_check answers when it was stopped (`cancelled`) or the route
 * or diagnostic selection moved under it (`route_moved`, UNLOCK_ROUTE_MOVED
 * in speed_test.rs): neither is an answer of the service.
 */
const UNLOCK_STOP_ERRORS = new Set(['cancelled', 'route_moved']);

/** What speed_test_select_node answers when it gave up waiting before its PUT (speed_test.rs). */
const SELECTION_CANCELLED = 'diagnostic selection cancelled';

/** @type {Map<string, NodeRun>} */
const runs = new Map();
/**
 * The adapter each node's provider snapshots last named, with a revision
 * that moves whenever that changes: a restore that started before a
 * snapshot named another adapter must not put the old adapter's results
 * back after it (the restore's own read can predate the snapshot).
 * @type {Map<string, { rev: number, id: string | undefined }>}
 */
const observed = new Map();
/** Restores of stopped nodes still settling, by node. @type {Map<string, Promise<void>>} */
const restoring = new Map();
/** At most this many restore reads at once (Pick All can queue every node). */
const RESTORE_SLOTS = 4;
let restoreBusy = 0;
/** @type {(() => void)[]} */
const restoreWaiting = [];

/**
 * Moves on every Stop, reset and speed-test interruption that drops queued
 * nodes: a check deferred until a restore settles starts only if none came in
 * between (an interruption with nothing queued leaves it; the deferred check's
 * own speed-test watcher drops it then).
 */
let stopEpoch = 0;
/**
 * Moves on every reset: a restore queued for a slot before it is skipped,
 * since its node's results are forgotten.
 */
let resetEpoch = 0;
/**
 * Checks asked for while their node's earlier results are still being put
 * back: they start once the restore settles, and count as waiting (Stop
 * removes them) until then. @type {Map<string, { only?: string[] }>}
 */
const deferred = new Map();

/** @type {string[]} */
const queue = [];
/**
 * The running node. `abort` ends its controller reads when it is stopped;
 * `idRead` is set once it has read the adapter it checks.
 * @typedef {{ leaf: string, cancelled: boolean, idRead: boolean, abort: AbortController, retiring?: boolean }} RunToken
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

/**
 * Send the backend Stop; resolves once it has landed (or failed). A Stop the
 * IPC did not deliver is sent once more; when that fails too, the checks in
 * flight run to their end (the run still holds the diagnostic group until
 * they settle) and the next Stop tries again.
 */
function stopBackend() {
    const sent = backendStop
        .then(() => cancelUnlockChecks())
        .catch(() => cancelUnlockChecks())
        .then(() => {}, (err) => { logger.warn('unlock stop not delivered', err); });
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
    return !!active || queue.length > 0 || deferred.size > 0;
}

/** The node being checked now, if any. */
export function activeUnlockLeaf() {
    return active?.leaf ?? null;
}

/** Nodes waiting their turn, in order. */
export function queuedUnlockLeaves() {
    return [...queue, ...[...deferred.keys()].filter((leaf) => !queue.includes(leaf))];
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
 * Whether the results saved under `nodeId` (read when `idRead`) still belong
 * to the adapter `now` names. Results saved with no id read are never shown
 * for an adapter: there is nothing to tell them apart by.
 * @param {{ nodeId?: string, idRead?: boolean } | undefined} saved
 * @param {string | undefined} now
 */
function sameAdapter(saved, now) {
    return !!saved?.idRead && saved.nodeId === now;
}

/** Whether `leaf`'s run has not yet read the adapter it will check. @param {string} leaf */
function beforeAdapterRead(leaf) {
    return queue.includes(leaf) || (active?.leaf === leaf && !active.idRead);
}

/**
 * Apply a provider snapshot. Results are kept only while the snapshot names
 * the adapter they were saved under: a replaced adapter, or a record that
 * no longer carries the id they were saved with, drops them. A run that has
 * not read its adapter yet keeps its place in the queue, with nothing of the
 * old adapter's left in it to show or restore.
 *
 * A snapshot that may be older than a run's own confirmation (`cached`: a
 * collection served from the cache, or read before other awaits) drops
 * nothing by itself: for each node it shows another adapter for, the node's
 * record is read again, and that fresh read is applied instead.
 * @param {Record<string, any>} proxies
 * @param {{ cached?: boolean }} [opts]
 */
export function reconcileUnlockResults(proxies, { cached = false } = {}) {
    if (cached) {
        for (const [leaf, run] of runs) {
            if (!Object.prototype.hasOwnProperty.call(proxies, leaf)) continue;
            const now = adapterId(proxies[leaf]);
            const differs = observed.get(leaf)?.id !== now
                || (run.idRead && run.nodeId !== now)
                || (!!run.previous && !sameAdapter(run.previous, now));
            if (differs) void recheckAdapter(leaf);
        }
        return;
    }
    let changed = false;
    for (const [leaf, run] of runs) {
        if (!Object.prototype.hasOwnProperty.call(proxies, leaf)) continue;
        const now = adapterId(proxies[leaf]);
        const seen = observed.get(leaf);
        if (!seen || seen.id !== now) observed.set(leaf, { rev: (seen?.rev ?? 0) + 1, id: now });
        if (run.previous && !sameAdapter(run.previous, now)) run.previous = undefined;
        if (!run.idRead || run.nodeId === now) continue;
        if (beforeAdapterRead(leaf)) {
            clearKeptRows(run);
            changed = true;
            continue;
        }
        changed = forgetUnlockNode(leaf, false) || changed;
    }
    if (changed) emit(null);
}

/**
 * Nodes whose record is being read again for a cached snapshot; `again` is
 * set when another cached snapshot asked meanwhile, and `done` settles once
 * the read and every read it chained are applied or dropped.
 * @type {Map<string, { again: boolean, done?: Promise<void> }>}
 */
const rechecking = new Map();

/**
 * Read `leaf`'s record now and apply it as a fresh snapshot (a failed read
 * changes nothing). The read is bound to the run and the adapter
 * observation it started under: if another run took the node's place, the
 * run confirmed its adapter again, or a fresh snapshot was applied
 * meanwhile, the answer is stale and dropped (that newer work already
 * settled the node). A snapshot that asked during the read gets a read of
 * its own after it.
 * @param {string} leaf
 * @returns {Promise<void>} settles once this read (and any it chained) is applied or dropped
 */
function recheckAdapter(leaf) {
    const busy = rechecking.get(leaf);
    // A caller that joins a read already out waits for it and for the read
    // it now chains, not just for its own request to be noted.
    if (busy) { busy.again = true; return busy.done ?? Promise.resolve(); }
    /** @type {{ again: boolean, done?: Promise<void> }} */
    const job = { again: false };
    rechecking.set(leaf, job);
    const run = runs.get(leaf);
    const stamp = { run, nodeId: run?.nodeId, idRead: run?.idRead, rev: observed.get(leaf)?.rev };
    job.done = readAdapter(leaf).then((now) => {
        if (rechecking.get(leaf) !== job) return undefined;
        rechecking.delete(leaf);
        const cur = runs.get(leaf);
        const sameRun = cur === stamp.run;
        const current = sameRun && cur?.nodeId === stamp.nodeId
            && cur?.idRead === stamp.idRead && observed.get(leaf)?.rev === stamp.rev;
        if (now.ok && current) reconcileUnlockResults({ [leaf]: { id: now.id } });
        // A restore may have written the run's identity fields while this
        // read was out: the stamp is unusable, but the read still saw the
        // node. Read once more under the new state instead of dropping a
        // confirmed replacement.
        else if (now.ok && sameRun) job.again = true;
        return job.again ? recheckAdapter(leaf) : undefined;
    });
    return job.done;
}

/** Records re-read at once by revalidateUnlockNodes. */
const REVALIDATE_SLOTS = 3;

/**
 * Re-read the records of the given nodes that hold a run (a few at a time),
 * each bound to its run as recheckAdapter binds it: an answer that a newer
 * run or confirmation overtook is dropped, and a confirmed replacement
 * withdraws that node's results. A failed read changes nothing.
 * @param {string[]} leaves
 * @returns {Promise<void>}
 */
export async function revalidateUnlockNodes(leaves) {
    const todo = [...new Set(leaves)].filter((leaf) => runs.has(leaf));
    let next = 0;
    const worker = async () => {
        while (next < todo.length) await recheckAdapter(todo[next++]);
    };
    await Promise.all(Array.from({ length: Math.min(REVALIDATE_SLOTS, todo.length) }, worker));
}

/**
 * A waiting run's copied rows belong to another adapter: every service is
 * checked again, and nothing of the earlier run is shown meanwhile.
 * @param {NodeRun} run
 */
function clearKeptRows(run) {
    for (const [key] of run.items) run.items.set(key, { id: key, state: 'queued' });
    run.nodeId = undefined;
    run.idRead = false;
    run.startedAt = undefined;
    run.checkedAt = undefined;
}

/**
 * Forget one node's results (its adapter was replaced). A run in progress for
 * it is stopped.
 * @param {string} leaf
 * @param {boolean} [notify]
 * @returns {boolean} whether there was anything to forget
 */
export function forgetUnlockNode(leaf, notify = true) {
    // A check waiting for the old adapter's results to be put back is for
    // that adapter: it is dropped with them.
    const pending = deferred.delete(leaf);
    if (!runs.has(leaf)) {
        if (pending && notify) emit(leaf);
        return pending;
    }
    const i = queue.indexOf(leaf);
    if (i >= 0) queue.splice(i, 1);
    if (active?.leaf === leaf) {
        active.cancelled = true;
        active.abort.abort();
        void stopBackend();
    }
    // Its results are gone: a run still settling makes no restore read.
    const run = runs.get(leaf);
    if (run) run.forgotten = true;
    runs.delete(leaf);
    // A check for the replacement does not wait on the old adapter's restore.
    restoring.delete(leaf);
    if (notify) emit(leaf);
    return true;
}

/** @param {string[] | null | undefined} only */
function newItems(only) {
    const ids = only && only.length ? only : SERVICES.map((s) => s.id);
    return new Map(ids.map((id) => [id, /** @type {Item} */ ({ id, state: 'queued' })]));
}

/** @param {Item} item */
function settled(item) {
    return item.state === 'done' || item.state === 'failed';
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
        if (!leaf) continue;
        if (queue.includes(leaf)) {
            // A retry for a node still waiting joins its queued run: the
            // services it names are checked with the ones already queued. A
            // whole-node check names every service, so a queued retry of a
            // few becomes a check of the whole node.
            const waiting = runs.get(leaf);
            let joined = false;
            if (waiting) {
                for (const id of only ?? SERVICES.map((s) => s.id)) {
                    if (waiting.items.get(id)?.state === 'queued') continue;
                    waiting.items.set(id, { id, state: 'queued' });
                    joined = true;
                }
            }
            if (joined) emit(leaf);
            continue;
        }
        // A run whose node was replaced under it is only draining: its
        // results are already gone, so a new check queues behind it.
        if (active?.leaf === leaf && !active.cancelled && !active.retiring) continue;
        // A stopped node whose earlier results are still being put back:
        // the new check starts from them once the restore has settled.
        if (restoring.has(leaf)) {
            // A speed test already running turns the check away now, as it
            // would a check started with no restore to wait for.
            if (isSpeedTestRunning()) {
                emit(leaf);
                continue;
            }
            // A further retry while one already waits joins it: the services
            // both name are checked together (a whole-node check covers all).
            const pending = deferred.get(leaf);
            if (pending) {
                pending.only = pending.only && only ? [...new Set([...pending.only, ...only])] : undefined;
                emit(leaf);
                continue;
            }
            // It waits as a pending check (the page offers Stop); a Stop, an
            // interruption or a reset before then cancels it.
            const epoch = stopEpoch;
            /** @type {{ only?: string[] }} */
            const entry = { only };
            deferred.set(leaf, entry);
            emit(leaf);
            // A speed test starting meanwhile turns the pending check away,
            // as it does a queued one, even with no run of its own watching.
            const unwatch = onSpeedTestChange(() => {
                if (!isSpeedTestRunning() || deferred.get(leaf) !== entry) return;
                deferred.delete(leaf);
                emit(leaf);
            });
            void restoring.get(leaf)?.then(() => {
                unwatch();
                if (deferred.get(leaf) !== entry) return;
                deferred.delete(leaf);
                if (epoch === stopEpoch) startUnlockCheck([leaf], { only: entry.only });
                else emit(leaf);
            });
            continue;
        }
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
            // When the node as a whole was last checked: a single-service
            // retry does not make the kept rows look fresh.
            checkedAt: keep ? prev.checkedAt : undefined,
            nodeId: keep ? prev.nodeId : undefined,
            idRead: keep ? prev.idRead : false,
            // Put back when the run ends without new answers of its own
            // (stopped, turned away by a speed test, setup failed), but only
            // while the node is still the adapter they were saved under.
            previous: prev && earlierRun(prev),
        });
        queue.push(leaf);
        emit(leaf);
    }
    void pump();
}

/**
 * The copy of `prev` a new run may put back. A run still in flight (a
 * stopped one draining) is taken as it would stand once stopped: its
 * settled rows and a stopped state, never a running one that no pump would
 * finish.
 * @param {NodeRun} prev
 * @returns {NodeRun}
 */
function earlierRun(prev) {
    if (prev.state !== 'running' && prev.state !== 'queued') return { ...prev, previous: undefined };
    return {
        ...prev,
        previous: undefined,
        state: 'cancelled',
        error: undefined,
        errorDetail: undefined,
        finishedAt: Date.now(),
        items: new Map([...prev.items].map(([k, v]) => [k, settled(v) ? { ...v } : { id: k, state: 'cancelled' }])),
    };
}

/**
 * Check one service of `leaf` again (keeps the node's other results).
 * @param {string} leaf
 * @param {string} id
 */
export function retryService(leaf, id) {
    startUnlockCheck([leaf], { only: [id] });
}

/**
 * Read the adapter `leaf` names now. Resolves to `{ ok: false }` when the
 * record cannot be read.
 * @param {string} leaf
 * @param {AbortSignal} [signal]
 * @returns {Promise<{ ok: boolean, id?: string }>}
 */
async function readAdapter(leaf, signal) {
    try {
        return { ok: true, id: adapterId(await getProxyRecord(leaf, signal ?? timeoutSignal())) };
    } catch {
        return { ok: false };
    }
}

/** A read that cannot hold the queue up forever. */
function timeoutSignal() {
    return typeof AbortSignal.timeout === 'function' ? AbortSignal.timeout(RESTORE_READ_MS) : undefined;
}
const RESTORE_READ_MS = 10_000;

/**
 * Aborted by a reset: a read that restores the old runtime's results stops
 * then, so a check queued after the reset does not wait for it.
 */
let resetAbort = new AbortController();

/**
 * A signal aborted when either of the two is: AbortSignal.any where the
 * runtime has it (WebKit before 17.4 has only AbortSignal.timeout), else a
 * controller both abort.
 * @param {AbortSignal} a
 * @param {AbortSignal} b
 * @returns {AbortSignal}
 */
function eitherSignal(a, b) {
    if (typeof AbortSignal.any === 'function') return AbortSignal.any([a, b]);
    const linked = new AbortController();
    const first = a.aborted ? a : b.aborted ? b : null;
    if (first) {
        linked.abort(first.reason);
        return linked.signal;
    }
    /** @param {AbortSignal} from */
    const follow = (from) => from.addEventListener('abort', () => linked.abort(from.reason), { once: true, signal: linked.signal });
    follow(a);
    follow(b);
    return linked.signal;
}

/** A restore read: bounded in time, and stopped by a reset (not by Stop). */
function restoreSignal() {
    const timeout = timeoutSignal();
    return timeout ? eitherSignal(resetAbort.signal, timeout) : resetAbort.signal;
}

/**
 * `signal`, also aborted after RESTORE_READ_MS where the runtime has
 * AbortSignal.timeout.
 * @param {AbortSignal} signal
 * @returns {AbortSignal}
 */
function boundedSignal(signal) {
    const timeout = timeoutSignal();
    return timeout ? eitherSignal(signal, timeout) : signal;
}

/**
 * End a run that has no complete answer of its own. Rows it confirmed stay
 * while the node is still the adapter they were confirmed on; a read that
 * shows another adapter drops the whole run, as the confirming read does.
 * Every other row falls back to the earlier result only when the node is
 * still the adapter that result was saved under, and is otherwise cleared.
 * A read that fails confirms neither, so every row is cleared.
 * @param {NodeRun} run
 * @param {NodeRun | undefined} previous
 * @param {Set<string>} fresh rows this run confirmed
 * @param {number} [rev] the snapshot revision when `previous` was taken off
 *   the run (from then on, snapshots could no longer retire it)
 * @returns {Promise<'whole' | 'partial' | 'replaced'>} the earlier run put
 *   back whole, this run's rows kept with fallbacks, or the run dropped
 */
async function fallBack(run, previous, fresh, rev = observed.get(run.leaf)?.rev ?? 0) {
    const hasPrevious = !!previous && [...previous.items.values()].some(settled);
    // Read now: the adapter may have been replaced since this run last
    // looked, and an earlier read would restore (or keep) another adapter's
    // results.
    const now = hasPrevious || fresh.size > 0 ? await readAdapter(run.leaf, restoreSignal()) : { ok: false };
    // A snapshot that named another adapter while the read was out wins
    // over the read: the earlier results are not put back.
    const seen = observed.get(run.leaf);
    const supersededPrevious = !!seen && seen.rev !== rev && !sameAdapter(previous, seen.id);
    if (fresh.size > 0 && now.ok && !sameAdapter(run, now.id)) return 'replaced';
    // A read that could not establish the adapter vouches for nothing: this
    // run's rows are withheld as the post-answer check withholds an
    // unreadable record, and no earlier result is put back either.
    if (!now.ok) fresh = new Set();
    const keepPrevious = hasPrevious && now.ok && sameAdapter(previous, now.id) && !supersededPrevious;
    if (keepPrevious && previous && fresh.size === 0) {
        // Nothing new: the earlier run as it was.
        run.items = new Map([...previous.items].map(([k, v]) => [k, { ...v }]));
        run.startedAt = previous.startedAt;
        run.checkedAt = previous.checkedAt;
        run.nodeId = previous.nodeId;
        run.idRead = previous.idRead;
        return 'whole';
    }
    for (const key of run.items.keys()) {
        if (fresh.has(key)) continue;
        const old = keepPrevious ? previous?.items.get(key) : undefined;
        run.items.set(key, old && settled(old) ? { ...old } : { id: key, state: 'cancelled' });
    }
    // The node as a whole was not checked by this run.
    run.checkedAt = keepPrevious ? previous?.checkedAt : undefined;
    return 'partial';
}

/**
 * Drop every queued node. One never reached keeps its earlier results while
 * it is still the adapter they were saved under (unless `restore` is off,
 * for results about to be forgotten anyway).
 * @param {RunState} state
 * @param {RunError} [error]
 * @param {boolean} [restore]
 * @returns {Promise<void>[]} the restores under way
 */
function dropQueued(state, error, restore = true) {
    stopEpoch++;
    deferred.clear();
    const resetAt = resetEpoch;
    /** @type {Promise<void>[]} */
    const started = [];
    for (const leaf of queue.splice(0)) {
        const run = runs.get(leaf);
        if (!run) continue;
        const previous = run.previous;
        run.previous = undefined;
        run.state = state;
        run.error = error;
        run.finishedAt = Date.now();
        // Nothing is shown while the adapter is confirmed.
        for (const [key] of run.items) run.items.set(key, { id: key, state: 'cancelled' });
        if (!restore) continue;
        const rev = observed.get(leaf)?.rev ?? 0;
        // A reset, or the node being forgotten, while this waits for a slot:
        // no read.
        const done = restoreSlot(() => (resetAt === resetEpoch && runs.get(leaf) === run ? fallBack(run, previous, new Set(), rev) : Promise.resolve(undefined))).then((whole) => {
            if (runs.get(leaf) !== run) return;
            if (whole === 'whole' && previous) {
                run.state = previous.state;
                run.error = previous.error;
                run.errorDetail = previous.errorDetail;
                run.finishedAt = previous.finishedAt;
            }
            emit(leaf);
        }, (err) => { logger.warn('unlock restore failed', err); }).finally(() => {
            if (restoring.get(leaf) === done) restoring.delete(leaf);
        });
        restoring.set(leaf, done);
        started.push(done);
    }
    return started;
}

/** Whether a restore read may start now. @returns {boolean} */
function restoreSlotFree() {
    return restoreBusy < RESTORE_SLOTS;
}

/**
 * Run `task` once one of the restore slots is free.
 * @template T
 * @param {() => Promise<T>} task
 * @returns {Promise<T>}
 */
async function restoreSlot(task) {
    // A released slot wakes one waiter, but another caller can take that
    // slot before the waiter runs: wait again until one is really free.
    while (!restoreSlotFree()) await new Promise((resolve) => { restoreWaiting.push(() => resolve(undefined)); });
    restoreBusy++;
    try {
        return await task();
    } finally {
        restoreBusy--;
        restoreWaiting.shift()?.();
    }
}

/**
 * Stop the running node and drop the queue. A queued node that was never
 * reached keeps its earlier results while it is still the adapter they were
 * saved under.
 * @param {{ restore?: boolean }} [opts] `restore: false` when every result
 *   is about to be forgotten (reset), so no restore read is started
 */
export async function cancelUnlockCheck({ restore = true } = {}) {
    const restores = dropQueued('cancelled', undefined, restore);
    if (active) {
        active.cancelled = true;
        active.abort.abort();
    }
    emit(null);
    await Promise.all([stopBackend(), ...restores]);
}

async function pump() {
    if (pumping) return;
    pumping = true;
    try {
        while (queue.length) {
            const leaf = /** @type {string} */ (queue.shift());
            active = { leaf, cancelled: false, idRead: false, abort: new AbortController() };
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
 * Run one node.
 *
 * Every answer is held back until a read of the node's record, made after
 * the answer landed, shows the adapter the run started on: only then is it
 * shown. A read that shows another adapter (or a record that gained or lost
 * its id) drops the run at once, rows already shown included; a read that
 * fails withholds the answers it was confirming. On a core that gives no
 * ids, records without one match each other: a same-name replacement cannot
 * be told apart there. A run that ends early keeps
 * its confirmed rows while the node is still their adapter (another adapter
 * drops the run), and the rest fall back to the earlier results only
 * while the node is the adapter those were saved under.
 *
 * @param {string} leaf
 * @param {RunToken} token
 */
async function runNode(leaf, token) {
    const run = runs.get(leaf);
    if (!run) return;
    const resetAt = resetEpoch;
    const previous = run.previous;
    delete run.previous;
    // From here snapshots cannot retire `previous` on the run: one that
    // names another adapter after this keeps it from being put back.
    const previousRev = observed.get(leaf)?.rev ?? 0;
    /** Rows this run confirmed. */
    const fresh = new Set();
    /**
     * End early: confirmed rows stay, the rest fall back.
     * @param {RunState} state @param {RunError} [error] @param {string} [detail]
     */
    const end = async (state, error, detail = '') => {
        // A replacement run owns the node now: its record is not this run's
        // to restore (the read would delay the new check). A node whose
        // record is gone (a normal Stop, a reset) still restores: the epoch
        // check in `dropQueued` covers a reset, and a Stop has no successor.
        const current = runs.get(leaf);
        if (current && current !== run) {
            emit(leaf);
            return;
        }
        // A reset or a forgotten node has nothing left to put back.
        if (!current && (run.forgotten || resetAt !== resetEpoch)) {
            emit(leaf);
            return;
        }
        // Only rows that carry a service's answer count as new: an IPC
        // failure is no answer, and a Stop puts the earlier verdict back.
        const answered = new Set([...fresh].filter((key) => run.items.get(key)?.state === 'done'));
        if ((await fallBack(run, previous, answered, previousRev)) === 'replaced') {
            // Another adapter under the name: none of this run is its.
            if (runs.get(leaf) === run) runs.delete(leaf);
            emit(leaf);
            return;
        }
        run.state = state;
        run.error = error;
        run.errorDetail = error ? detail : undefined;
        run.finishedAt = Date.now();
        emit(leaf);
    };
    if (SPECIAL_PROXY_NAMES.has(leaf.toUpperCase())) return end('error', 'special');

    // A speed test is watched from the start, so one that begins at any
    // point (setup, selecting the node, the adapter read, the checks) is
    // seen; before any check is sent it simply turns the run away.
    let interrupted = false;
    let sent = 0;
    /** Whether the diagnostic selection for this run is under way. */
    let selecting = false;
    let replaced = false;
    // The route or the diagnostic selection moved under the run (a reload,
    // even one the core rejected): the services left are not asked.
    let routeMoved = false;
    const reading = new AbortController();
    const stopRead = () => reading.abort();
    token.abort.signal.addEventListener('abort', stopRead, { once: true });
    const interrupt = () => {
        if (interrupted || !isSpeedTestRunning()) return;
        interrupted = true;
        stopRead();
        // A selection still waiting for the config lock is stopped before
        // its PUT, even when no service check has been sent yet. A token
        // already cancelled has sent its Stop: no second one.
        if (!token.cancelled && (sent || selecting)) void stopBackend();
        // The speed test turns the whole comparison away, not only this
        // node: the nodes still waiting are not started after it (they keep
        // their earlier results while still the same adapter). A check
        // started after this is a new comparison.
        if (queue.length) {
            void Promise.all(dropQueued('error', 'busy'));
            emit(null);
        }
    };
    const unwatch = onSpeedTestChange(interrupt);
    const stopping = () => {
        interrupt();
        return token.cancelled || interrupted || replaced || routeMoved;
    };
    try {
        interrupt();
        if (token.cancelled) return await end('cancelled');
        if (interrupted) return await end('error', 'busy');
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
            // A Stop (or a speed test) during one setup read ends the run
            // before the next read is sent, not after all of them.
            if (token.cancelled || interrupted) throw new Error('stopped');
            generation = await speedTestReadyGeneration();
            if (token.cancelled || interrupted) throw new Error('stopped');
            port = await speedTestPort();
        } catch (err) {
            // Stop pressed while the setup calls were pending: a stopped run.
            if (token.cancelled) return await end('cancelled');
            if (interrupted) return await end('error', 'busy');
            return await end('error', 'generic', String(err));
        }
        if (token.cancelled) return await end('cancelled');
        if (interrupted) return await end('error', 'busy');
        if (!port) return await end('error', 'no_listener');
        // Without it, a Stop pressed before a check reaches the backend is lost.
        if (unlockGeneration == null) return await end('error', 'generic', 'unlock generation unavailable');

        /** Whether this run checks every service of the node (not a retry of some). */
        let checksWholeNode = false;
        /** @type {string | undefined} */
        let startId;
        /** Answers waiting for their adapter to be confirmed. @type {{ item: Item, answer: Partial<Item> }[]} */
        const unconfirmed = [];
        let unverifiable = false;
        /** Rows whose answers were withheld for an unreadable record. */
        const withheld = new Set();
        /** Whether a read after the unreadable one confirmed the adapter again. */
        let reconfirmed = false;
        /** @type {Promise<void> | null} */
        let verifying = null;
        const verify = async () => {
            while (unconfirmed.length && !token.cancelled && !replaced && !interrupted) {
                const batch = unconfirmed.splice(0);
                // Read after these answers landed, retried once. A Stop or a
                // speed test cuts the read short, and a read that never
                // settles gives up after RESTORE_READ_MS, so the diagnostic
                // group is not held past either.
                let now = await readAdapter(leaf, boundedSignal(reading.signal));
                if (!now.ok && !token.cancelled && !interrupted) now = await readAdapter(leaf, boundedSignal(reading.signal));
                if (token.cancelled) { unconfirmed.unshift(...batch); return; }
                if (now.ok && now.id === startId) {
                    // The same adapter (on a core that gives no ids, the
                    // same record with none: same-name replacements cannot
                    // be told apart there, and the answers stand).
                    for (const { item, answer } of batch) {
                        Object.assign(item, answer);
                        fresh.add(item.id);
                    }
                    if (unverifiable) reconfirmed = true;
                    emit(leaf);
                } else if (now.ok) {
                    // Another adapter under the same name, or a record that
                    // gained or lost its id: nothing of this run is its, the
                    // rows it already showed included. They go now, not
                    // when the other checks have drained; the run keeps the
                    // diagnostic group until then.
                    replaced = true;
                    token.retiring = true;
                    if (runs.get(leaf) === run) {
                        runs.delete(leaf);
                        emit(leaf);
                    }
                    if (sent) void stopBackend();
                } else {
                    // The record could not be read: these answers are withheld.
                    unverifiable = true;
                    reconfirmed = false;
                    for (const { item } of batch) withheld.add(item.id);
                }
            }
        };
        /** Wait for every confirmation queued so far, including ones queued while waiting. */
        const drainVerify = async () => {
            const pending = verifying;
            if (pending === null) return;
            await pending;
            await drainVerify();
        };
        const confirmLater = () => {
            verifying ??= verify().finally(() => {
                verifying = null;
                if (unconfirmed.length && !token.cancelled && !replaced && !interrupted) confirmLater();
            });
        };

        /** Whether this run's turn in the group has begun. */
        let owned = false;
        /** The node was selected but its adapter could not be read (twice). */
        let identityFailed = false;
        try {
            const group = withSpeedTestGroup(async () => {
                owned = true;
                // A speed test whose precheck runs outside this group turn.
                if (stopping()) return;
                // A Stop pressed while the selection waits for the config
                // lock stops it before its PUT (unlock generation).
                selecting = true;
                try {
                    await selectSpeedTestNode(leaf, generation, null, unlockGeneration);
                } finally {
                    selecting = false;
                }
                if (stopping()) return;
                // The adapter the answers must belong to. A failed read is
                // retried once (not after Stop or a speed test); when both
                // fail nothing is checked.
                const record = await getProxyRecord(leaf, reading.signal).catch((err) => {
                    if (stopping()) throw err;
                    return getProxyRecord(leaf, reading.signal);
                }).catch((err) => {
                    if (stopping()) return null;
                    identityFailed = true;
                    throw err;
                });
                if (stopping()) return;
                startId = adapterId(record);
                // Rows kept from the earlier run stay only when they were
                // saved under this adapter; otherwise every service is
                // checked. A run with no adapter-bound rows (stopped before
                // the node was reached) has nothing to invalidate: a retry of
                // one service there checks just that service.
                const bound = run.idRead || [...run.items.values()].some(settled);
                if (bound && !sameAdapter(run, startId)) {
                    const resetTimes = [...run.items.values()].some((i) => i.state !== 'queued');
                    for (const [key] of run.items) run.items.set(key, { id: key, state: 'queued' });
                    if (resetTimes) { run.startedAt = Date.now(); run.checkedAt = undefined; }
                }
                run.nodeId = startId;
                run.idRead = true;
                token.idRead = true;
                const ids = [...run.items.values()].filter((i) => i.state === 'queued').map((i) => i.id);
                // A whole-node check asks every service in the catalogue; a
                // run created for a few services is not one, however few
                // rows it has.
                checksWholeNode = SERVICES.every((svc) => ids.includes(svc.id));
                let next = 0;
                const worker = async () => {
                    while (next < ids.length && !stopping()) {
                        const item = /** @type {Item} */ (run.items.get(ids[next++]));
                        item.state = 'running';
                        item.startedAt = Date.now();
                        sent++;
                        emit(leaf);
                        /** @type {Partial<Item> | null} */
                        let answer;
                        try {
                            const [result] = await unlockCheck(/** @type {number} */ (port), leaf, generation, [item.id], unlockGeneration);
                            answer = result
                                ? { state: 'done', result, error: undefined }
                                : { state: 'failed', result: undefined, error: 'empty' };
                        } catch (err) {
                            // The IPC rejects with the backend's string; an Error carries it as its message.
                            if (UNLOCK_STOP_ERRORS.has(err instanceof Error ? err.message : String(err))) routeMoved = true;
                            answer = { state: 'failed', result: undefined, error: String(err) };
                        }
                        // Stopped, cut off by a speed test, or the route moved:
                        // not an answer of the service.
                        if (stopping()) { item.state = 'cancelled'; emit(leaf); continue; }
                        unconfirmed.push({ item, answer });
                        confirmLater();
                    }
                };
                await Promise.all(Array.from({ length: Math.min(MAX_IN_FLIGHT, ids.length) }, worker));
            });
            // Stop or a speed test settles a run still waiting for its turn
            // (another operation holds the group): its callback does nothing
            // when the turn comes. Once the turn has begun, the run waits for
            // what it sent to settle before giving the group back. `reading`
            // is aborted by both.
            await new Promise((resolve, reject) => {
                group.then(resolve, reject);
                const leave = () => {
                    if (owned) return;
                    group.catch(() => {});
                    resolve(undefined);
                };
                if (reading.signal.aborted) leave();
                else reading.signal.addEventListener('abort', leave, { once: true });
            });
        } catch (err) {
            if (token.cancelled) return await end('cancelled');
            if (interrupted) return await end('error', 'busy');
            // The node was selected, but which adapter it names could not be
            // read: nothing was checked, and the selection itself worked.
            if (identityFailed) return await end('error', 'identity', String(err));
            // The selection gave up before its PUT because the diagnostics
            // were being rebuilt under it (a reload, even one the core then
            // rejected): the route moved, as a `route_moved` check answer
            // says, so the run stops rather than failing.
            if ((err instanceof Error ? err.message : String(err)) === SELECTION_CANCELLED) return await end('cancelled');
            // Selecting the node failed: not a member of the hidden group, or the core changed.
            return await end('error', 'selection', String(err));
        }
        await drainVerify();

        if (replaced) {
            if (runs.get(leaf) === run) runs.delete(leaf);
            emit(leaf);
            return;
        }
        if (token.cancelled) return await end('cancelled');
        if (interrupted) return await end('error', 'busy');
        if (routeMoved) return await end('cancelled');
        if (unverifiable) {
            // Answers whose adapter could not be confirmed are not shown.
            // Earlier rows this run did not redo (a retry of failed ones)
            // stay only when a later read confirmed the same adapter.
            for (const [key, item] of run.items) {
                if (fresh.has(key)) continue;
                const keep = reconfirmed && !withheld.has(key) && settled(item);
                if (!keep) run.items.set(key, { id: key, state: 'cancelled' });
            }
            run.state = 'error';
            run.error = 'identity';
            run.errorDetail = 'node identity could not be confirmed';
            run.finishedAt = Date.now();
            emit(leaf);
            return;
        }
        for (const item of run.items.values()) if (item.state === 'queued' || item.state === 'running') item.state = 'cancelled';
        run.state = 'done';
        run.finishedAt = Date.now();
        // Only a check of the whole node dates the node; a retry of some
        // services keeps the earlier whole-node time (or none). A run in
        // which no service answered (every request failed) checked nothing.
        if (checksWholeNode && [...run.items.values()].some((i) => i.state === 'done')) run.checkedAt = run.finishedAt;
        emit(leaf);
    } finally {
        unwatch();
        token.abort.signal.removeEventListener('abort', stopRead);
    }
}

/**
 * Forget every result (core restart, reload, profile switch): the same node
 * names may now route elsewhere. A run in progress is stopped; it keeps
 * writing only to its own, now forgotten, record, and a new check of the
 * same node queues behind it instead of being dropped.
 */
export function resetUnlockResults() {
    // Nothing is restored: every result is forgotten right after. Restores
    // still settling belong to the old runtime: a new check does not wait
    // for them, and one still waiting for a slot is skipped.
    stopEpoch++;
    resetEpoch++;
    resetAbort.abort();
    resetAbort = new AbortController();
    deferred.clear();
    if (isUnlockBusy()) void cancelUnlockCheck({ restore: false });
    restoring.clear();
    runs.clear();
    emit(null);
}

/** Test hook. */
export function _resetForTests() {
    runs.clear();
    observed.clear();
    rechecking.clear();
    restoring.clear();
    stopEpoch = 0;
    resetEpoch = 0;
    deferred.clear();
    restoreBusy = 0;
    restoreWaiting.length = 0;
    queue.length = 0;
    active = null;
    pumping = false;
    backendStop = Promise.resolve();
    listeners.clear();
}
