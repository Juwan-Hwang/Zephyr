// @ts-check
/**
 * What the Proxies page shows of the core's latency history, as pure
 * functions: the render and the background re-read (live sync) decide with
 * the same code which nodes "hide timed-out nodes" keeps, so a read in the
 * background can tell whether the list on screen still matches.
 *
 * @module ui/proxies-live
 */

/** @param {number|null|undefined} d */
function isInvalidDelay(d) { return d == null || d <= 0 || d >= 999999; }

/**
 * The last delay in a node's history, or null when it was never tested.
 * @param {any} proxy
 * @returns {number|null}
 */
export function lastDelayOf(proxy) {
    const history = proxy?.history;
    if (!Array.isArray(history) || history.length === 0) return null;
    const delay = history.at(-1)?.delay;
    return typeof delay === 'number' ? delay : null;
}

/**
 * Apply "hide timed-out nodes". Kept: the nodes in `keep` (the current node,
 * always), nodes never tested, and a nested group without its own result.
 * When every node would go, all of them stay (a blank page helps nobody).
 * @param {string[]} names
 * @param {Record<string, any>|undefined} proxyMap
 * @param {Iterable<string|null|undefined>} keep
 * @returns {{ shown: string[], hidden: number }}
 */
export function filterTimedOut(names, proxyMap, keep) {
    const keepSet = new Set([...keep].filter(Boolean));
    const shown = names.filter((name) => {
        if (keepSet.has(name)) return true;
        const own = lastDelayOf(proxyMap?.[name]);
        if (own == null) return true;
        return !isInvalidDelay(own);
    });
    if (shown.length === 0 && names.length > 0) return { shown: [...names], hidden: 0 };
    return { shown, hidden: names.length - shown.length };
}

/**
 * The node search: a case-insensitive substring of the name.
 * @param {string[]} names
 * @param {string} query already trimmed and lower-cased; empty keeps all
 * @returns {string[]}
 */
export function filterBySearch(names, query) {
    return query ? names.filter((name) => name.toLowerCase().includes(query)) : names;
}

/**
 * A key for the members a group lists, to tell a provider update (members
 * added or removed, or a member replaced under the same name by another
 * kind of node or by a group, which its card shows) from a re-read of the
 * same group.
 * @param {any} data /proxies payload
 * @param {string|null|undefined} group
 * @returns {string}
 */
export function groupMembersKey(data, group) {
    const all = group ? data?.proxies?.[group]?.all : null;
    if (!Array.isArray(all)) return '';
    return all.map((/** @type {string} */ name) => {
        const entry = data.proxies[name];
        return `${name}\u0002${entry?.type ?? ''}${Array.isArray(entry?.all) ? '\u0002group' : ''}`;
    }).join('\u0000');
}

/**
 * Compare a fresh /proxies read with the list on screen.
 * @param {object} input
 * @param {string[]} input.members   every member the render listed (before filters)
 * @param {string} input.membersKey  groupMembersKey() of the render's read
 * @param {string} input.group
 * @param {string|null} input.current the selected node the render showed
 * @param {string[]} input.onScreen  names of the cards on screen
 * @param {any} input.data           the fresh /proxies read
 * @param {boolean} input.hideTimeouts "hide timed-out nodes" applies (and is not shown-anyway)
 * @param {string} input.query       the search, trimmed and lower-cased
 * @returns {{ membersChanged: boolean, currentChanged: boolean, entering: string[], leaving: string[], hidden: number, structural: boolean, key: string }}
 *   structural: the cards on screen differ from what a render would show now (a redraw is needed).
 *   key: identifies that target state, so the same redraw is not asked for twice.
 */
export function planLiveUpdate({ members, membersKey, group, current, onScreen, data, hideTimeouts, query }) {
    const proxyMap = data?.proxies;
    const membersChanged = groupMembersKey(data, group) !== membersKey;
    const now = proxyMap?.[group]?.now;
    // An empty `now` is no selection, as the render reads it: a cleared one
    // is a change too (its highlight must go).
    const selectedNow = typeof now === 'string' ? (now || null) : undefined;
    const currentChanged = selectedNow !== undefined && selectedNow !== (current || null);
    // A provider update changed the group: the cards the redraw shows come
    // from the fresh members (a removed node fades out, a new one is filtered).
    const fresh = proxyMap?.[group]?.all;
    const listed = membersChanged && Array.isArray(fresh) ? fresh : members;
    // The render keeps the node selected now; a node it moved away from is
    // filtered like any other.
    const selected = currentChanged ? selectedNow : current;
    let shown = listed;
    let hidden = 0;
    if (hideTimeouts) {
        ({ shown, hidden } = filterTimedOut(listed, proxyMap, [selected]));
    }
    shown = filterBySearch(shown, query);
    const screen = new Set(onScreen);
    // A member without a record (a built-in the read lists no detail for)
    // gets no card from the render: it never enters, and it counts in the key
    // only once a record makes it drawable.
    const drawable = shown.filter((name) => proxyMap?.[name] != null);
    const target = new Set(drawable);
    const entering = drawable.filter((name) => !screen.has(name));
    const leaving = onScreen.filter((name) => !target.has(name));
    const structural = membersChanged || currentChanged || entering.length > 0 || leaving.length > 0;
    const key = [groupMembersKey(data, group), now ?? '', [...target].sort((a, b) => a.localeCompare(b)).join('\u0000')].join('\u0001');
    return { membersChanged, currentChanged, entering, leaving, hidden, structural, key };
}

/**
 * A fresh /proxies read with the records it lacks for nodes its groups still
 * list taken from the previous read (a provider read that failed this once
 * leaves them out). Members no group lists any more are not brought back.
 * @param {any} fresh
 * @param {any} previous
 * @returns {any} `fresh` itself when nothing is missing
 */
export function keepListedRecords(fresh, previous) {
    const proxies = fresh?.proxies;
    const prev = previous?.proxies;
    if (!proxies || !prev) return fresh;
    const has = (/** @type {object} */ map, /** @type {string} */ name) => Object.prototype.hasOwnProperty.call(map, name);
    /** @type {Record<string, any> | null} */
    let merged = null;
    // A restored nested group lists members of its own: scan those too.
    const queue = Object.values(proxies);
    while (queue.length > 0) {
        const proxy = queue.shift();
        if (!Array.isArray(proxy?.all)) continue;
        for (const name of proxy.all) {
            if (typeof name !== 'string' || has(proxies, name) || (merged && has(merged, name)) || !has(prev, name)) continue;
            /** @type {Record<string, any>} */
            const into = merged ?? Object.assign(Object.create(null), proxies);
            into[name] = prev[name];
            merged = into;
            queue.push(prev[name]);
        }
    }
    return merged ? { ...fresh, proxies: merged } : fresh;
}

/**
 * A read with the measurements this session took put back over records that
 * did not come from the read itself (a provider node served from the cache
 * or kept after a failed provider read, or a record kept from the previous
 * read): such a record may hold the history from before a retest or a full
 * test, and would otherwise paint the older figure, or decide "hide timed-out
 * nodes" on it. A record the read fetched wins (the core recorded the test in
 * its history), and so does a cached record whose last entry is newer than
 * the local measurement.
 * @param {any} data merged /proxies read
 * @param {Record<string, any>} freshRecords freshProxyRecords() of the read
 * @param {Map<string, { delay: number, at: number, id?: string }>} results measurements shown, with when they
 *   landed (ms) and the adapter they measured when it was known
 * @returns {any} `data` itself when nothing is newer
 */
export function preferNewerResults(data, freshRecords, results) {
    const proxies = data?.proxies;
    if (!proxies || results.size === 0) return data;
    /** @type {Record<string, any> | null} */
    let merged = null;
    for (const [name, r] of results) {
        const record = proxies[name];
        if (!record || typeof record !== 'object' || freshRecords?.[name] === record) continue;
        // Measured on another adapter of this name (a provider replaced the
        // node since): that figure says nothing about this one.
        if (r.id && record.id && r.id !== record.id) continue;
        const history = Array.isArray(record.history) ? record.history : [];
        const last = history.at(-1);
        const lastAt = Date.parse(last?.time ?? '');
        if (Number.isFinite(lastAt) && lastAt >= r.at) continue;
        const delay = isInvalidDelay(r.delay) ? 0 : r.delay;
        if (last?.delay === delay) continue;
        /** @type {Record<string, any>} */
        const into = merged ?? Object.assign(Object.create(null), proxies);
        into[name] = { ...record, history: [...history, { time: new Date(r.at).toISOString(), delay }] };
        merged = into;
    }
    return merged ? { ...data, proxies: merged } : data;
}

/**
 * Forget the measurements a read has caught up with: once a node's record
 * comes from the core in a read made after the cache was dropped following
 * the measurement, that history is the one to show (the core recorded the
 * test, or cleared or replaced the node since). Kept, the measurement would
 * be put back over a later cached copy of the same history, so the node
 * would show (or be hidden on) a figure the core no longer holds.
 * Measurements that land while the read runs, or that no cache drop has
 * followed yet, stay.
 * A provider record served from the cache counts too once another view's
 * request fetched it under a provider snapshot later than the measurement's:
 * that request began after the measurement expired the snapshot, so it holds
 * the core's history since. Records kept after a failed request keep the
 * snapshot they were fetched under, so they retire nothing newer.
 * @param {Record<string, any>} freshRecords freshProxyRecords() of the read
 * @param {Map<string, { rev?: number, snap?: number }>} results measurements shown, with the
 *   proxies cache revision and the provider snapshot when each landed
 * @param {number} revisionAtRead the proxies cache revision when the read began
 * @param {{ records: Record<string, any>, snapshot?: number } | null} [cached] cachedProxyRecords() of the read
 */
export function retireCaughtUpResults(freshRecords, results, revisionAtRead, cached = null) {
    if (!freshRecords) return;
    const isRecord = (/** @type {any} */ v) => !!v && typeof v === 'object';
    for (const [name, r] of results) {
        if (typeof r.rev === 'number' && r.rev < revisionAtRead && isRecord(freshRecords[name])) {
            results.delete(name);
        } else if (typeof r.snap === 'number' && typeof cached?.snapshot === 'number' && r.snap < cached.snapshot
            && isRecord(cached.records?.[name])) {
            results.delete(name);
        }
    }
}
