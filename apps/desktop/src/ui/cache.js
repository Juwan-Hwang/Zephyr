// @ts-check
/**
 * Unified cache system for all API data.
 * Provides LRU-evicted, TTL-based caching with stale-while-revalidate,
 * coordinated invalidation across API cache and tray menu cache,
 * and in-flight request deduplication.
 */

import { invoke } from '../api.js';
import { getConfig, getProxies } from '../kernel-client.js';
import { COMMANDS } from '@zephyr/shared';

// --- API Cache (LRU + Stale-While-Revalidate) ---

const MAX_CACHE_ENTRIES = 50; // LRU eviction threshold
const CACHE_TTL = 2000;       // 2 seconds fresh TTL
const SWR_WINDOW = 5000;      // 5 seconds stale-while-revalidate window

/** @type {Map<string, {data: any, time: number}>} */
const apiCache = new Map([
    ['config',   { data: null, time: 0 }],
    ['proxies',  { data: null, time: 0 }],
    ['settings', { data: null, time: 0 }],
    ['configs',  { data: null, time: 0 }],
]);

/** @type {string[]} Access-order tracking: most recent at end. */
const _lruKeys = ['config', 'proxies', 'settings', 'configs'];

// --- In-flight request deduplication ---

/** @type {Map<string, Promise<any>>} Tracks in-flight requests by cache key. */
const inFlight = new Map();

/** @type {Set<string>} Tracks keys currently refreshing in background (SWR). */
const _bgRefreshing = new Set();
/** @type {Map<string, symbol>} The running background refresh of each key. */
const _bgRefreshTokens = new Map();

/**
 * Forget in-flight reads, so the next read fetches afresh. Only the
 * invalidated key's: another key's read is still current, and dropping it
 * would let it race a second read of the same key and land after it.
 * @param {string} [key] omitted: every key
 */
function clearInFlight(key) {
    if (key !== undefined) {
        inFlight.delete(key);
        // Its background refresh was dropped with the entry the caller
        // replaced: the next stale hit starts a new one rather than serving
        // the old answer until the dropped one settles.
        _bgRefreshing.delete(key);
        _bgRefreshTokens.delete(key);
        return;
    }
    // Every key: a read still in flight may answer from before the write,
    // so its entry is replaced (keeping what it holds) and that read fails
    // the identity guard instead of overwriting a newer read's answer.
    for (const k of new Set([...inFlight.keys(), ..._bgRefreshing])) {
        const e = apiCache.get(k);
        // A key with no entry (a failed background refresh dropped it) gets
        // a fresh one, so a read that captured the missing entry fails the
        // guard as well.
        if (e) apiCache.set(k, { ...e });
        else _ensureEntry(k);
    }
    inFlight.clear();
    // A background refresh dropped above no longer counts as running: the
    // next stale hit starts a new one instead of serving the old answer
    // until the dropped one settles.
    _bgRefreshing.clear();
}

// --- LRU helpers ---

/**
 * Move a key to the end of LRU order (most recently used).
 * @param {string} key
 */
function _lruTouch(key) {
    const idx = _lruKeys.indexOf(key);
    if (idx !== -1) _lruKeys.splice(idx, 1);
    _lruKeys.push(key);
}

/**
 * Evict least recently used entries if over capacity.
 */
function _lruEvict() {
    while (_lruKeys.length > MAX_CACHE_ENTRIES) {
        const oldest = /** @type {string} */ (_lruKeys.shift());
        apiCache.delete(oldest);
    }
}

/**
 * Ensure a cache entry exists for the given key.
 * @param {string} key
 */
function _ensureEntry(key) {
    if (!apiCache.has(key)) {
        apiCache.set(key, { data: null, time: 0 });
        _lruKeys.push(key);
    }
}

// --- Stale-While-Revalidate ---

/**
 * Fire a background refresh without blocking the caller.
 * Updates cache silently on success; never throws.
 * Skipped if a foreground or background request is already in-flight.
 *
 * @param {string} key
 * @param {() => Promise<any>} fetcher
 */
function _backgroundRefresh(key, fetcher) {
    if (_bgRefreshing.has(key) || inFlight.has(key)) return;
    _bgRefreshing.add(key);
    const token = Symbol(key);
    _bgRefreshTokens.set(key, token);

    // Identity Guard: snapshot current entry reference for later comparison
    const entrySnapshot = apiCache.get(key);

    fetcher().then((data) => {
        // Identity Guard: only update if the entry hasn't been replaced
        // (e.g. invalidateXxxCache() was called during refresh)
        if (apiCache.get(key) === entrySnapshot) {
            _ensureEntry(key);
            const e = apiCache.get(key);
            if (e) {
                e.data = data;
                e.time = Date.now();
                _lruTouch(key);
            }
        }
    }).catch(() => {
        // Refresh failed — only clear if entry hasn't been replaced
        if (apiCache.get(key) === entrySnapshot) {
            apiCache.delete(key);
            const idx = _lruKeys.indexOf(key);
            if (idx !== -1) _lruKeys.splice(idx, 1);
        }
    }).finally(() => {
        // Only its own mark: a refresh started after an invalidation dropped
        // this one keeps running as far as the next stale hit can tell.
        if (_bgRefreshTokens.get(key) === token) {
            _bgRefreshTokens.delete(key);
            _bgRefreshing.delete(key);
        }
    });
}

// --- Core cache function ---

/**
 * @param {string} key
 * @param {() => Promise<any>} fetcher
 * @returns {Promise<any>}
 */
function getCached(key, fetcher) {
    const now = Date.now();
    const entry = apiCache.get(key);

    // Fresh cache hit
    if (entry && entry.data && (now - entry.time) < CACHE_TTL) {
        _lruTouch(key);
        return Promise.resolve(entry.data);
    }

    // Stale-while-revalidate: serve stale data if within SWR window
    if (entry && entry.data && (now - entry.time) < (CACHE_TTL + SWR_WINDOW)) {
        _lruTouch(key);
        _backgroundRefresh(key, fetcher);
        return Promise.resolve(entry.data);
    }

    // Cache miss or fully expired — fetch fresh data
    const pending = inFlight.get(key);
    if (pending !== undefined) return pending;

    // Identity Guard: snapshot current entry reference so we can detect
    // if invalidateXxxCache() replaced it while the fetch was in-flight.
    const entrySnapshot = apiCache.get(key);

    const promise = fetcher().then(/** @param {any} data */ (data) => {
        // Only update if the entry hasn't been replaced (e.g. by invalidate)
        if (apiCache.get(key) === entrySnapshot) {
            _ensureEntry(key);
            const e = apiCache.get(key);
            if (e) {
                e.data = data;
                e.time = Date.now();
            }
            _lruTouch(key);
            _lruEvict();
        }
        // Only delete our own inFlight entry — if invalidate cleared and
        // a new fetch started, don't clobber the new promise's entry.
        if (inFlight.get(key) === promise) inFlight.delete(key);
        return data;
    }).catch(/** @param {any} err */ (err) => {
        if (inFlight.get(key) === promise) inFlight.delete(key);
        throw err;
    });

    inFlight.set(key, promise);
    return promise;
}

// --- Public API ---

export async function getConfigCached() {
    return getCached('config', getConfig);
}

export async function getProxiesCached() {
    return getCached('proxies', getProxies);
}

export async function getSettingsCached() {
    return getCached('settings', () => invoke(COMMANDS.GET_SETTINGS));
}

export async function getConfigsCached() {
    return getCached('configs', () => invoke(COMMANDS.LIST_CONFIGS));
}

// --- Tray Menu Cache ---

/** @type {{ config: any, configs: any, proxyGroups: any, lastUpdate: number }} */
export let trayMenuCache = {
    config: null,
    configs: null,
    proxyGroups: null,
    lastUpdate: 0,
};

export const TRAY_CACHE_TTL = 2000; // 2 seconds cache

// --- Invalidation ---
let proxiesRevision = 0;
export function proxiesCacheRevision() { return proxiesRevision; }

function resetTrayMenuCache() {
    trayMenuCache = { config: null, configs: null, proxyGroups: null, lastUpdate: 0 };
}

// A write to the core's config or to settings.json (a mode switch, a plugin,
// a rebuild) can change what any read still in flight returns, /configs among
// them: like before, these drop every read in flight, not only their key's.
export function invalidateConfigCache() {
    apiCache.set('config', { data: null, time: 0 });
    clearInFlight();
    resetTrayMenuCache();
}

/**
 * Only the core's /configs changed (a reload in place): settings and profile
 * list reads still in flight stay current and keep filling their entries.
 */
export function invalidateConfigCacheOnly() {
    apiCache.set('config', { data: null, time: 0 });
    clearInFlight('config');
    resetTrayMenuCache();
}

export function invalidateProxiesCache() {
    proxiesRevision++;
    apiCache.set('proxies', { data: null, time: 0 });
    clearInFlight('proxies');
    resetTrayMenuCache();
}

/**
 * The core was replaced or reloaded: its proxies and its /configs both
 * changed. Proxy-only changes (a latency test, a node switch) keep the
 * config cache and use invalidateProxiesCache().
 */
export function invalidateCoreCaches() {
    proxiesRevision++;
    apiCache.set('proxies', { data: null, time: 0 });
    // Replaced, so an old-core /configs read still in flight fails the
    // identity guard instead of writing its answer back, and is not shared
    // by the next render.
    apiCache.set('config', { data: null, time: 0 });
    // A restart can also change the stored profile list and settings (the
    // active profile, a fallback kept): no answer or read from before it is
    // used after it.
    apiCache.set('settings', { data: null, time: 0 });
    apiCache.set('configs', { data: null, time: 0 });
    clearInFlight();
    resetTrayMenuCache();
}

export function invalidateSettingsCache() {
    apiCache.set('settings', { data: null, time: 0 });
    clearInFlight();
}

export function invalidateConfigsCache() {
    apiCache.set('configs', { data: null, time: 0 });
    clearInFlight('configs');
    resetTrayMenuCache();
}

export function invalidateAllCaches() {
    proxiesRevision++;
    for (const key of apiCache.keys()) {
        apiCache.set(key, { data: null, time: 0 });
    }
    clearInFlight();
    resetTrayMenuCache();
}
