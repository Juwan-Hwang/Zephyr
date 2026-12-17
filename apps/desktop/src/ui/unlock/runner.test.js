import { describe, it, expect, vi, beforeEach } from 'vitest';

let speedTestRunning = false;
/** @type {(port: number, leaf: string, gen: number, only: string[], unlockGen: number | null) => Promise<any>} */
let check = async (_p, leaf, _g, only) => [{ id: only[0], name: only[0], verdict: 'available', leaf }];
/** @type {() => Promise<void>} */
let select = async () => {};
let adapter = 'adapter-1';
/** When the hidden group is free for an unlock run (another operation may hold it). @type {Promise<void>} */
let groupFree = Promise.resolve();

vi.mock('../../api.js', () => ({
    unlockCheck: vi.fn((...a) => check(...a)),
    unlockCheckGeneration: vi.fn(async () => 7),
    cancelUnlockChecks: vi.fn(async () => {}),
    speedTestPort: vi.fn(async () => 51000),
    speedTestReadyGeneration: vi.fn(async () => 3),
    selectSpeedTestNode: vi.fn(() => select()),
    getProxyRecord: vi.fn(async () => ({ id: adapter })),
    SPECIAL_PROXY_NAMES: new Set(['DIRECT', 'REJECT']),
}));
/** @type {Set<() => void>} */
const speedListeners = new Set();
vi.mock('../speed-test.js', () => ({
    withSpeedTestGroup: (/** @type {() => Promise<void>} */ fn) => groupFree.then(fn),
    isSpeedTestRunning: () => speedTestRunning,
    onSpeedTestChange: (/** @type {() => void} */ fn) => { speedListeners.add(fn); return () => speedListeners.delete(fn); },
}));

const runner = await import('./runner.js');
const api = await import('../../api.js');
const { SERVICES } = await import('./model.js');

/** A few macrotask turns. @param {number} n */
async function settle0(n) {
    for (let i = 0; i < n; i++) await new Promise((r) => setTimeout(r, 0));
}

/** Resolves once the runner has nothing left to do (a hang fails the test by its timeout). */
async function settle() {
    await new Promise((r) => setTimeout(r, 0));
    while (runner.isUnlockBusy()) await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
}

beforeEach(() => {
    runner._resetForTests();
    speedTestRunning = false;
    adapter = 'adapter-1';
    groupFree = Promise.resolve();
    select = async () => {};
    check = async (_p, leaf, _g, only) => [{ id: only[0], name: only[0], verdict: 'available', leaf }];
    vi.mocked(api.unlockCheck).mockClear();
    vi.mocked(api.selectSpeedTestNode).mockClear();
    vi.mocked(api.speedTestPort).mockImplementation(async () => 51000);
    vi.mocked(api.unlockCheckGeneration).mockImplementation(async () => 7);
    vi.mocked(api.getProxyRecord).mockClear();
    vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
    vi.mocked(api.cancelUnlockChecks).mockClear();
    speedListeners.clear();
});

describe('unlock runner', () => {
    it('passes the run\'s cancel generation to every check', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        await settle();
        expect(vi.mocked(api.unlockCheck).mock.calls.map((c) => c[4])).toEqual([7, 7]);
        expect(runner.unlockRunOf('JP 01')?.state).toBe('done');
        expect(runner.unlockRunOf('JP 01')?.nodeId).toBe('adapter-1');
    });

    it('a retry gets its own rows: the earlier run cannot overwrite them', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        await settle();
        const before = runner.unlockRunOf('JP 01');
        runner.retryService('JP 01', 'claude');
        const after = runner.unlockRunOf('JP 01');
        expect(after).not.toBe(before);
        expect(after?.items.get('chatgpt')).not.toBe(before?.items.get('chatgpt'));
        expect(after?.items.get('chatgpt')?.state).toBe('done');
        // Writing to the earlier run's rows leaves the new ones alone.
        const old = before?.items.get('claude');
        if (old) old.state = 'cancelled';
        expect(after?.items.get('claude')?.state).toBe('queued');
        await settle();
        expect(runner.unlockRunOf('JP 01')?.items.get('claude')?.state).toBe('done');
    });

    it('Stop while the node is being selected is a stopped run, not a selection error', async () => {
        /** @type {(e: Error) => void} */
        let reject = () => {};
        select = () => new Promise((_r, rej) => { reject = rej; });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await new Promise((r) => setTimeout(r, 0));
        await runner.cancelUnlockCheck();
        reject(new Error('cancelled'));
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).toBe('cancelled');
        expect(run?.error).toBeUndefined();
        expect(run?.items.get('chatgpt')?.state).toBe('cancelled');
    });

    it('Stop during a setup read ends the run before the next read is sent', async () => {
        /** @type {(g: number) => void} */
        let answer = () => {};
        vi.mocked(api.unlockCheckGeneration).mockImplementation(() => new Promise((r) => { answer = r; }));
        vi.mocked(api.speedTestReadyGeneration).mockClear();
        vi.mocked(api.speedTestPort).mockClear();
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await new Promise((r) => setTimeout(r, 0));
        const stopped = runner.cancelUnlockCheck();
        answer(7);
        await stopped;
        await settle();
        expect(api.speedTestReadyGeneration).not.toHaveBeenCalled();
        expect(api.speedTestPort).not.toHaveBeenCalled();
        expect(runner.unlockRunOf('JP 01')?.state).toBe('cancelled');
    });

    it('a speed test that starts during a run stops it without failing services', async () => {
        /** @type {string[]} */
        const started = [];
        check = async (_p, leaf, _g, only) => {
            started.push(only[0]);
            if (started.length === 1) {
                speedTestRunning = true;
                throw new Error('cancelled');
            }
            return [{ id: only[0], leaf }];
        };
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude', 'gemini', 'grok', 'cursor', 'windsurf', 'netflix'] });
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).toBe('error');
        expect(run?.error).toBe('busy');
        const states = [...(run?.items.values() ?? [])].map((i) => i.state);
        expect(states).not.toContain('failed');
        // The first check saw the speed test start; no worker began another.
        expect(started).toEqual(['chatgpt']);
        expect(run?.items.get('netflix')?.state).toBe('cancelled');
    });

    it('a stopped run\'s late answer does not reach the retry that replaced it', async () => {
        /** @type {(v: any) => void} */
        let resolveFirst = () => {};
        let first = true;
        check = (_p, leaf, _g, only) => {
            if (first) {
                first = false;
                return new Promise((r) => { resolveFirst = r; });
            }
            return Promise.resolve([{ id: only[0], verdict: 'restricted', leaf }]);
        };
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await new Promise((r) => setTimeout(r, 0));
        await new Promise((r) => setTimeout(r, 0));
        expect(vi.mocked(api.unlockCheck)).toHaveBeenCalledTimes(1);
        await runner.cancelUnlockCheck();
        runner.retryService('JP 01', 'chatgpt');
        const retry = runner.unlockRunOf('JP 01');
        resolveFirst([{ id: 'chatgpt', verdict: 'available', leaf: 'JP 01' }]);
        await settle();
        expect(runner.unlockRunOf('JP 01')).toBe(retry);
        expect(retry?.items.get('chatgpt')?.result?.verdict).toBe('restricted');
    });

    it('a retry of a replaced node checks every service again', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        await settle();
        adapter = 'adapter-2';
        vi.mocked(api.unlockCheck).mockClear();
        runner.retryService('JP 01', 'claude');
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.nodeId).toBe('adapter-2');
        expect(vi.mocked(api.unlockCheck).mock.calls.map((c) => c[3][0]).sort()).toEqual(['chatgpt', 'claude']);
    });

    it('drops the results when the node is replaced during the run', async () => {
        check = async (_p, leaf, _g, only) => {
            adapter = 'adapter-2';
            return [{ id: only[0], leaf }];
        };
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('Stop during setup is a stopped run, even when a setup call then fails', async () => {
        /** @type {(e: Error) => void} */
        let reject = () => {};
        vi.mocked(api.speedTestPort).mockImplementation(() => new Promise((_r, rej) => { reject = rej; }));
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await new Promise((r) => setTimeout(r, 0));
        await runner.cancelUnlockCheck();
        reject(new Error('controller gone'));
        await settle();
        expect(runner.unlockRunOf('JP 01')?.state).toBe('cancelled');
        expect(runner.unlockRunOf('JP 01')?.error).toBeUndefined();
    });

    it('does not dispatch without the run\'s cancel generation', async () => {
        vi.mocked(api.unlockCheckGeneration).mockImplementation(async () => { throw new Error('ipc'); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(runner.unlockRunOf('JP 01')?.state).toBe('error');
        expect(vi.mocked(api.unlockCheck)).not.toHaveBeenCalled();
    });

    it('drops the results of a node replaced under the same name', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        runner.reconcileUnlockResults({ 'JP 01': { id: 'adapter-1' }, 'JP 02': { id: 'replacement' } });
        expect(runner.unlockRunOf('JP 01')).toBeDefined();
        expect(runner.unlockRunOf('JP 02')).toBeUndefined();
        // A node missing from the snapshot is left alone.
        runner.reconcileUnlockResults({});
        expect(runner.unlockRunOf('JP 01')).toBeDefined();
        expect(runner.forgetUnlockNode('JP 01')).toBe(true);
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
        expect(runner.forgetUnlockNode('JP 01')).toBe(false);
    });

    it('a record that no longer carries the saved id drops the results', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        runner.reconcileUnlockResults({ 'JP 01': { name: 'JP 01' } });
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('results of a core that gives no ids stay while its records carry none', async () => {
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ name: 'JP 01' }));
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.state).toBe('done');
        runner.reconcileUnlockResults({ 'JP 01': { name: 'JP 01' } });
        expect(runner.unlockRunOf('JP 01')).toBeDefined();
        runner.reconcileUnlockResults({ 'JP 01': { id: 'adapter-9' } });
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('an answer is not shown until the adapter is confirmed after it landed', async () => {
        /** @type {(v: any) => void} */
        let confirm = () => {};
        let reads = 0;
        vi.mocked(api.getProxyRecord).mockImplementation(() => (++reads === 1
            ? Promise.resolve({ id: adapter })
            : new Promise((r) => { confirm = r; })));
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        for (let i = 0; i < 10 && reads < 2; i++) await new Promise((r) => setTimeout(r, 0));
        expect(reads).toBe(2);
        const item = runner.unlockRunOf('JP 01')?.items.get('chatgpt');
        expect(item?.state).toBe('running');
        expect(item?.result).toBeUndefined();
        confirm({ id: adapter });
        await settle();
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.state).toBe('done');
    });

    it('an answer confirmed against another adapter is never shown', async () => {
        /** @type {(v: any) => void} */
        let confirm = () => {};
        let reads = 0;
        vi.mocked(api.getProxyRecord).mockImplementation(() => (++reads === 1
            ? Promise.resolve({ id: adapter })
            : new Promise((r) => { confirm = r; })));
        /** @type {(string | undefined)[]} */
        const seen = [];
        runner.onUnlockChange(() => { seen.push(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.result?.verdict); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        for (let i = 0; i < 10 && reads < 2; i++) await new Promise((r) => setTimeout(r, 0));
        confirm({ id: 'adapter-2' });
        await settle();
        expect(seen.filter(Boolean)).toEqual([]);
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('Stop keeps confirmed rows only, and drops an answer still being confirmed', async () => {
        /** @type {(v: any) => void} */
        let confirm = () => {};
        let reads = 0;
        vi.mocked(api.getProxyRecord).mockImplementation((_l, signal) => {
            reads++;
            // Only read 3, the one confirming Claude, is held; the read Stop
            // makes afterwards to keep ChatGPT's confirmed row answers at once.
            if (reads !== 3) return Promise.resolve({ id: adapter });
            return new Promise((r, reject) => {
                confirm = r;
                signal?.addEventListener('abort', () => reject(new DOMException('cancelled', 'AbortError')));
            });
        });
        /** @type {(() => void)[]} */
        const release = [];
        check = (_p, leaf, _g, only) => new Promise((r) => { release.push(() => r([{ id: only[0], verdict: 'available', leaf }])); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        for (let i = 0; i < 10 && release.length < 2; i++) await new Promise((r) => setTimeout(r, 0));
        release[0]();
        await settle0(10);
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.state).toBe('done');
        release[1]();
        for (let i = 0; i < 10 && reads < 3; i++) await new Promise((r) => setTimeout(r, 0));
        expect(runner.unlockRunOf('JP 01')?.items.get('claude')?.result).toBeUndefined();
        await runner.cancelUnlockCheck();
        confirm({ id: adapter });
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).toBe('cancelled');
        expect(run?.items.get('chatgpt')?.state).toBe('done');
        expect(run?.items.get('claude')?.state).toBe('cancelled');
        expect(run?.items.get('claude')?.result).toBeUndefined();
    });

    it('withholds the answers when a core that gives no ids cannot be read again', async () => {
        let reads = 0;
        vi.mocked(api.getProxyRecord).mockImplementation(async () => {
            if (++reads > 1) throw new Error('timeout');
            return { name: 'JP 01' };
        });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).toBe('error');
        expect(run?.error).toBe('identity');
        expect(run?.items.get('chatgpt')?.result).toBeUndefined();
    });

    it('Stop puts back an earlier verdict that a rerun only failed to fetch', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {(v: any) => void} */
        let release = () => {};
        check = (_p, leaf, _g, only) => {
            if (only[0] === 'chatgpt') return Promise.reject(new Error('ipc closed'));
            return new Promise((r) => { release = r; });
        };
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        await settle0(10);
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.state).toBe('failed');
        const stopped = runner.cancelUnlockCheck();
        release([{ id: 'claude', verdict: 'available', leaf: 'JP 01' }]);
        await stopped;
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.items.get('chatgpt')?.state).toBe('done');
        expect(run?.items.get('chatgpt')?.result?.verdict).toBe('available');
    });

    it('a retry of failed rows keeps the rows it did not redo once a later read confirms the node', async () => {
        check = async (_p, leaf, _g, only) => {
            if (only[0] === 'chatgpt') return [{ id: 'chatgpt', verdict: 'available', leaf }];
            throw new Error('boom');
        };
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude', 'gemini'] });
        await settle();
        expect(runner.unlockRunOf('JP 01')?.items.get('claude')?.state).toBe('failed');
        let failReads = 0;
        vi.mocked(api.getProxyRecord).mockImplementation(async () => {
            if (failReads > 0) {
                failReads--;
                throw new Error('timeout');
            }
            return { id: adapter };
        });
        check = async (_p, leaf, _g, only) => {
            if (only[0] === 'claude') {
                failReads = 2;
                return [{ id: 'claude', verdict: 'restricted', leaf }];
            }
            await new Promise((r) => setTimeout(r, 20));
            return [{ id: only[0], verdict: 'available', leaf }];
        };
        runner.startUnlockCheck(['JP 01'], { only: ['claude', 'gemini'] });
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.error).toBe('identity');
        expect(run?.items.get('claude')?.result).toBeUndefined();
        expect(run?.items.get('gemini')?.result?.verdict).toBe('available');
        expect(run?.items.get('chatgpt')?.result?.verdict).toBe('available');
    });

    it('a speed test that starts while the node is selected turns the run away with the earlier results', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        await settle();
        vi.mocked(api.unlockCheck).mockClear();
        select = async () => {
            speedTestRunning = true;
            for (const fn of speedListeners) fn();
        };
        runner.startUnlockCheck(['JP 01']);
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.error).toBe('busy');
        expect([...(run?.items.keys() ?? [])]).toEqual(['chatgpt', 'claude']);
        expect(run?.items.get('chatgpt')?.result?.verdict).toBe('available');
        expect(api.unlockCheck).not.toHaveBeenCalled();
        // The selection was under way: its PUT is stopped even though no
        // service check had been sent.
        expect(api.cancelUnlockChecks).toHaveBeenCalled();
    });

    it('a speed test before the selection sends no Stop', async () => {
        /** @type {() => void} */
        let free = () => {};
        groupFree = new Promise((r) => { free = () => r(undefined); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle0(5);
        speedTestRunning = true;
        for (const fn of speedListeners) fn();
        free();
        await settle();
        expect(runner.unlockRunOf('JP 01')?.error).toBe('busy');
        expect(api.cancelUnlockChecks).not.toHaveBeenCalled();
    });

    it('a speed test settles a run still waiting for the group without waiting for the holder', async () => {
        /** @type {() => void} */
        let free = () => {};
        groupFree = new Promise((r) => { free = () => r(undefined); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle0(5);
        expect(runner.isUnlockBusy()).toBe(true);
        speedTestRunning = true;
        for (const fn of speedListeners) fn();
        // Not busy before the holder gives the group back.
        await settle();
        expect(runner.isUnlockBusy()).toBe(false);
        expect(runner.unlockRunOf('JP 01')?.error).toBe('busy');
        free();
        await settle0(5);
        expect(api.selectSpeedTestNode).not.toHaveBeenCalled();
        expect(api.unlockCheck).not.toHaveBeenCalled();
        expect(api.cancelUnlockChecks).not.toHaveBeenCalled();
    });

    it('revalidating shown nodes withdraws every replaced node, not only the first', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        vi.mocked(api.getProxyRecord).mockImplementation(async (/** @type {string} */ name) => ({ id: name === 'JP 02' ? 'other' : adapter }));
        await runner.revalidateUnlockNodes(['JP 01', 'JP 02']);
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.result).toBeDefined();
        expect(runner.unlockRunOf('JP 02')).toBeUndefined();
    });

    it('a revalidation that joins a read already out waits for the read it chains', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        /** @type {(v: any) => void} */
        let first = () => {};
        vi.mocked(api.getProxyRecord)
            .mockImplementationOnce(() => new Promise((r) => { first = r; }))
            .mockImplementation(async () => ({ id: 'other' }));
        // A cached snapshot naming another adapter starts a read.
        runner.reconcileUnlockResults({ 'JP 01': { id: 'other' } }, { cached: true });
        let done = false;
        const pending = runner.revalidateUnlockNodes(['JP 01']).then(() => { done = true; });
        await settle0(5);
        expect(done).toBe(false);
        first({ id: adapter });
        await pending;
        // The chained read saw the replacement before the caller was told.
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('a selection given up for a diagnostics rebuild ends as stopped, not as a selection error', async () => {
        select = async () => { throw new Error('diagnostic selection cancelled'); };
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(api.unlockCheck).not.toHaveBeenCalled();
        expect(runner.unlockRunOf('JP 01')?.state).toBe('cancelled');
        expect(runner.unlockRunOf('JP 01')?.error).toBeUndefined();
        // A selection the core rejected is still a selection error.
        select = async () => { throw new Error('400 Bad Request'); };
        runner.startUnlockCheck(['JP 02'], { only: ['chatgpt'] });
        await settle();
        expect(runner.unlockRunOf('JP 02')?.error).toBe('selection');
    });

    it('a selected node whose adapter cannot be read ends with an identity error', async () => {
        vi.mocked(api.getProxyRecord).mockRejectedValue(new Error('read failed'));
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(api.selectSpeedTestNode).toHaveBeenCalled();
        expect(api.unlockCheck).not.toHaveBeenCalled();
        expect(runner.unlockRunOf('JP 01')?.error).toBe('identity');
    });

    it('a revalidation read that a newer run overtook is dropped', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementationOnce(() => new Promise((r) => { answer = r; }));
        const pending = runner.revalidateUnlockNodes(['JP 01']);
        // The adapter is replaced and a new run confirms the replacement.
        adapter = 'adapter-2';
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        answer({ id: 'adapter-1' });
        await pending;
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.nodeId).toBe('adapter-2');
        expect(run?.items.get('chatgpt')?.result).toBeDefined();
    });

    /** Leave JP 02 queued behind JP 01 (held in its selection), Stop, and hold JP 02's restore read. */
    async function stopWithRestoreHeld() {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementation(() => new Promise((r) => { answer = r; }));
        const stopping = runner.cancelUnlockCheck();
        await new Promise((r) => setTimeout(r, 0));
        return { stopping, release: () => release(), answer: (/** @type {any} */ v) => answer(v) };
    }

    it('a check deferred behind a restore waits as pending and Stop removes it', async () => {
        const held = await stopWithRestoreHeld();
        runner.startUnlockCheck(['JP 02'], { only: ['chatgpt'] });
        expect(runner.isUnlockBusy()).toBe(true);
        expect(runner.queuedUnlockLeaves()).toContain('JP 02');
        void runner.cancelUnlockCheck();
        expect(runner.queuedUnlockLeaves()).not.toContain('JP 02');
        vi.mocked(api.unlockCheck).mockClear();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        held.answer({ id: adapter });
        select = async () => {};
        held.release();
        await held.stopping;
        await settle();
        expect(api.unlockCheck).not.toHaveBeenCalled();
        expect(runner.isUnlockBusy()).toBe(false);
    });

    it('a check deferred behind a restore starts once it settles', async () => {
        const held = await stopWithRestoreHeld();
        runner.startUnlockCheck(['JP 02'], { only: ['chatgpt'] });
        vi.mocked(api.unlockCheck).mockClear();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        held.answer({ id: adapter });
        select = async () => {};
        held.release();
        await held.stopping;
        await settle();
        await settle();
        expect(vi.mocked(api.unlockCheck).mock.calls.map((c) => c[1])).toEqual(['JP 02']);
        expect(runner.unlockRunOf('JP 02')?.state).toBe('done');
    });

    it('a reset retires restores still settling: a new check does not wait for them', async () => {
        const held = await stopWithRestoreHeld();
        // The restore read never answers; a reset forgets it.
        runner.resetUnlockResults();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        vi.mocked(api.unlockCheck).mockClear();
        select = async () => {};
        runner.startUnlockCheck(['JP 02'], { only: ['chatgpt'] });
        held.release();
        await settle();
        expect(vi.mocked(api.unlockCheck).mock.calls.map((c) => c[1])).toEqual(['JP 02']);
        expect(runner.unlockRunOf('JP 02')?.state).toBe('done');
    });

    it('the restore of a forgotten node does not hold back a check for its replacement', async () => {
        const held = await stopWithRestoreHeld();
        // The restore read never answers; the adapter is replaced meanwhile.
        expect(runner.forgetUnlockNode('JP 02')).toBe(true);
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        vi.mocked(api.unlockCheck).mockClear();
        select = async () => {};
        runner.startUnlockCheck(['JP 02'], { only: ['chatgpt'] });
        held.release();
        await settle();
        await settle();
        expect(vi.mocked(api.unlockCheck).mock.calls.map((c) => c[1])).toEqual(['JP 02']);
        expect(runner.unlockRunOf('JP 02')?.state).toBe('done');
    });

    it('retries asked for while a restore settles are all checked once it does', async () => {
        const held = await stopWithRestoreHeld();
        runner.startUnlockCheck(['JP 02'], { only: ['chatgpt'] });
        runner.startUnlockCheck(['JP 02'], { only: ['claude'] });
        vi.mocked(api.unlockCheck).mockClear();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        held.answer({ id: adapter });
        select = async () => {};
        held.release();
        await held.stopping;
        await settle();
        await settle();
        const calls = vi.mocked(api.unlockCheck).mock.calls;
        expect(calls.map((c) => c[1])).toEqual(['JP 02', 'JP 02']);
        expect(calls.flatMap((c) => c[3]).sort()).toEqual(['chatgpt', 'claude']);
    });

    it('a reset stops the restore read of a stopped run: a new check does not wait for it', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        // A second run is held in its answer, then stopped while its
        // restore read hangs until something aborts it.
        /** @type {(e: Error) => void} */
        let cancelled = () => {};
        check = () => new Promise((_r, reject) => { cancelled = reject; });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle0(5);
        vi.mocked(api.getProxyRecord).mockImplementation((_name, signal) => new Promise((_r, reject) => {
            signal?.addEventListener('abort', () => reject(new Error('aborted')));
        }));
        void runner.cancelUnlockCheck();
        cancelled(new Error('cancelled'));
        await settle0(5);
        runner.resetUnlockResults();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        check = async (_p, leaf, _g, only) => [{ id: only[0], name: only[0], verdict: 'available', leaf }];
        runner.startUnlockCheck(['JP 02'], { only: ['chatgpt'] });
        await settle0(20);
        expect(runner.unlockRunOf('JP 02')?.state).toBe('done');
    });

    it('the speed test is watched before the node is selected', async () => {
        /** @type {number[]} */
        const listening = [];
        select = async () => { listening.push(speedListeners.size); };
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(listening).toEqual([1]);
    });

    it('a full rerun cut off by a speed test keeps the earlier rows it did not reach', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude', 'gemini'] });
        await settle();
        const first = runner.unlockRunOf('JP 01')?.checkedAt;
        let n = 0;
        /** @type {(() => void)[]} */
        const cut = [];
        check = (_p, leaf, _g, only) => {
            if (++n === 1) return Promise.resolve([{ id: only[0], verdict: 'restricted', leaf }]);
            return new Promise((_r, reject) => { cut.push(() => reject(new Error('cancelled'))); });
        };
        // A full rerun: every service, while the earlier run checked three.
        runner.startUnlockCheck(['JP 01']);
        await settle0(10);
        speedTestRunning = true;
        for (const fn of speedListeners) fn();
        for (const fn of cut) fn();
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.error).toBe('busy');
        const states = [...(run?.items.values() ?? [])].map((i) => [i.id, i.state, i.result?.verdict]);
        expect(states.filter(([, s]) => s === 'failed')).toEqual([]);
        // One confirmed new answer; the rows it never reached keep the earlier verdict.
        expect(states.filter(([, , v]) => v === 'restricted').length).toBe(1);
        expect(states.filter(([, , v]) => v === 'available').length).toBe(2);
        expect(run?.checkedAt).toBe(first);
    });

    it('Stop does not put back earlier results of a queued node now on another adapter', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await new Promise((r) => setTimeout(r, 0));
        adapter = 'adapter-2';
        await runner.cancelUnlockCheck();
        release();
        await settle();
        const b = runner.unlockRunOf('JP 02');
        expect(b?.state).toBe('cancelled');
        expect(b?.items.get('chatgpt')?.result).toBeUndefined();
    });

    it('a snapshot naming another adapter retires a queued full rerun\'s saved results', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        runner.reconcileUnlockResults({ 'JP 02': { id: 'adapter-2' } });
        // The queued check itself stays.
        expect(runner.queuedUnlockLeaves()).toEqual(['JP 02']);
        // Even if the adapter read would show the old id again, nothing is put back.
        await runner.cancelUnlockCheck();
        release();
        await settle();
        expect(runner.unlockRunOf('JP 02')?.items.get('chatgpt')?.result).toBeUndefined();
    });

    it('a queued retry whose kept rows a snapshot shows were replaced shows none of them', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01']);
        runner.retryService('JP 02', 'claude');
        await new Promise((r) => setTimeout(r, 0));
        runner.reconcileUnlockResults({ 'JP 02': { id: 'adapter-2' } });
        const b = runner.unlockRunOf('JP 02');
        expect(runner.queuedUnlockLeaves()).toEqual(['JP 02']);
        expect(b?.items.get('chatgpt')?.state).toBe('queued');
        expect(b?.items.get('chatgpt')?.result).toBeUndefined();
        adapter = 'adapter-2';
        select = async () => {};
        release();
        await settle();
        expect(vi.mocked(api.unlockCheck).mock.calls.filter((c) => c[1] === 'JP 02').map((c) => c[3][0]).sort()).toEqual(['chatgpt', 'chatgpt', 'claude', 'claude']);
    });

    it('a check turned away by a running speed test keeps the earlier results', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        await settle();
        speedTestRunning = true;
        vi.mocked(api.unlockCheck).mockClear();
        runner.startUnlockCheck(['JP 01']);
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.error).toBe('busy');
        expect([...(run?.items.keys() ?? [])]).toEqual(['chatgpt', 'claude']);
        expect(run?.items.get('chatgpt')?.state).toBe('done');
        expect(run?.items.get('chatgpt')?.result?.verdict).toBe('available');
        expect(run?.nodeId).toBe('adapter-1');
        expect(api.unlockCheck).not.toHaveBeenCalled();
    });

    it('a check started right after a reset reads its generation after the reset\'s Stop lands', async () => {
        /** @type {() => void} */
        let land = () => {};
        let gen = 7;
        vi.mocked(api.cancelUnlockChecks).mockImplementationOnce(() => new Promise((r) => { land = () => { gen = 8; r(undefined); }; }));
        vi.mocked(api.unlockCheckGeneration).mockImplementation(async () => gen);
        /** @type {() => void} */
        let release = () => {};
        check = (_p, leaf, _g, only) => new Promise((r) => { release = () => r([{ id: only[0], leaf }]); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await new Promise((r) => setTimeout(r, 0));
        runner.resetUnlockResults();
        release();
        runner.startUnlockCheck(['JP 02'], { only: ['chatgpt'] });
        check = async (_p, leaf, _g, only) => [{ id: only[0], verdict: 'available', leaf }];
        await new Promise((r) => setTimeout(r, 0));
        land();
        await settle();
        const calls = vi.mocked(api.unlockCheck).mock.calls.filter((c) => c[1] === 'JP 02');
        expect(calls.map((c) => c[4])).toEqual([8]);
    });

    it('a speed test found by the late check keeps the earlier results', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        vi.mocked(api.unlockCheck).mockClear();
        // The speed test starts while the rerun waits for its setup calls.
        vi.mocked(api.speedTestPort).mockImplementation(async () => { speedTestRunning = true; return 51000; });
        runner.startUnlockCheck(['JP 01']);
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.error).toBe('busy');
        expect([...(run?.items.keys() ?? [])]).toEqual(['chatgpt']);
        expect(run?.items.get('chatgpt')?.result?.verdict).toBe('available');
        expect(api.unlockCheck).not.toHaveBeenCalled();
    });

    it('a speed test started during the run stops the checks in flight at once', async () => {
        /** @type {() => void} */
        let release = () => {};
        check = (_p, leaf, _g, only) => new Promise((r) => { release = () => r([{ id: only[0], leaf }]); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await new Promise((r) => setTimeout(r, 0));
        await new Promise((r) => setTimeout(r, 0));
        speedTestRunning = true;
        expect(speedListeners.size).toBe(1);
        for (const fn of speedListeners) fn();
        await new Promise((r) => setTimeout(r, 0));
        expect(api.cancelUnlockChecks).toHaveBeenCalled();
        release();
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.error).toBe('busy');
        expect(run?.items.get('chatgpt')?.state).toBe('cancelled');
    });

    it('withholds the results when the final adapter check cannot be read', async () => {
        let reads = 0;
        vi.mocked(api.getProxyRecord).mockImplementation(async () => {
            reads++;
            if (reads > 1) throw new Error('timeout');
            return { id: adapter };
        });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).toBe('error');
        expect(run?.error).toBe('identity');
        expect(run?.items.get('chatgpt')?.result).toBeUndefined();
    });

    it('Stop aborts the adapter read and does not retry it', async () => {
        /** @type {AbortSignal | undefined} */
        let seen;
        vi.mocked(api.getProxyRecord).mockImplementation((_leaf, signal) => new Promise((_r, reject) => {
            seen = signal;
            signal?.addEventListener('abort', () => reject(new DOMException('cancelled', 'AbortError')));
        }));
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        for (let i = 0; i < 5 && !seen; i++) await new Promise((r) => setTimeout(r, 0));
        await runner.cancelUnlockCheck();
        await settle();
        expect(seen?.aborted).toBe(true);
        expect(api.getProxyRecord).toHaveBeenCalledTimes(1);
        expect(runner.unlockRunOf('JP 01')?.state).toBe('cancelled');
        expect(api.unlockCheck).not.toHaveBeenCalled();
    });

    it('a speed test during the adapter read cuts it short, without a retry', async () => {
        /** @type {AbortSignal | undefined} */
        let seen;
        vi.mocked(api.getProxyRecord).mockImplementation((_leaf, signal) => new Promise((_r, reject) => {
            seen = signal;
            signal?.addEventListener('abort', () => reject(new DOMException('cancelled', 'AbortError')));
        }));
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        for (let i = 0; i < 5 && !seen; i++) await new Promise((r) => setTimeout(r, 0));
        speedTestRunning = true;
        for (const fn of speedListeners) fn();
        await settle();
        expect(seen?.aborted).toBe(true);
        expect(api.getProxyRecord).toHaveBeenCalledTimes(1);
        expect(runner.unlockRunOf('JP 01')?.error).toBe('busy');
        expect(api.unlockCheck).not.toHaveBeenCalled();
    });

    it('a speed test during the confirming read cuts it short, without a retry', async () => {
        /** @type {AbortSignal | undefined} */
        let seen;
        let reads = 0;
        vi.mocked(api.getProxyRecord).mockImplementation((_leaf, signal) => {
            reads++;
            if (reads !== 2) return Promise.resolve({ id: adapter });
            // The confirming read never settles on its own.
            return new Promise((_r, reject) => {
                seen = signal;
                signal?.addEventListener('abort', () => reject(new DOMException('cancelled', 'AbortError')));
            });
        });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        for (let i = 0; i < 10 && !seen; i++) await new Promise((r) => setTimeout(r, 0));
        expect(seen).toBeDefined();
        speedTestRunning = true;
        for (const fn of speedListeners) fn();
        await settle();
        expect(seen?.aborted).toBe(true);
        // No second confirming read after the interruption.
        expect(reads).toBe(2);
        expect(runner.unlockRunOf('JP 01')?.error).toBe('busy');
        expect(runner.isUnlockBusy()).toBe(false);
    });

    it('drops the run when the final record no longer carries an id', async () => {
        let reads = 0;
        vi.mocked(api.getProxyRecord).mockImplementation(async () => (++reads > 1 ? { name: 'JP 01' } : { id: adapter }));
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        // As a provider snapshot without the id would: nothing of it stays.
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('a confirmed row goes as soon as a later read finds another adapter', async () => {
        /** @type {Record<string, () => void>} */
        const release = {};
        check = (_p, leaf, _g, only) => new Promise((r) => { release[only[0]] = () => r([{ id: only[0], name: only[0], verdict: 'available', leaf }]); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude', 'gemini'] });
        for (let i = 0; i < 10 && !(release.chatgpt && release.claude && release.gemini); i++) await settle0(1);
        release.chatgpt();
        await settle0(5);
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.result).toBeTruthy();
        // The provider replaced the node while Claude and Gemini are still
        // being checked.
        adapter = 'adapter-2';
        /** @type {(string | null)[]} */
        const changes = [];
        const off = runner.onUnlockChange((leaf) => changes.push(leaf));
        release.claude();
        await settle0(5);
        // Gone already, with Gemini's request still pending: the run does not
        // wait for its checks to drain before dropping the rows.
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
        expect(changes).toContain('JP 01');
        off();
        release.gemini();
        await settle();
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('a check requested while a replaced run drains queues behind it', async () => {
        /** @type {Record<string, () => void>} */
        const release = {};
        check = (_p, leaf, _g, only) => new Promise((r) => { release[only[0]] = () => r([{ id: only[0], name: only[0], verdict: 'available', leaf }]); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        for (let i = 0; i < 10 && !(release.chatgpt && release.claude); i++) await settle0(1);
        // Replaced while Claude is still pending: the rows go at once.
        adapter = 'adapter-2';
        release.chatgpt();
        await settle0(5);
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
        // Opened again before the old run drains: the request is kept.
        runner.startUnlockCheck(['JP 01'], { only: ['gemini'] });
        expect(runner.unlockRunOf('JP 01')?.state).toBe('queued');
        release.claude();
        for (let i = 0; i < 20 && !release.gemini; i++) await settle0(1);
        release.gemini();
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).toBe('done');
        expect(run?.nodeId).toBe('adapter-2');
        expect(run?.items.get('gemini')?.state).toBe('done');
    });

    it('a check reopened while a stopped run drains is never put back as running', async () => {
        /** @type {Record<string, () => void>} */
        const release = {};
        check = (_p, leaf, _g, only) => new Promise((r) => { release[only[0]] = () => r([{ id: only[0], name: only[0], verdict: 'available', leaf }]); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        for (let i = 0; i < 10 && !(release.chatgpt && release.claude); i++) await settle0(1);
        release.chatgpt();
        await settle0(5);
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.state).toBe('done');
        // Stop, then open the node again while the stopped run still drains,
        // then Stop again before the new run is reached.
        const stopped = runner.cancelUnlockCheck();
        runner.startUnlockCheck(['JP 01'], { only: ['gemini'] });
        expect(runner.unlockRunOf('JP 01')?.state).toBe('queued');
        const again = runner.cancelUnlockCheck();
        release.claude();
        await Promise.all([stopped, again]);
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).not.toBe('running');
        expect(run?.state).not.toBe('queued');
        expect([...(run?.items.values() ?? [])].every((item) => item.state !== 'running' && item.state !== 'queued')).toBe(true);
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.state).toBe('done');
    });

    it('Stop drops the confirmed rows when the read at the stop finds another adapter', async () => {
        /** @type {Record<string, () => void>} */
        const release = {};
        check = (_p, leaf, _g, only) => new Promise((r) => { release[only[0]] = () => r([{ id: only[0], name: only[0], verdict: 'available', leaf }]); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        for (let i = 0; i < 10 && !(release.chatgpt && release.claude); i++) await settle0(1);
        release.chatgpt();
        await settle0(5);
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.result).toBeTruthy();
        // Replaced before Claude answers; then the user presses Stop.
        adapter = 'adapter-2';
        await runner.cancelUnlockCheck();
        release.claude();
        await settle();
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('Stop keeps the confirmed rows while the node is still their adapter', async () => {
        /** @type {Record<string, () => void>} */
        const release = {};
        check = (_p, leaf, _g, only) => new Promise((r) => { release[only[0]] = () => r([{ id: only[0], name: only[0], verdict: 'available', leaf }]); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        for (let i = 0; i < 10 && !(release.chatgpt && release.claude); i++) await settle0(1);
        release.chatgpt();
        await settle0(5);
        await runner.cancelUnlockCheck();
        release.claude();
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).toBe('cancelled');
        expect(run?.items.get('chatgpt')?.state).toBe('done');
    });

    it('selects the node with the run\'s unlock generation, so a Stop reaches a pending selection', async () => {
        vi.mocked(api.selectSpeedTestNode).mockClear();
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(api.selectSpeedTestNode).toHaveBeenCalledWith('JP 01', 3, null, 7);
    });

    it('a Stop the IPC did not deliver is sent once more', async () => {
        vi.mocked(api.cancelUnlockChecks)
            .mockImplementationOnce(async () => { throw new Error('ipc down'); })
            .mockImplementationOnce(async () => {});
        await runner.cancelUnlockCheck();
        expect(api.cancelUnlockChecks).toHaveBeenCalledTimes(2);
    });

    it('a retry after a stopped first run dates nothing as a whole-node check', async () => {
        /** @type {(() => void)[]} */
        const release = [];
        check = (_p, leaf, _g, only) => new Promise((r) => { release.push(() => r([{ id: only[0], name: only[0], verdict: 'available', leaf }])); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude'] });
        for (let i = 0; i < 10 && release.length < 2; i++) await settle0(1);
        expect(release.length).toBe(2);
        const stopping = runner.cancelUnlockCheck();
        for (const r of release) r();
        await stopping;
        await settle();
        const stopped = runner.unlockRunOf('JP 01');
        expect(stopped?.idRead).toBe(true);
        expect(stopped?.checkedAt).toBeUndefined();
        check = async (_p, leaf, _g, only) => [{ id: only[0], name: only[0], verdict: 'available', leaf }];
        runner.retryService('JP 01', 'claude');
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.items.get('claude')?.state).toBe('done');
        expect(run?.checkedAt).toBeUndefined();
    });

    it('Stop reads the adapter again before putting earlier results back', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.result).toBeTruthy();
        // The rerun reads adapter-1, then the node is replaced before Stop.
        /** @type {() => void} */
        let release = () => {};
        check = (_p, leaf, _g, only) => new Promise((r) => { release = () => r([{ id: only[0], verdict: 'available', leaf }]); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        for (let i = 0; i < 20 && vi.mocked(api.unlockCheck).mock.calls.length < 2; i++) await new Promise((r) => setTimeout(r, 0));
        adapter = 'adapter-2';
        await runner.cancelUnlockCheck();
        release();
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.state).toBe('cancelled');
        expect(run?.items.get('chatgpt')?.result).toBeUndefined();
    });

    it('Stop keeps the earlier results of a queued node that was never reached', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        expect(runner.unlockRunOf('JP 02')?.state).toBe('done');
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await new Promise((r) => setTimeout(r, 0));
        await runner.cancelUnlockCheck();
        release();
        await settle();
        const b = runner.unlockRunOf('JP 02');
        expect(b?.state).toBe('done');
        expect(b?.items.get('chatgpt')?.state).toBe('done');
        expect(b?.items.get('chatgpt')?.result).toBeTruthy();
    });

    it('retrying one service of a node stopped before it was reached checks just that service', async () => {
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        await runner.cancelUnlockCheck();
        release();
        await settle();
        expect(runner.unlockRunOf('JP 02')?.idRead).toBe(false);
        select = async () => {};
        vi.mocked(api.unlockCheck).mockClear();
        runner.retryService('JP 02', 'claude');
        await settle();
        expect(vi.mocked(api.unlockCheck).mock.calls.map((c) => c[3])).toEqual([['claude']]);
        const run = runner.unlockRunOf('JP 02');
        expect(run?.items.get('claude')?.state).toBe('done');
        expect(run?.checkedAt).toBeUndefined();
    });

    it('a speed test stops the whole comparison: the nodes still queued are not started', async () => {
        // The speed test starts during JP 01's check and is over before
        // JP 01 gives the group back.
        check = async () => {
            speedTestRunning = true;
            for (const fn of [...speedListeners]) fn();
            speedTestRunning = false;
            throw new Error('cancelled');
        };
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        expect(vi.mocked(api.unlockCheck).mock.calls.map((c) => c[1])).toEqual(['JP 01']);
        expect(runner.unlockRunOf('JP 02')?.error).toBe('busy');
    });

    it('a restore does not put back results after a snapshot named another adapter', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        // A full rerun: the queued node's earlier results wait to be restored.
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        // The restore read sees adapter-1, but a snapshot names adapter-2
        // before it settles.
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementation(() => new Promise((r) => { answer = r; }));
        const stopping = runner.cancelUnlockCheck();
        await new Promise((r) => setTimeout(r, 0));
        runner.reconcileUnlockResults({ 'JP 02': { id: 'adapter-2' } });
        answer({ id: 'adapter-1' });
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        release();
        await stopping;
        await settle();
        expect(runner.unlockRunOf('JP 02')?.items.get('chatgpt')?.result).toBeUndefined();
    });

    it('Stop settles a run still waiting for the group, which then does nothing', async () => {
        /** @type {() => void} */
        let free = () => {};
        groupFree = new Promise((r) => { free = () => r(undefined); });
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle0(5);
        expect(runner.isUnlockBusy()).toBe(true);
        await runner.cancelUnlockCheck();
        await settle();
        expect(runner.isUnlockBusy()).toBe(false);
        expect(runner.unlockRunOf('JP 01')?.state).toBe('cancelled');
        free();
        await settle0(5);
        expect(vi.mocked(api.selectSpeedTestNode)).not.toHaveBeenCalled();
        expect(vi.mocked(api.unlockCheck)).not.toHaveBeenCalled();
    });

    it('a single-service retry keeps the time the node was checked', async () => {
        runner.startUnlockCheck(['JP 01']);
        await settle();
        const first = runner.unlockRunOf('JP 01')?.checkedAt;
        expect(first).toBeTypeOf('number');
        await new Promise((r) => setTimeout(r, 5));
        runner.retryService('JP 01', 'claude');
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.checkedAt).toBe(first);
        expect(run?.finishedAt).toBeGreaterThan(/** @type {number} */ (first));
    });
    it('a cached snapshot drops nothing until a fresh read shows the replacement', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        // The cache still names an older adapter; the node's record is the run's.
        runner.reconcileUnlockResults({ 'JP 01': { id: 'adapter-0' } }, { cached: true });
        await settle0(3);
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.result).toBeTruthy();
        // A replacement the fresh read confirms drops the results.
        adapter = 'adapter-2';
        runner.reconcileUnlockResults({ 'JP 01': { id: 'adapter-2' } }, { cached: true });
        await settle0(3);
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });

    it('a snapshot during an active full rerun keeps the retired results from coming back', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01']);
        await new Promise((r) => setTimeout(r, 0));
        expect(runner.activeUnlockLeaf()).toBe('JP 01');
        runner.reconcileUnlockResults({ 'JP 01': { id: 'adapter-2' } });
        // The restore read would show the old adapter again: nothing is put back.
        const stopping = runner.cancelUnlockCheck();
        release();
        await stopping;
        await settle();
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.result).toBeUndefined();
    });

    it('a retry pressed while a stopped node\'s results are being put back starts from them', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementation(() => new Promise((r) => { answer = r; }));
        const stopping = runner.cancelUnlockCheck();
        await new Promise((r) => setTimeout(r, 0));
        runner.retryService('JP 02', 'claude');
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        answer({ id: 'adapter-1' });
        select = async () => {};
        release();
        await stopping;
        await settle();
        await settle();
        const run = runner.unlockRunOf('JP 02');
        expect(run?.items.get('chatgpt')?.result).toBeTruthy();
        expect(run?.items.get('claude')?.state).toBe('done');
    });

    it('a retry waiting for a restore is dropped by a Stop pressed before the restore ends', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementation(() => new Promise((r) => { answer = r; }));
        const stopping = runner.cancelUnlockCheck();
        await new Promise((r) => setTimeout(r, 0));
        runner.retryService('JP 02', 'claude');
        // A second Stop before the restore settles cancels the deferred retry.
        void runner.cancelUnlockCheck();
        vi.mocked(api.unlockCheck).mockClear();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        answer({ id: 'adapter-1' });
        select = async () => {};
        release();
        await stopping;
        await settle();
        await settle();
        expect(vi.mocked(api.unlockCheck)).not.toHaveBeenCalled();
        expect(runner.unlockRunOf('JP 02')?.items.get('claude')?.state).not.toBe('queued');
        expect(runner.isUnlockBusy()).toBe(false);
    });

    it('a retry waiting for a restore is dropped by a speed test that starts and ends before the restore', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementation(() => new Promise((r) => { answer = r; }));
        const stopping = runner.cancelUnlockCheck();
        await new Promise((r) => setTimeout(r, 0));
        runner.retryService('JP 02', 'claude');
        // The speed test comes and goes while the restore is still reading.
        speedTestRunning = true;
        for (const fn of [...speedListeners]) fn();
        speedTestRunning = false;
        for (const fn of [...speedListeners]) fn();
        vi.mocked(api.unlockCheck).mockClear();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        answer({ id: 'adapter-1' });
        select = async () => {};
        release();
        await stopping;
        await settle();
        await settle();
        expect(vi.mocked(api.unlockCheck)).not.toHaveBeenCalled();
        expect(runner.isUnlockBusy()).toBe(false);
    });

    it('a retry asked for during a speed test is not deferred behind a restore', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementation(() => new Promise((r) => { answer = r; }));
        const stopping = runner.cancelUnlockCheck();
        await new Promise((r) => setTimeout(r, 0));
        // The speed test is already running when the retry is asked for,
        // and ends before the restore settles.
        speedTestRunning = true;
        runner.retryService('JP 02', 'claude');
        speedTestRunning = false;
        for (const fn of [...speedListeners]) fn();
        vi.mocked(api.unlockCheck).mockClear();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        answer({ id: 'adapter-1' });
        select = async () => {};
        release();
        await stopping;
        await settle();
        await settle();
        expect(vi.mocked(api.unlockCheck)).not.toHaveBeenCalled();
        expect(runner.isUnlockBusy()).toBe(false);
    });

    it('a retry waiting for a restore is dropped when the node is forgotten', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01', 'JP 02']);
        await new Promise((r) => setTimeout(r, 0));
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementation(() => new Promise((r) => { answer = r; }));
        const stopping = runner.cancelUnlockCheck();
        await new Promise((r) => setTimeout(r, 0));
        runner.retryService('JP 02', 'claude');
        expect(runner.forgetUnlockNode('JP 02')).toBe(true);
        vi.mocked(api.unlockCheck).mockClear();
        vi.mocked(api.getProxyRecord).mockImplementation(async () => ({ id: adapter }));
        answer({ id: 'adapter-1' });
        select = async () => {};
        release();
        await stopping;
        await settle();
        await settle();
        expect(vi.mocked(api.unlockCheck).mock.calls.filter((c) => c[1] === 'JP 02')).toEqual([]);
        expect(runner.isUnlockBusy()).toBe(false);
    });

    it('a retry of a node still queued joins its queued run', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {() => void} */
        let free = () => {};
        groupFree = new Promise((r) => { free = () => r(undefined); });
        runner.retryService('JP 01', 'chatgpt');
        runner.retryService('JP 02', 'chatgpt');
        runner.retryService('JP 02', 'claude');
        const queued = runner.unlockRunOf('JP 02');
        expect(queued?.items.get('chatgpt')?.state).toBe('queued');
        expect(queued?.items.get('claude')?.state).toBe('queued');
        vi.mocked(api.unlockCheck).mockClear();
        free();
        await settle();
        const asked = vi.mocked(api.unlockCheck).mock.calls.filter((c) => c[1] === 'JP 02').map((c) => c[3][0]).sort();
        expect(asked).toEqual(['chatgpt', 'claude']);
    });

    it('a whole-node check of a node queued for a retry checks the whole node', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt', 'claude'] });
        await settle();
        /** @type {() => void} */
        let free = () => {};
        groupFree = new Promise((r) => { free = () => r(undefined); });
        runner.retryService('JP 01', 'chatgpt');
        runner.retryService('JP 02', 'chatgpt');
        runner.startUnlockCheck(['JP 02']);
        const queued = runner.unlockRunOf('JP 02');
        expect([...(queued?.items.values() ?? [])].every((i) => i.state === 'queued')).toBe(true);
        expect(queued?.items.size).toBe(SERVICES.length);
        vi.mocked(api.unlockCheck).mockClear();
        free();
        await settle();
        const asked = vi.mocked(api.unlockCheck).mock.calls.filter((c) => c[1] === 'JP 02').map((c) => c[3][0]).sort();
        expect(asked).toEqual(SERVICES.map((s) => s.id).sort());
        expect(runner.unlockRunOf('JP 02')?.checkedAt).toBeTypeOf('number');
    });

    it('a whole-node check where every request failed does not date the node', async () => {
        check = async () => { throw new Error('ipc down'); };
        runner.startUnlockCheck(['JP 01']);
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect([...(run?.items.values() ?? [])].every((i) => i.state === 'failed')).toBe(true);
        expect(run?.checkedAt).toBeUndefined();
    });

    it('a run for a few services never dates the node as a whole-node check', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        expect(runner.unlockRunOf('JP 01')?.checkedAt).toBeUndefined();
        runner.retryService('JP 01', 'chatgpt');
        await settle();
        const run = runner.unlockRunOf('JP 01');
        expect(run?.items.get('chatgpt')?.state).toBe('done');
        expect(run?.checkedAt).toBeUndefined();
    });

    it('a route that moves under the run stops it instead of failing the services left', async () => {
        let calls = 0;
        check = async (_p, leaf, _g, only) => {
            calls++;
            if (calls === 1) throw new Error('route_moved');
            return [{ id: only[0], leaf }];
        };
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt', 'claude', 'gemini', 'grok', 'cursor', 'windsurf', 'netflix'] });
        await settle();
        const run = runner.unlockRunOf('JP 01');
        const states = [...(run?.items.values() ?? [])].map((i) => i.state);
        expect(states).not.toContain('failed');
        expect(states).toContain('cancelled');
        expect(run?.state).toBe('cancelled');
        expect(run?.checkedAt).toBeUndefined();
        // The first six may already be in flight; nothing is sent after the route moved.
        const asked = vi.mocked(api.unlockCheck).mock.calls.filter((c) => c[1] === 'JP 01').map((c) => c[3][0]);
        expect(asked).not.toContain('netflix');
    });

    it('a cached recheck read overtaken by a newer run applies nothing', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.mocked(api.getProxyRecord).mockImplementationOnce(() => new Promise((r) => { answer = r; }));
        runner.reconcileUnlockResults({ 'JP 01': { id: 'adapter-0' } }, { cached: true });
        await settle0(1);
        // The node is replaced and checked again before the old read lands.
        adapter = 'adapter-2';
        runner.reconcileUnlockResults({ 'JP 01': { id: 'adapter-2' } });
        check = async (_p, leaf, _g, only) => [{ id: only[0], name: only[0], verdict: 'restricted', leaf, run: 'new' }];
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        const fresh = runner.unlockRunOf('JP 01');
        expect(fresh?.nodeId).toBe('adapter-2');
        const result = fresh?.items.get('chatgpt')?.result;
        expect(result).toMatchObject({ run: 'new', verdict: 'restricted' });
        answer({ id: 'adapter-1' });
        await settle0(3);
        // The stale read (adapter-1) neither drops nor replaces the newer run.
        expect(runner.unlockRunOf('JP 01')).toBe(fresh);
        expect(runner.unlockRunOf('JP 01')?.nodeId).toBe('adapter-2');
        expect(runner.unlockRunOf('JP 01')?.items.get('chatgpt')?.result).toBe(result);
    });

    it('a reset makes no restore read for the run it stopped', async () => {
        runner.startUnlockCheck(['JP 01'], { only: ['chatgpt'] });
        await settle();
        /** @type {() => void} */
        let release = () => {};
        select = () => new Promise((r) => { release = () => r(undefined); });
        runner.startUnlockCheck(['JP 01']);
        await new Promise((r) => setTimeout(r, 0));
        vi.mocked(api.getProxyRecord).mockClear();
        runner.resetUnlockResults();
        release();
        await settle();
        expect(vi.mocked(api.getProxyRecord)).not.toHaveBeenCalled();
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
    });
});
