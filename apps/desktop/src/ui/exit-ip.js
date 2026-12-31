// @ts-check
/**
 * The exit address ("show IP address" in Settings, off by default): what
 * sites see while the current node is in use, looked up by the backend
 * through the proxy (ip-info.com; Cloudflare's speed-test metadata, then its
 * trace, as the fallbacks).
 *
 * - Nothing is looked up while the setting is off; turning it off drops
 *   every result (resetExitIp).
 * - One lookup per node, after the node has stayed put for a moment, and
 *   again when the user asks (refreshExitIp). A failed lookup gets one
 *   automatic retry after 30 seconds while the same node is shown; no polling.
 * - Results live in this module's memory only: never saved, never logged.
 * - The request goes through the hidden speed-test listener pinned to the
 *   node, so the site sees that node's address. DIRECT and other non-proxy
 *   exits (members of the hidden group too), groups, and a profile without
 *   the listener are never looked up.
 */

import {
    lookupExitIp,
    cancelExitIpLookups,
    speedTestPort,
    speedTestGeneration,
    selectSpeedTestNode,
    SPECIAL_PROXY_NAMES,
} from '../api.js';
import { getProxyRecord } from '../kernel-client.js';
import { isRealOutboundNode } from './proxy-groups.js';
import { getSettingsCached } from './cache.js';
import { withSpeedTestGroup, isSpeedTestRunning, onSpeedTestChange } from './speed-test.js';
import { createLogger } from '../utils/logger.js';
import { Bus, Events } from './events.js';
import { appStore } from './state.js';

const logger = createLogger('ExitIp');

/** A node switch waits this long before its lookup, so quick switching asks once. */
export const EXIT_IP_SETTLE_MS = 1500;

/**
 * @typedef {{
 *   ip: string, country: string, source: string,
 *   country_name?: string, continent_name?: string, is_eu?: boolean,
 *   region?: string, region_code?: string, city?: string, district?: string,
 *   postal?: string, latitude?: number, longitude?: number, timezone?: string,
 *   asn?: number, as_name?: string, isp?: string, org?: string,
 *   connection_type?: string, user_type?: string, is_anycast?: boolean,
 *   colo?: string, colo_city?: string, warp?: string, gateway?: string,
 *   nodeId?: string,
 * }} ExitIpInfo
 */

/** @type {Map<string, Promise<ExitIpInfo | null>>} */
const lookups = new Map();
/** Last successful address in this runtime generation. @type {Map<string, ExitIpInfo>} */
const successes = new Map();
/** Refresh ownership survives removal of a failed lookup promise. @type {Map<string, symbol>} */
const refreshOwners = new Map();
/** Nodes whose lookup ran and found nothing (their null stays in `lookups`). */
/** @type {Set<string>} */
const failed = new Set();
/** Bumped by resetExitIp: a lookup started before it must not land. */
let generation = 0;
/** A lookup retired by a download or runtime change is not a failed attempt. */
export function exitIpLookupGeneration() { return generation; }
let pendingCancel = Promise.resolve();
/** @type {{ leaf: string } | null} */
let activeLookup = null;
function queueNativeCancel() {
    pendingCancel = pendingCancel.then(() => cancelExitIpLookups()).catch(() => {});
}
/** The node most recently asked about; an older one waiting to start is dropped. */
let latestLeaf = '';
let latestVisit = 0;
/** Visits whose lookup has not completed yet. @type {Map<string, { visit: number, expedite: () => void }>} */
const pendingVisits = new Map();
/** @type {Set<(leaf: string) => void>} */
const listeners = new Set();

/** @param {any} record @returns {string|null} */
function adapterId(record) {
    return typeof record?.id === 'string' && record.id.trim() ? record.id : null;
}

/** Retire one adapter's cached address when an existing proxy poll sees a replacement.
 * @param {string} leaf
 */
export function invalidateExitIpNode(leaf) {
    generation++;
    if (latestLeaf === leaf) latestVisit++;
    pendingVisits.get(leaf)?.expedite();
    pendingVisits.delete(leaf);
    lookups.delete(leaf);
    successes.delete(leaf);
    refreshOwners.delete(leaf);
    failed.delete(leaf);
    if (activeLookup?.leaf === leaf) queueNativeCancel();
}

/** @param {string} leaf @param {Promise<ExitIpInfo|null>} hit @param {boolean} immediate */
async function validateCachedExitIp(leaf, hit, immediate) {
    const gen = generation;
    const visit = latestVisit;
    const cached = successes.get(leaf);
    const settings = /** @type {any} */ (await getSettingsCached().catch(() => null));
    if (!settings?.show_exit_ip || gen !== generation || visit !== latestVisit || lookups.get(leaf) !== hit) return null;
    let record = null;
    try { if (cached?.nodeId) record = await getProxyRecord(leaf); }
    catch { return null; } // Keep the cache private until identity can be verified again.
    if (gen !== generation || visit !== latestVisit || lookups.get(leaf) !== hit) return null;
    if (cached?.nodeId && adapterId(record) === cached.nodeId) return hit;
    invalidateExitIpNode(leaf);
    return exitIpFor(leaf, { immediate });
}

/**
 * Keep only the fields the UI knows, as plain values.
 * @param {any} r
 * @returns {ExitIpInfo | null}
 */
export function normalizeExitIp(r) {
    if (!r || typeof r.ip !== 'string' || !r.ip) return null;
    /** @type {any} */
    const out = { ip: r.ip, country: String(r.country || ''), source: String(r.source || '') };
    for (const k of ['country_name', 'continent_name', 'region', 'region_code', 'city', 'district', 'postal', 'timezone', 'as_name', 'isp', 'org', 'connection_type', 'user_type', 'colo', 'colo_city', 'warp', 'gateway']) {
        if (typeof r[k] === 'string' && r[k].trim()) out[k] = r[k].trim();
    }
    for (const k of ['latitude', 'longitude', 'asn']) {
        if (typeof r[k] === 'number' && Number.isFinite(r[k])) out[k] = r[k];
    }
    for (const k of ['is_eu', 'is_anycast']) {
        if (typeof r[k] === 'boolean') out[k] = r[k];
    }
    return out;
}

/**
 * One lookup for `leaf`, through the speed-test listener pinned to that node,
 * so a rule that sends the lookup site DIRECT cannot report the user's own
 * address as the node's. Selecting the node and the request run as one step
 * of the hidden group's queue, so a download test cannot re-point it between.
 * @param {string} leaf
 * @param {() => boolean} stale true once the result is no longer wanted
 * @returns {Promise<ExitIpInfo | null>}
 */
async function lookup(leaf, stale) {
    // DIRECT is a member of the hidden group, so selecting it would succeed
    // and the lookup would leave over the user's own connection.
    if (SPECIAL_PROXY_NAMES.has(leaf.toUpperCase())) return null;
    const nativeGeneration = await speedTestGeneration();
    const pinPort = await speedTestPort();
    if (!pinPort) return null;
    // Read before claiming the shared route: an optional controller read must
    // not hold up a requested download while its response body is pending.
    const record = await getProxyRecord(leaf);
    if (typeof record?.type !== 'string' || !record.type.trim() || !isRealOutboundNode(leaf, record) || stale()) return null;
    const identity = adapterId(record);
    const info = await withSpeedTestGroup(async () => {
        if (stale()) return null;
        try {
            await selectSpeedTestNode(leaf, nativeGeneration);
        } catch {
            return null; // unknown to the core, or not a member of the hidden group
        }
        // Turned off (or the core restarted) meanwhile: send nothing.
        if (stale()) return null;
        const active = { leaf };
        activeLookup = active;
        try {
            return normalizeExitIp(await lookupExitIp(pinPort, leaf, nativeGeneration));
        } finally {
            if (activeLookup === active) activeLookup = null;
        }
    });
    if (!info || stale()) return null;
    // Identity verification does not need the pinned route; release it first
    // so a slow controller response cannot delay the next download.
    const after = await getProxyRecord(leaf);
    if (stale()) return null;
    if (identity && adapterId(after) !== identity) {
        invalidateExitIpNode(leaf);
        return null;
    }
    return identity ? { ...info, nodeId: identity } : info;
}

/**
 * The address websites see while `leaf` is in use, or null when the
 * "show IP address" setting is off or the lookup failed. One lookup per node
 * (shared by both home pages) until the setting changes or the core restarts.
 * @param {string} leaf
 * @param {{ immediate?: boolean }} [opts] skip the settle delay (the user asked)
 * @returns {Promise<ExitIpInfo | null>}
 */
export function exitIpFor(leaf, { immediate = false } = {}) {
    if (!leaf || isSpeedTestRunning() || appStore.get('currentOutboundMode') === 'direct') return Promise.resolve(null);
    if (latestLeaf !== leaf) {
        if (activeLookup && activeLookup.leaf !== leaf) {
            lookups.delete(activeLookup.leaf);
            queueNativeCancel();
        }
        latestLeaf = leaf;
        latestVisit++;
    }
    const visit = latestVisit;
    const hit = lookups.get(leaf);
    const pending = pendingVisits.get(leaf);
    if (hit !== undefined && (!pending || pending.visit === visit)) {
        if (immediate) pending?.expedite();
        return pending || !successes.has(leaf) ? hit : validateCachedExitIp(leaf, hit, immediate);
    }
    const gen = generation;
    let settingsRead = false;
    let skipDelay = immediate;
    let settleNow = () => {};
    /** @type {Promise<ExitIpInfo | null> | undefined} */
    let run;
    run = (async () => {
        const settings = /** @type {any} */ (await getSettingsCached());
        settingsRead = true;
        if (!settings?.show_exit_ip) {
            // Off: nothing to keep per node (switching around must not grow the map).
            if (lookups.get(leaf) === run) lookups.delete(leaf);
            return null;
        }
        await pendingCancel;
        if (!skipDelay) {
            await new Promise((resolve) => {
                const timer = setTimeout(resolve, EXIT_IP_SETTLE_MS);
                settleNow = () => { clearTimeout(timer); resolve(null); };
            });
            settleNow = () => {};
            if (visit !== latestVisit || gen !== generation) {
                if (lookups.get(leaf) === run) lookups.delete(leaf);
                return null;
            }
        }
        // A switch away while this waited for the hidden group: not wanted any more.
        // Replaced by "look up again" before sending: that one asks instead.
        const r = await lookup(leaf, () => gen !== generation || isSpeedTestRunning() || appStore.get('currentOutboundMode') === 'direct' || lookups.get(leaf) !== run || visit !== latestVisit);
        if (gen !== generation || isSpeedTestRunning() || appStore.get('currentOutboundMode') === 'direct' || lookups.get(leaf) !== run || visit !== latestVisit) {
            if (lookups.get(leaf) === run) lookups.delete(leaf);
            return null;
        }
        if (!r && lookups.get(leaf) === run) {
            // A current miss is kept until a retry, manual refresh or reset.
            failed.add(leaf);
        }
        if (r) successes.set(leaf, r);
        return r;
    })().catch((e) => {
        if (gen !== generation || lookups.get(leaf) !== run || visit !== latestVisit) {
            if (lookups.get(leaf) === run) lookups.delete(leaf);
            return null;
        }
        // The error text names the request, never the address.
        logger.debug('exit address lookup failed', String(e).slice(0, 120));
        if (lookups.get(leaf) === run) {
            if (settingsRead) failed.add(leaf);
            else lookups.delete(leaf);
        }
        return null;
    }).finally(() => {
        if (lookups.get(leaf) === run || !lookups.has(leaf)) pendingVisits.delete(leaf);
    });
    lookups.set(leaf, run);
    pendingVisits.set(leaf, { visit, expedite: () => { skipDelay = true; settleNow(); } });
    return run;
}

/**
 * Let the next `exitIpFor(leaf)` look again after a lookup that found
 * nothing (the one later retry). A found address is kept.
 * @param {string} leaf
 */
export function retryFailedExitIp(leaf) {
    if (!failed.delete(leaf)) return;
    lookups.delete(leaf);
}

/**
 * Look `leaf` up again now (the user's "look up again").
 * @param {string} leaf
 * @returns {Promise<ExitIpInfo | null>}
 */
export async function refreshExitIp(leaf) {
    const owner = Symbol('exit-ip-refresh');
    refreshOwners.set(leaf, owner);
    const gen = generation;
    const previous = successes.get(leaf);
    if (activeLookup?.leaf === leaf) queueNativeCancel();
    lookups.delete(leaf);
    failed.delete(leaf);
    const refreshing = exitIpFor(leaf, { immediate: true });
    const r = await refreshing;
    if (refreshOwners.get(leaf) !== owner) return null;
    let previousStillCurrent = false;
    if (!r && previous?.nodeId && gen === generation) {
        const settings = /** @type {any} */ (await getSettingsCached().catch(() => null));
        if (settings?.show_exit_ip) previousStillCurrent = adapterId(await getProxyRecord(leaf).catch(() => null)) === previous.nodeId;
    }
    if (refreshOwners.get(leaf) !== owner) return null;
    if (!r && !previousStillCurrent && gen === generation && successes.get(leaf) === previous) successes.delete(leaf);
    if (gen !== generation || lookups.get(leaf) !== refreshing) {
        if (gen === generation && previousStillCurrent && previous && successes.get(leaf) === previous && !lookups.has(leaf)) lookups.set(leaf, Promise.resolve(previous));
        return null;
    }
    // Keep the anchor and last address on a transient manual-refresh failure.
    // The null return still lets the details dialog report failure and retry.
    if (!r && previousStillCurrent && previous && successes.get(leaf) === previous) {
        failed.delete(leaf);
        lookups.set(leaf, Promise.resolve(previous));
    }
    for (const fn of listeners) {
        try { fn(leaf); } catch (e) { logger.debug('exit address listener failed', e); }
    }
    return r;
}

/**
 * Called with the node whose address was looked up again.
 * @param {(leaf: string) => void} fn
 * @returns {() => void}
 */
export function onExitIpRefreshed(fn) {
    listeners.add(fn);
    return () => { listeners.delete(fn); };
}

/** Forget every looked-up address (the setting changed, or the core restarted). */
export function resetExitIp() {
    generation++;
    latestVisit++;
    latestLeaf = '';
    pendingVisits.clear();
    lookups.clear();
    successes.clear();
    refreshOwners.clear();
    failed.clear();
    // A lookup already in the backend sends no retry or fallback request either.
    queueNativeCancel();
}

// Kept here, not on the home pages: neither may be mounted when the core
// restarts or reloads, and node names may then point at other servers.
Bus.on(Events.CORE_RESTARTED, resetExitIp);
Bus.on(Events.DIAGNOSTICS_INVALIDATED, resetExitIp);
Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => { if (data?.reloaded || data?.restoreRuntime) resetExitIp(); });
// Direct mode does not use the selected proxy. Drop both cached and pending
// addresses on a mode change, including when neither home page is mounted.
appStore.subscribe('currentOutboundMode', resetExitIp);

let downloadRunning = false;
onSpeedTestChange(() => {
    const running = isSpeedTestRunning();
    if (running && !downloadRunning) {
        // A requested speed test takes priority over optional address lookups.
        // Keep successful cached addresses, but invalidate pending work before
        // cancelling its native request. The shared route waits for settlement.
        generation++;
        latestVisit++;
        for (const leaf of pendingVisits.keys()) {
            const previous = successes.get(leaf);
            if (previous) lookups.set(leaf, Promise.resolve(previous));
            else lookups.delete(leaf);
        }
        pendingVisits.clear();
        queueNativeCancel();
    }
    downloadRunning = running;
});
