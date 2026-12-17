import { describe, it, expect, vi, beforeEach } from 'vitest';

let speedTestRunning = false;
/** @type {(port: number, leaf: string, gen: number, only: string[], unlockGen: number | null) => Promise<any>} */
let check = async (_p, leaf, _g, only) => [{ id: only[0], name: only[0], verdict: 'available', leaf }];
/** @type {() => Promise<void>} */
let select = async () => {};
let adapter = 'adapter-1';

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
vi.mock('../speed-test.js', () => ({
    withSpeedTestGroup: (/** @type {() => Promise<void>} */ fn) => fn(),
    isSpeedTestRunning: () => speedTestRunning,
}));

const runner = await import('./runner.js');
const api = await import('../../api.js');

/** Resolves once the runner has nothing left to do. */
async function settle() {
    for (let i = 0; i < 50 && runner.isUnlockBusy(); i++) await new Promise((r) => setTimeout(r, 0));
    await new Promise((r) => setTimeout(r, 0));
}

beforeEach(() => {
    runner._resetForTests();
    speedTestRunning = false;
    adapter = 'adapter-1';
    select = async () => {};
    check = async (_p, leaf, _g, only) => [{ id: only[0], name: only[0], verdict: 'available', leaf }];
    vi.mocked(api.unlockCheck).mockClear();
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

    it('a speed test that starts during a run stops it without failing services', async () => {
        let calls = 0;
        check = async (_p, leaf, _g, only) => {
            calls += 1;
            if (calls === 1) {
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
        // Nothing new is started once the speed test runs.
        expect(calls).toBeLessThanOrEqual(6);
    });

    it('drops the results of a node replaced under the same name', async () => {
        runner.startUnlockCheck(['JP 01', 'JP 02'], { only: ['chatgpt'] });
        await settle();
        runner.reconcileUnlockResults({ 'JP 01': { id: 'adapter-1' }, 'JP 02': { id: 'replacement' } });
        expect(runner.unlockRunOf('JP 01')).toBeDefined();
        expect(runner.unlockRunOf('JP 02')).toBeUndefined();
        expect(runner.forgetUnlockNode('JP 01')).toBe(true);
        expect(runner.unlockRunOf('JP 01')).toBeUndefined();
        expect(runner.forgetUnlockNode('JP 01')).toBe(false);
    });
});
