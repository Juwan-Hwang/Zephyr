import { describe, it, expect } from 'vitest';
import { lastDelayOf, filterTimedOut, filterBySearch, groupMembersKey, keepListedRecords, planLiveUpdate, preferNewerResults, retireCaughtUpResults } from './proxies-live.js';

const node = (/** @type {number[]} */ ...delays) => ({ type: 'Shadowsocks', history: delays.map((delay) => ({ delay })) });

describe('lastDelayOf', () => {
    it('reads the newest entry, null without history', () => {
        expect(lastDelayOf(node(80, 0))).toBe(0);
        expect(lastDelayOf(node(0, 80))).toBe(80);
        expect(lastDelayOf({ history: [] })).toBeNull();
        expect(lastDelayOf(undefined)).toBeNull();
    });
});

describe('filterTimedOut', () => {
    const map = { A: node(20), B: node(0), C: node(), D: node(999999), G: { type: 'URLTest', all: ['B'] } };

    it('hides nodes whose last test timed out, keeps untested ones and groups without a result', () => {
        expect(filterTimedOut(['A', 'B', 'C', 'D', 'G'], map, [])).toEqual({ shown: ['A', 'C', 'G'], hidden: 2 });
    });

    it('always keeps the current node', () => {
        expect(filterTimedOut(['A', 'B', 'D'], map, ['B', null, undefined])).toEqual({ shown: ['A', 'B'], hidden: 1 });
    });

    it('keeps every node when all of them timed out', () => {
        expect(filterTimedOut(['B', 'D'], map, [])).toEqual({ shown: ['B', 'D'], hidden: 0 });
        expect(filterTimedOut([], map, [])).toEqual({ shown: [], hidden: 0 });
    });
});

describe('filterBySearch', () => {
    it('matches a lower-cased substring and keeps all for an empty query', () => {
        expect(filterBySearch(['HK 01', 'JP 02', 'hk-iplc'], 'hk')).toEqual(['HK 01', 'hk-iplc']);
        expect(filterBySearch(['HK 01'], '')).toEqual(['HK 01']);
    });
});

describe('groupMembersKey', () => {
    it('changes with the members a group lists, and is empty for a missing group', () => {
        const data = { proxies: { Main: { all: ['A', 'B'] } } };
        expect(groupMembersKey(data, 'Main')).not.toBe(groupMembersKey({ proxies: { Main: { all: ['A', 'B', 'C'] } } }, 'Main'));
        expect(groupMembersKey(data, 'Main')).toBe(groupMembersKey({ proxies: { Main: { all: ['A', 'B'] } } }, 'Main'));
        expect(groupMembersKey(data, 'Other')).toBe('');
        expect(groupMembersKey(data, null)).toBe('');
    });

    it('changes when a member is replaced under the same name by another kind of node or a group', () => {
        const ss = { proxies: { Main: { all: ['A'] }, A: { type: 'Shadowsocks' } } };
        expect(groupMembersKey(ss, 'Main')).not.toBe(groupMembersKey({ proxies: { Main: { all: ['A'] }, A: { type: 'Vmess' } } }, 'Main'));
        expect(groupMembersKey(ss, 'Main')).not.toBe(groupMembersKey({ proxies: { Main: { all: ['A'] }, A: { type: 'Shadowsocks', all: ['B'] } } }, 'Main'));
        expect(groupMembersKey(ss, 'Main')).toBe(groupMembersKey({ proxies: { Main: { all: ['A'] }, A: { type: 'Shadowsocks', history: [{ delay: 5 }] } } }, 'Main'));
    });
});

describe('planLiveUpdate', () => {
    const base = (/** @type {Record<string, any>} */ proxies) => ({ proxies: { Main: { type: 'Selector', all: ['A', 'B', 'C'], now: 'A' }, ...proxies } });
    const members = ['A', 'B', 'C'];
    const membersKey = groupMembersKey(base({ A: node(20), B: node(30), C: node(40) }), 'Main');
    const input = (/** @type {any} */ over) => ({
        members, membersKey, group: 'Main', current: 'A', onScreen: ['A', 'B', 'C'],
        data: base({ A: node(20), B: node(30), C: node(40) }), hideTimeouts: true, query: '', ...over,
    });

    it('needs no redraw when only the figures changed', () => {
        const plan = planLiveUpdate(input({ data: base({ A: node(25), B: node(35), C: node(45) }) }));
        expect(plan).toMatchObject({ structural: false, entering: [], leaving: [], hidden: 0, membersChanged: false, currentChanged: false });
    });

    it('sees a node that timed out in the background leave, and one that recovered come back', () => {
        const plan = planLiveUpdate(input({ onScreen: ['A', 'B'], data: base({ A: node(20), B: node(0), C: node(0, 40) }) }));
        expect(plan).toMatchObject({ structural: true, entering: ['C'], leaving: ['B'], hidden: 1 });
    });

    it('sees a selection the core cleared, and ignores an empty one when none was shown', () => {
        const cleared = { proxies: { ...base({ A: node(20), B: node(30), C: node(40) }).proxies, Main: { type: 'Selector', all: members, now: '' } } };
        expect(planLiveUpdate(input({ data: cleared }))).toMatchObject({ currentChanged: true, structural: true });
        expect(planLiveUpdate(input({ current: null, data: cleared }))).toMatchObject({ currentChanged: false, structural: false });
    });

    it('plans from the fresh members when a provider replaced a node', () => {
        const data = { proxies: { Main: { type: 'Selector', all: ['A', 'C', 'D'], now: 'A' }, A: node(20), C: node(40), D: node(0) } };
        const plan = planLiveUpdate(input({ data }));
        expect(plan).toMatchObject({ membersChanged: true, structural: true, leaving: ['B'], entering: [], hidden: 1 });
    });

    it('lets a timed-out node go once the selection moved away from it', () => {
        const data = base({ A: node(0), B: node(30), C: node(40) });
        data.proxies.Main.now = 'B';
        const plan = planLiveUpdate(input({ data }));
        expect(plan).toMatchObject({ currentChanged: true, leaving: ['A'], hidden: 1 });
    });

    it('keeps the current node even when it timed out, and ignores timeouts while they are shown anyway', () => {
        expect(planLiveUpdate(input({ data: base({ A: node(0), B: node(30), C: node(40) }) })).structural).toBe(false);
        expect(planLiveUpdate(input({ hideTimeouts: false, data: base({ A: node(20), B: node(0), C: node(0) }) })).structural).toBe(false);
    });

    it('applies the search on top of the filter', () => {
        const plan = planLiveUpdate(input({ query: 'b', onScreen: ['B'], data: base({ A: node(20), B: node(0), C: node(40) }) }));
        expect(plan).toMatchObject({ structural: true, leaving: ['B'], entering: [] });
    });

    it('redraws for members added by a provider and for a selection made elsewhere', () => {
        const added = { proxies: { ...base({ A: node(20), B: node(30), C: node(40) }).proxies, Main: { type: 'Selector', all: ['A', 'B', 'C', 'D'], now: 'A' } } };
        expect(planLiveUpdate(input({ data: added })).membersChanged).toBe(true);
        const moved = { proxies: { ...base({ A: node(20), B: node(30), C: node(40) }).proxies, Main: { type: 'Selector', all: members, now: 'C' } } };
        expect(planLiveUpdate(input({ data: moved }))).toMatchObject({ currentChanged: true, structural: true });
    });

    it('does not wait for a member without a record to enter, and sees it once it has one', () => {
        const data = (/** @type {any} */ extra) => ({ proxies: { Main: { type: 'Selector', all: ['DIRECT', 'A', 'B'], now: 'A' }, A: node(20), B: node(30), ...extra } });
        const keyed = { members: ['DIRECT', 'A', 'B'], membersKey: groupMembersKey(data({}), 'Main'), onScreen: ['A', 'B'] };
        const without = planLiveUpdate(input({ ...keyed, data: data({}) }));
        expect(without).toMatchObject({ structural: false, entering: [] });
        const timedOut = planLiveUpdate(input({ ...keyed, data: data({ B: node(0) }), onScreen: ['A'] }));
        expect(timedOut).toMatchObject({ structural: false, hidden: 1 });
        const drawn = planLiveUpdate(input({ ...keyed, data: data({ DIRECT: { type: 'Direct', history: [] } }) }));
        expect(drawn.entering).toEqual(['DIRECT']);
        expect(drawn.key).not.toBe(without.key);
    });

    it('gives the same key to the same target state, and another key once it moves', () => {
        const a = planLiveUpdate(input({ data: base({ A: node(20), B: node(0), C: node(40) }) }));
        const b = planLiveUpdate(input({ onScreen: ['A', 'C'], data: base({ A: node(21), B: node(0), C: node(41) }) }));
        const c = planLiveUpdate(input({ data: base({ A: node(20), B: node(0), C: node(0) }) }));
        expect(a.key).toBe(b.key);
        expect(c.key).not.toBe(a.key);
    });
});

describe('keepListedRecords', () => {
    it('keeps the last records of members a read left out, and only of members still listed', () => {
        const previous = { proxies: { G: { type: 'Selector', all: ['P1', 'P2'] }, P1: node(20), P2: node(30), Old: node(40) } };
        const partial = { mode: 'rule', proxies: { G: { type: 'Selector', all: ['P1', 'P2'] }, P1: node(25) } };
        const kept = keepListedRecords(partial, previous);
        expect(kept.mode).toBe('rule');
        expect(lastDelayOf(kept.proxies.P1)).toBe(25);
        expect(lastDelayOf(kept.proxies.P2)).toBe(30);
        expect(kept.proxies.Old).toBeUndefined();
        // The read itself is not changed (it may be the shared cache's).
        expect(partial.proxies.P2).toBeUndefined();
        const complete = { proxies: { G: { type: 'Selector', all: ['P1'] }, P1: node(25) } };
        expect(keepListedRecords(complete, previous)).toBe(complete);
        expect(keepListedRecords(partial, undefined)).toBe(partial);
    });

    it('also keeps the members of a nested group it brought back', () => {
        const previous = { proxies: { G: { type: 'Selector', all: ['Sub'] }, Sub: { type: 'Selector', all: ['Leaf'] }, Leaf: node(20) } };
        const kept = keepListedRecords({ proxies: { G: { type: 'Selector', all: ['Sub'] } } }, previous);
        expect(kept.proxies.Sub).toBe(previous.proxies.Sub);
        expect(lastDelayOf(kept.proxies.Leaf)).toBe(20);
    });
});

describe('preferNewerResults', () => {
    const at = Date.parse('2026-12-26T09:00:00Z');
    const old = { type: 'Shadowsocks', history: [{ time: '2026-12-26T08:59:00Z', delay: 300 }] };

    it('puts a newer local figure over a cached record', () => {
        const data = { proxies: { A: old } };
        const out = preferNewerResults(data, {}, new Map([['A', { delay: 80, at }]]));
        expect(lastDelayOf(out.proxies.A)).toBe(80);
        expect(out).not.toBe(data);
        expect(data.proxies.A.history).toHaveLength(1);
    });

    it('records a local timeout as one, so hiding timed-out nodes applies', () => {
        const out = preferNewerResults({ proxies: { A: old } }, {}, new Map([['A', { delay: -1, at }]]));
        expect(lastDelayOf(out.proxies.A)).toBe(0);
        expect(filterTimedOut(['A', 'B'], { ...out.proxies, B: node(20) }, []).shown).toEqual(['B']);
    });

    it('leaves a record the read fetched itself alone', () => {
        const data = { proxies: { A: old } };
        expect(preferNewerResults(data, { A: old }, new Map([['A', { delay: 80, at }]]))).toBe(data);
    });

    it('keeps a cached record whose history is newer than the local figure', () => {
        const newer = { history: [{ time: '2026-12-26T09:01:00Z', delay: 120 }] };
        const data = { proxies: { A: newer } };
        expect(preferNewerResults(data, {}, new Map([['A', { delay: 80, at }]]))).toBe(data);
    });

    it('does not give a replaced adapter the figure measured on the one before it', () => {
        const data = { proxies: { A: { ...old, id: 'c2' } } };
        expect(preferNewerResults(data, {}, new Map([['A', { delay: 80, at, id: 'c1' }]]))).toBe(data);
        const same = preferNewerResults(data, {}, new Map([['A', { delay: 80, at, id: 'c2' }]]));
        expect(lastDelayOf(same.proxies.A)).toBe(80);
    });

    it('changes nothing when the cached record already ends with that figure', () => {
        const same = { history: [{ time: 'n/a', delay: 80 }] };
        const data = { proxies: { A: same } };
        expect(preferNewerResults(data, {}, new Map([['A', { delay: 80, at }]]))).toBe(data);
    });
});

describe('retireCaughtUpResults', () => {
    const record = { type: 'Shadowsocks', history: [] };

    it('forgets a measurement once a read begun after a later cache drop has the node', () => {
        const results = new Map([['A', { delay: 0, at: 1, rev: 2 }], ['B', { delay: 50, at: 1, rev: 2 }]]);
        retireCaughtUpResults({ A: record }, results, 3);
        expect([...results.keys()]).toEqual(['B']);
    });

    it('keeps a measurement no cache drop has followed, or that landed during the read', () => {
        const results = new Map([['A', { delay: 0, at: 1, rev: 3 }], ['B', { delay: 50, at: 1, rev: 4 }]]);
        retireCaughtUpResults({ A: record, B: record }, results, 3);
        expect([...results.keys()]).toEqual(['A', 'B']);
    });

    it('forgets a measurement once a provider record fetched under a later snapshot is served from the cache', () => {
        const results = new Map([['A', { delay: 0, at: 1, rev: 5, snap: 1 }], ['B', { delay: 0, at: 1, rev: 5, snap: 2 }]]);
        retireCaughtUpResults({}, results, 3, { records: { A: record, B: record }, snapshot: 2 });
        expect([...results.keys()]).toEqual(['B']);
    });

    it('keeps a measurement over cached records without a snapshot, or not holding the node', () => {
        const results = new Map([['A', { delay: 0, at: 1, rev: 5, snap: 1 }], ['B', { delay: 0, at: 1, rev: 5 }]]);
        retireCaughtUpResults({}, results, 3, { records: { B: record }, snapshot: 4 });
        retireCaughtUpResults({}, results, 3, { records: { A: record } });
        expect([...results.keys()]).toEqual(['A', 'B']);
    });

    it('keeps a measurement the read has no record of its own for', () => {
        const results = new Map([['A', { delay: 0, at: 1, rev: 1 }], ['B', { delay: 0, at: 1 }]]);
        retireCaughtUpResults({ B: record }, results, 3);
        expect([...results.keys()]).toEqual(['A', 'B']);
    });
});
