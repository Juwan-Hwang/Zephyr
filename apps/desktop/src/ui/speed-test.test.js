import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const api = vi.hoisted(() => ({
    SPECIAL_PROXY_NAMES: new Set(['DIRECT', 'REJECT', 'REJECT-DROP', 'COMPATIBLE', 'PASS', 'PASS-RULE']),
    testProxy: vi.fn(),
    getProxyRecord: vi.fn(),
    getLatencyTestUrl: vi.fn(),
    abortLatencyTests: vi.fn(),
    speedTestPort: vi.fn(),
    speedTestGeneration: vi.fn(),
    speedTestReadyGeneration: vi.fn(),
    selectSpeedTestNode: vi.fn(),
    speedTestDownload: vi.fn(),
    speedTestCancel: vi.fn(),
    listen: vi.fn(),
    expireProviderSnapshot: vi.fn(),
}));
const settings = vi.hoisted(() => ({ value: /** @type {any} */ ({}) }));

vi.mock('../api.js', () => api);
vi.mock('./cache.js', () => ({ getSettingsCached: vi.fn(async () => settings.value), invalidateProxiesCache: vi.fn() }));
vi.mock('./settings-helpers.js', () => ({ saveSettingsChecked: vi.fn(async () => {}) }));

const st = await import('./speed-test.js');
const { saveSettingsChecked } = await import('./settings-helpers.js');
const { getSettingsCached, invalidateProxiesCache } = await import('./cache.js');

beforeEach(() => {
    vi.clearAllMocks();
    settings.value = {};
    st.clearSpeedResults();
    api.speedTestPort.mockResolvedValue(17999);
    api.speedTestGeneration.mockResolvedValue(0);
    api.speedTestReadyGeneration.mockResolvedValue(0);
    api.getLatencyTestUrl.mockReturnValue('https://latency.example/original');
    api.listen.mockResolvedValue(async () => {});
    api.speedTestCancel.mockReset().mockResolvedValue(undefined);
    api.selectSpeedTestNode.mockResolvedValue(undefined);
    api.testProxy.mockImplementation(async (/** @type {string} */ n) => (n === 'dead' ? -1 : 50));
    api.getProxyRecord.mockReset().mockImplementation(async (name) => ({ type: 'Shadowsocks', id: `${name}-adapter` }));
    api.speedTestDownload.mockReset().mockImplementation(async ({ id }) => ({
        bytes: 1000, elapsedMs: 1000, cancelled: false,
        peakBps: { a: 10 * 1048576, b: 25.04 * 1048576, c: 25.01 * 1048576 }[id] ?? 1048576,
    }));
});

// A case that failed with a run still held (a pending selection or
// download) must not leave the next case "busy".
afterEach(async () => {
    if (st.isSpeedTestRunning()) await st.stopSpeedTest();
});

describe('speed test helpers', () => {
    it('shows MB/s with one decimal', () => {
        expect(st.toMbps(41.24 * 1048576)).toBe(41.2);
        expect(st.toMbps(0)).toBe(0);
    });

    it('reads defaults and only accepts the offered time limits', async () => {
        expect(await st.readSpeedTestSettings()).toMatchObject({ url: st.DEFAULT_SPEED_TEST_URL, maxSecs: 10 });
        settings.value = { speed_test_url: 'https://example.com/f.bin', speed_test_max_secs: 45 };
        const r = await st.readSpeedTestSettings();
        expect(r).toMatchObject({ url: 'https://example.com/f.bin', maxSecs: 10, file: null });
    });

    it('saves the defaults as null so a later default change applies', async () => {
        await st.saveSpeedTestSettings({ url: st.DEFAULT_SPEED_TEST_URL, maxSecs: 10 });
        expect(saveSettingsChecked).toHaveBeenCalledWith({ speed_test_url: null, speed_test_max_secs: null });
        await st.saveSpeedTestSettings({ url: ' https://x.test/a ', maxSecs: 30 });
        expect(saveSettingsChecked).toHaveBeenLastCalledWith({ speed_test_url: 'https://x.test/a', speed_test_max_secs: 30 });
    });

    it('validates custom addresses', () => {
        expect(st.isValidSpeedTestUrl('https://a.b/c')).toBe(true);
        expect(st.isValidSpeedTestUrl('ftp://a.b/c')).toBe(false);
        expect(st.isValidSpeedTestUrl('nope')).toBe(false);
    });

    it('estimates traffic from the file, or the per-node cap for a custom address', () => {
        expect(st.maxTrafficBytes(3, st.SPEED_TEST_FILES[1])).toBe(30 * 1048576);
        expect(st.maxTrafficBytes(3, null)).toBe(3 * st.CUSTOM_MAX_BYTES);
    });
});

describe('startSpeedTest', () => {
    it('retires same-name replacement measurements before display and sorting', async () => {
        await st.startSpeedTest(['a', 'b']);
        st.reconcileSpeedResults({ a: { id: 'a-adapter' }, b: { id: 'replacement' } });
        expect(st.speedOf('a')?.state).toBe('done');
        expect(st.speedOf('b')).toBeUndefined();
        expect(st.sortBySpeed(['b', 'a'])).toEqual(['a', 'b']);
    });

    it('retires a failed download when a provider replaces its node', async () => {
        api.speedTestDownload.mockResolvedValueOnce({ bytes: 0, elapsedMs: 0, cancelled: false, peakBps: 0 });
        await st.startSpeedTest(['a']);
        expect(st.speedOf('a')?.state).toBe('failed');
        st.reconcileSpeedResults({ a: { id: st.speedOf('a')?.nodeId } });
        expect(st.speedOf('a')?.state).toBe('failed');
        st.reconcileSpeedResults({ a: { id: 'replacement' } });
        expect(st.speedOf('a')).toBeUndefined();
    });

    it('keeps a failed download against a record that names no adapter', async () => {
        api.speedTestDownload.mockResolvedValueOnce({ bytes: 0, elapsedMs: 0, cancelled: false, peakBps: 0 });
        await st.startSpeedTest(['a']);
        expect(st.speedOf('a')?.state).toBe('failed');
        st.reconcileSpeedResults({ a: { type: 'Shadowsocks' } });
        expect(st.speedOf('a')).toMatchObject({ state: 'failed', nodeId: 'a-adapter' });
    });

    it('retires a result only by a read begun after it was published', async () => {
        await st.startSpeedTest(['a']);
        const at = /** @type {number} */ (st.speedOf('a')?.at);
        // A read begun before the result may name the adapter it replaced.
        st.reconcileSpeedResults({ a: { id: 'old' } }, null, at);
        expect(st.speedOf('a')?.state).toBe('done');
        st.reconcileSpeedResults({ a: { id: 'replacement' } }, null, at + 1);
        expect(st.speedOf('a')).toBeUndefined();
        // A failure is protected the same way.
        api.speedTestDownload.mockResolvedValueOnce({ bytes: 0, elapsedMs: 0, cancelled: false, peakBps: 0 });
        await st.startSpeedTest(['a']);
        const failedAt = /** @type {number} */ (st.speedOf('a')?.at);
        st.reconcileSpeedResults({ a: { id: 'old' } }, null, failedAt - 1);
        expect(st.speedOf('a')?.state).toBe('failed');
    });

    it('drops the cached node list when a result is published, so no older read retires it', async () => {
        await st.startSpeedTest(['a']);
        expect(st.speedOf('a')?.state).toBe('done');
        expect(invalidateProxiesCache).toHaveBeenCalled();
        // A provider request begun before the result is not joined by the next read either.
        expect(api.expireProviderSnapshot).toHaveBeenCalled();
    });

    it('discards a measurement when the adapter changes during the download', async () => {
        api.speedTestDownload.mockImplementationOnce(async () => {
            api.getProxyRecord.mockResolvedValue({ type: 'Shadowsocks', id: 'replacement' });
            return { bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 };
        });
        expect(await st.startSpeedTest(['a'])).toBe('done');
        expect(st.speedOf('a')).toBeUndefined();
    });

    it.each([false, true])('restores only the adapter still identified when Stop interrupts selection (changed=%s)', async (changed) => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        if (changed) api.getProxyRecord.mockResolvedValue({ type: 'Shadowsocks', id: 'replacement' });
        let selected;
        api.selectSpeedTestNode.mockImplementationOnce(() => new Promise((resolve) => { selected = resolve; }));
        const running = st.startSpeedTest(['a']);
        try {
            await vi.waitFor(() => expect(selected).toBeTypeOf('function'));
            await st.stopSpeedTest();
            expect(await running).toBe('stopped');
            expect(st.speedOf('a')).toEqual(changed ? undefined : previous);
        } finally {
            selected?.();
            if (st.isSpeedTestRunning()) await st.stopSpeedTest();
            await running;
            await st.withSpeedTestGroup(async () => {});
        }
    });

    it('checks the adapter after a replacement during final generation confirmation', async () => {
        await st.startSpeedTest(['a']);
        api.speedTestDownload.mockImplementationOnce(async () => {
            api.speedTestGeneration.mockImplementationOnce(async () => {
                api.getProxyRecord.mockResolvedValue({ type: 'Shadowsocks', id: 'replacement' });
                return 0;
            });
            return { bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 };
        });
        expect(await st.startSpeedTest(['a'])).toBe('done');
        expect(st.speedOf('a')).toBeUndefined();
    });

    it('discards a failed download when the adapter changes during it, but keeps it when the identity is unreadable', async () => {
        api.speedTestDownload.mockImplementationOnce(async () => {
            api.getProxyRecord.mockResolvedValueOnce({ type: 'Shadowsocks', id: 'replacement' });
            return { bytes: 0, elapsedMs: 0, cancelled: false, peakBps: 0 };
        });
        expect(await st.startSpeedTest(['a'])).toBe('done');
        expect(st.speedOf('a')).toBeUndefined();
        // The core itself may be what failed: the failure still shows.
        api.speedTestDownload.mockImplementationOnce(async () => {
            api.getProxyRecord.mockRejectedValueOnce(new Error('controller unavailable'));
            throw new Error('download failed');
        });
        expect(await st.startSpeedTest(['a'])).toBe('done');
        expect(st.speedOf('a')).toMatchObject({ state: 'failed', nodeId: 'a-adapter' });
    });

    it.each([false, true])('checks the generation again when a failure\'s identity read fails (reload=%s)', async (reload) => {
        api.speedTestDownload.mockImplementationOnce(async () => {
            api.getProxyRecord.mockImplementationOnce(async () => {
                if (reload) api.speedTestGeneration.mockResolvedValue(1);
                throw new Error('controller unavailable');
            });
            return { bytes: 0, elapsedMs: 0, cancelled: false, peakBps: 0 };
        });
        const outcome = await st.startSpeedTest(['a']);
        if (reload) {
            expect(outcome).toBe('stopped');
            expect(st.speedOf('a')).toBeUndefined();
        } else {
            expect(outcome).toBe('done');
            expect(st.speedOf('a')).toMatchObject({ state: 'failed', nodeId: 'a-adapter' });
        }
        expect(st.isSpeedTestRunning()).toBe(false);
    });

    it('retires a result by a cached provider record only when the cache read it after the result', async () => {
        await st.startSpeedTest(['a']);
        const at = /** @type {number} */ (st.speedOf('a')?.at);
        expect(typeof at).toBe('number');
        // Cached before the result: it may name the adapter the test was taken after.
        st.reconcileSpeedResults({}, { records: { a: { id: 'old' } }, fetchedAt: at - 1 });
        expect(st.speedOf('a')?.state).toBe('done');
        // Cached after it, naming the same adapter: kept.
        st.reconcileSpeedResults({}, { records: { a: { id: 'a-adapter' } }, fetchedAt: at + 1 });
        expect(st.speedOf('a')?.state).toBe('done');
        // Cached after it, naming another adapter: the provider replaced the node.
        st.reconcileSpeedResults({}, { records: { a: { id: 'replacement' } }, fetchedAt: at + 1 });
        expect(st.speedOf('a')).toBeUndefined();
    });

    it('does not publish a measurement whose final adapter identity cannot be read', async () => {
        api.speedTestDownload.mockImplementationOnce(async () => {
            api.getProxyRecord.mockRejectedValueOnce(new Error('controller unavailable'));
            return { bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 };
        });
        expect(await st.startSpeedTest(['a'])).toBe('done');
        expect(st.speedOf('a')).toBeUndefined();
    });

    it('does not carry an unidentified measurement across a provider snapshot', async () => {
        api.getProxyRecord.mockResolvedValue({ type: 'Shadowsocks' });
        await st.startSpeedTest(['a']);
        expect(st.speedOf('a')?.state).toBe('done');
        st.reconcileSpeedResults({ a: { type: 'Shadowsocks' } });
        expect(st.speedOf('a')).toBeUndefined();
    });

    it('does not restore an old measurement after its adapter is replaced during a retest', async () => {
        await st.startSpeedTest(['a']);
        let finish;
        api.speedTestDownload.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const running = st.startSpeedTest(['a']);
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            st.reconcileSpeedResults({ a: { id: 'replacement' } });
            expect(await running).toBe('stopped');
            expect(st.speedOf('a')).toBeUndefined();
        } finally {
            finish?.({ bytes: 0, elapsedMs: 0, cancelled: true, peakBps: 0 });
            if (st.isSpeedTestRunning()) await st.stopSpeedTest();
            await running;
            await st.withSpeedTestGroup(async () => {});
        }
    });

    it('discards a successful native download if its generation retires before publication', async () => {
        api.speedTestDownload.mockImplementationOnce(async () => {
            api.speedTestGeneration.mockResolvedValue(1);
            return { bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 };
        });
        expect(await st.startSpeedTest(['a'])).toBe('stopped');
        expect(st.speedOf('a')?.state).not.toBe('done');
        expect(st.isSpeedTestRunning()).toBe(false);
    });

    it.each([false, true])('checks generation before publishing a zero-byte download (changed=%s)', async (changed) => {
        api.speedTestDownload.mockImplementationOnce(async () => {
            if (changed) api.speedTestGeneration.mockResolvedValue(1);
            return { bytes: 0, elapsedMs: 1000, cancelled: false, peakBps: 0 };
        });
        const outcome = await st.startSpeedTest(['a']);
        if (changed) {
            expect(outcome).toBe('stopped');
            expect(st.speedOf('a')).toBeUndefined();
        } else {
            expect(st.speedOf('a')?.state).toBe('failed');
        }
        expect(st.isSpeedTestRunning()).toBe(false);
    });

    it('does not publish a skipped node from a retired generation', async () => {
        api.getProxyRecord.mockImplementationOnce(async () => {
            api.speedTestGeneration.mockResolvedValue(1);
            return { type: 'Selector', all: [] };
        });
        expect(await st.startSpeedTest(['a'])).toBe('stopped');
        expect(st.speedOf('a')).toBeUndefined();
        expect(api.speedTestDownload).not.toHaveBeenCalled();
    });
    it('identifies the active node on periodic progress without requesting a full repaint', async () => {
        vi.useFakeTimers();
        let finish = (/** @type {any} */ _result) => {};
        api.speedTestDownload.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const changed = vi.fn();
        const unsubscribe = st.onSpeedTestChange(changed);
        const running = st.startSpeedTest(['a']);
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(api.speedTestDownload).toHaveBeenCalledOnce();
            changed.mockClear();
            await vi.advanceTimersByTimeAsync(250);
            expect(changed.mock.calls).toEqual([['a']]);
            finish({ bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 });
            expect(await running).toBe('done');
            expect(changed).toHaveBeenLastCalledWith(undefined);
        } finally {
            await st.stopSpeedTest();
            finish({ bytes: 0, elapsedMs: 0, cancelled: true, peakBps: 0 });
            await st.withSpeedTestGroup(async () => {});
            unsubscribe();
            vi.useRealTimers();
        }
    });

    it.each([1, null])('sends no probes when readiness changes during setup: %s', async (ready) => {
        if (ready === null) api.speedTestReadyGeneration.mockRejectedValueOnce(new Error('reload active'));
        else api.speedTestReadyGeneration.mockResolvedValueOnce(ready);
        expect(await st.startSpeedTest(['a'])).toBe(ready === null ? 'unavailable' : 'stopped');
        expect(api.abortLatencyTests).not.toHaveBeenCalled();
        expect(api.testProxy).not.toHaveBeenCalled();
        expect(api.speedTestDownload).not.toHaveBeenCalled();
        expect(st.isSpeedTestRunning()).toBe(false);
    });
    it('reports unavailable when the initial native generation cannot be read', async () => {
        api.speedTestGeneration.mockRejectedValueOnce(new Error('IPC unavailable'));
        expect(await st.startSpeedTest(['a'])).toBe('unavailable');
        expect(st.isSpeedTestRunning()).toBe(false);
        expect(api.speedTestDownload).not.toHaveBeenCalled();
    });
    it('restores the prior speed when Stop interrupts generation confirmation after a failed precheck', async () => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        let release = (/** @type {number} */ _value) => {};
        api.speedTestGeneration.mockClear().mockResolvedValueOnce(0)
            .mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }));
        api.testProxy.mockResolvedValueOnce(-1);
        const running = st.startSpeedTest(['a']);
        try {
            await vi.waitFor(() => expect(api.speedTestGeneration).toHaveBeenCalledTimes(2));
            expect(st.speedOf('a')?.state).toBe('waiting');
            await st.stopSpeedTest();
            expect(await running).toBe('stopped');
            expect(st.speedOf('a')).toEqual(previous);
        } finally { release(0); }
    });
    it.each([false, true])('keeps an earlier skipped result when setup cannot finish (stop=%s)', async (stop) => {
        await st.startSpeedTest(['dead']);
        const previous = st.speedOf('dead');
        expect(previous).toEqual({ state: 'skipped' });
        api.speedTestPort.mockClear();
        let release = () => {};
        api.speedTestPort.mockImplementationOnce(() => stop
            ? new Promise((resolve) => { release = () => resolve(17999); }) : Promise.resolve(null));
        const pending = st.startSpeedTest(['dead']);
        try {
            if (stop) {
                await vi.waitFor(() => expect(api.speedTestPort).toHaveBeenCalledOnce());
                await st.stopSpeedTest();
            }
            expect(await pending).toBe(stop ? 'stopped' : 'unavailable');
            expect(st.speedOf('dead')).toEqual(previous);
        } finally { release(); }
    });
    it.each([{ type: 'Direct' }, {}])('does not select an unconfirmed proxy outbound: %j', async (record) => {
        api.getProxyRecord.mockResolvedValueOnce(record);
        await st.startSpeedTest(['custom-name']);
        expect(api.selectSpeedTestNode).not.toHaveBeenCalled();
        expect(api.speedTestDownload).not.toHaveBeenCalled();
        expect(st.speedOf('custom-name')?.state).toBe('skipped');
    });
    it('continues after progress registration times out and removes a late listener', async () => {
        vi.useFakeTimers();
        /** @type {(unlisten: () => Promise<void>) => void} */
        let finishListening = () => {};
        const unlisten = vi.fn(async () => {});
        api.listen.mockImplementationOnce(() => new Promise((resolve) => { finishListening = resolve; }));
        try {
            const running = st.startSpeedTest(['a']);
            await vi.advanceTimersByTimeAsync(3001);
            await expect(running).resolves.toBe('done');
            expect(api.speedTestDownload).toHaveBeenCalledOnce();
            finishListening(unlisten);
            await vi.advanceTimersByTimeAsync(0);
            expect(unlisten).toHaveBeenCalledOnce();
        } finally {
            vi.useRealTimers();
        }
    });

    it('restores the previous result and disposes a listener acquired after Stop during setup', async () => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        vi.useFakeTimers();
        let finishListening;
        const unlisten = vi.fn(async () => {});
        api.listen.mockImplementationOnce(() => new Promise((resolve) => { finishListening = resolve; }));
        api.testProxy.mockClear();
        api.speedTestDownload.mockClear();
        const running = st.startSpeedTest(['a']);
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(finishListening).toBeTypeOf('function');
            expect(st.speedOf('a')?.state).toBe('waiting');
            await st.stopSpeedTest();
            expect(await running).toBe('stopped');
            expect(st.speedOf('a')).toEqual(previous);
            finishListening(unlisten);
            await vi.advanceTimersByTimeAsync(0);
            expect(unlisten).toHaveBeenCalledOnce();
            expect(api.testProxy).not.toHaveBeenCalled();
            expect(api.speedTestDownload).not.toHaveBeenCalled();
        } finally {
            finishListening?.(unlisten);
            if (st.isSpeedTestRunning()) await st.stopSpeedTest();
            await running;
            vi.useRealTimers();
        }
    });

    it('keeps a late progress listener while the same download is still running', async () => {
        vi.useFakeTimers();
        let finishListening;
        let progress;
        let finishDownload;
        const unlisten = vi.fn(async () => {});
        api.listen.mockImplementationOnce((_event, handler) => {
            progress = handler;
            return new Promise((resolve) => { finishListening = resolve; });
        });
        api.speedTestDownload.mockImplementationOnce(() => new Promise((resolve) => { finishDownload = resolve; }));
        const running = st.startSpeedTest(['a']);
        try {
            await vi.advanceTimersByTimeAsync(3001);
            expect(finishDownload).toBeTypeOf('function');
            finishListening(unlisten);
            await vi.advanceTimersByTimeAsync(0);
            expect(unlisten).not.toHaveBeenCalled();
            progress({ payload: { id: 'a', bps: 3 * 1048576 } });
            expect(st.speedOf('a')?.mbps).toBe(3);
            finishDownload({ bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 });
            await running;
            expect(unlisten).toHaveBeenCalledOnce();
        } finally {
            finishListening?.(unlisten);
            finishDownload?.({ bytes: 0, elapsedMs: 0, cancelled: true, peakBps: 0 });
            if (st.isSpeedTestRunning()) await st.stopSpeedTest();
            await running;
            vi.useRealTimers();
        }
    });

    it('aborts shared latency probes before either the first precheck or download', async () => {
        const stages = [];
        api.testProxy.mockImplementationOnce(async () => {
            stages.push(api.abortLatencyTests.mock.calls.length);
            return 50;
        });
        api.speedTestDownload.mockImplementationOnce(async () => {
            stages.push(api.abortLatencyTests.mock.calls.length);
            return { bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 };
        });
        await st.startSpeedTest(['a']);
        expect(stages).toEqual([1, 1]);
    });
    it('downloads a node whose successful precheck rounded to zero milliseconds', async () => {
        api.testProxy.mockResolvedValueOnce(0);
        expect(await st.startSpeedTest(['a'])).toBe('done');
        expect(api.speedTestDownload).toHaveBeenCalledOnce();
        expect(st.speedOf('a')?.state).toBe('done');
    });
    it.each([false, true])('does not dispatch the seventh latency probe after generation retirement (unavailable=%s)', async (unavailable) => {
        const releases = [];
        api.testProxy.mockImplementation(() => new Promise((resolve) => { releases.push(resolve); }));
        const running = st.startSpeedTest(['a', 'b', 'c', 'd', 'e', 'f', 'g']);
        try {
            await vi.waitFor(() => expect(api.testProxy).toHaveBeenCalledTimes(6));
            if (unavailable) api.speedTestGeneration.mockRejectedValue(new Error('IPC unavailable'));
            else api.speedTestGeneration.mockResolvedValue(1);
            releases[0](50);
            expect(await running).toBe(unavailable ? 'unavailable' : 'stopped');
            expect(api.testProxy).toHaveBeenCalledTimes(6);
            expect(api.speedTestDownload).not.toHaveBeenCalled();
        } finally {
            for (const release of releases) release(50);
            await st.stopSpeedTest();
            await running;
            await Promise.resolve();
        }
    });

    it.each([45, -1])('discards a native-cancelled latency precheck (delay=%s)', async (delay) => {
        api.speedTestGeneration.mockResolvedValue(17);
        api.speedTestReadyGeneration.mockResolvedValue(17);
        api.testProxy.mockImplementation(async () => {
            api.speedTestGeneration.mockResolvedValue(18);
            return delay;
        });
        expect(await st.startSpeedTest(['a', 'b'])).toBe('stopped');
        expect(api.speedTestGeneration).toHaveBeenCalledTimes(2);
        expect(api.speedTestDownload).not.toHaveBeenCalled();
        expect(st.speedOf('a')).toBeUndefined();
        expect(st.speedOf('b')).toBeUndefined();
    });

    it.each([false, true])('publishes staged precheck skips only after generation confirmation (retired=%s)', async (retired) => {
        let finishFirst;
        let finishSecond;
        api.testProxy.mockImplementationOnce(() => new Promise((resolve) => { finishFirst = resolve; }))
            .mockImplementationOnce(() => new Promise((resolve) => { finishSecond = resolve; }));
        const observed = [];
        const unsubscribe = st.onSpeedTestChange(() => {
            if (st.speedOf('a')?.state === 'skipped') observed.push(st.speedTestProgress()?.done);
        });
        const running = st.startSpeedTest(['a', 'b']);
        try {
            await vi.waitFor(() => expect(finishSecond).toBeTypeOf('function'));
            if (retired) api.speedTestGeneration.mockResolvedValue(1);
            finishFirst(-1);
            await Promise.resolve();
            await Promise.resolve();
            expect(st.speedOf('a')?.state).toBe('waiting');
            expect(st.speedTestProgress()?.done).toBe(0);
            expect(observed).toEqual([]);
            finishSecond(50);
            expect(await running).toBe(retired ? 'stopped' : 'done');
            if (retired) {
                expect(observed).toEqual([]);
                expect(api.speedTestDownload).not.toHaveBeenCalled();
            } else {
                expect(observed).toContain(1);
                expect(st.speedOf('a')?.state).toBe('skipped');
            }
        } finally {
            finishFirst?.(-1);
            finishSecond?.(-1);
            if (st.isSpeedTestRunning()) await st.stopSpeedTest();
            await running;
            unsubscribe();
        }
    });

    it('keeps earlier measurements when the post-precheck generation is unreadable', async () => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        api.speedTestDownload.mockClear();
        api.speedTestGeneration.mockResolvedValueOnce(0).mockRejectedValueOnce(new Error('IPC unavailable'));
        api.testProxy.mockResolvedValueOnce(-1);
        expect(await st.startSpeedTest(['a', 'b'])).toBe('unavailable');
        expect(st.speedOf('a')).toEqual(previous);
        expect(st.speedOf('b')).toBeUndefined();
        expect(api.speedTestDownload).not.toHaveBeenCalled();
    });

    it('reports unavailable and restores prior results when generation is unreadable after a download error', async () => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        api.speedTestDownload.mockImplementationOnce(async () => {
            api.speedTestGeneration.mockRejectedValueOnce(new Error('IPC unavailable'));
            throw new Error('download failed');
        });
        expect(await st.startSpeedTest(['a'])).toBe('unavailable');
        expect(st.speedOf('a')).toEqual(previous);
    });

    it.each([false, true])('handles selection errors according to their generation (changed=%s)', async (changed) => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        api.speedTestDownload.mockClear();
        api.selectSpeedTestNode.mockImplementationOnce(async () => {
            if (changed) api.speedTestGeneration.mockResolvedValue(1);
            throw new Error(changed ? 'diagnostic selection cancelled' : 'missing node');
        });
        expect(await st.startSpeedTest(['b', 'c'])).toBe(changed ? 'stopped' : 'done');
        if (changed) {
            expect(st.speedOf('a')).toBeUndefined();
            expect(st.speedOf('b')).toBeUndefined();
            expect(st.speedOf('c')).toBeUndefined();
            expect(api.speedTestDownload).not.toHaveBeenCalled();
        } else {
            expect(st.speedOf('a')).toEqual(previous);
            expect(st.speedOf('b')?.state).toBe('failed');
            expect(st.speedOf('c')?.state).toBe('done');
        }
    });
    it('never substitutes a different download when settings cannot be read', async () => {
        vi.mocked(getSettingsCached).mockRejectedValueOnce(new Error('Settings unavailable'));
        await expect(st.startSpeedTest(['a'])).rejects.toThrow('Settings unavailable');
        expect(api.speedTestDownload).not.toHaveBeenCalled();
        expect(api.selectSpeedTestNode).not.toHaveBeenCalled();
        expect(st.isSpeedTestRunning()).toBe(false);
    });
    it('keeps the latency destination fixed while queued prechecks run', async () => {
        let address = 'https://latency.example/original';
        api.getLatencyTestUrl.mockImplementation(() => address);
        api.testProxy.mockImplementation(async () => {
            address = 'https://latency.example/changed';
            return 50;
        });
        await st.startSpeedTest(['a', 'b', 'c', 'd', 'e', 'f', 'g']);
        expect(api.testProxy).toHaveBeenCalledTimes(7);
        for (const call of api.testProxy.mock.calls) expect(call[3].url).toBe('https://latency.example/original');
    });

    it('discards prior results and stops the batch after backend cancellation', async () => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        expect(previous).toMatchObject({ state: 'done' });
        api.speedTestDownload.mockClear();
        api.speedTestDownload.mockResolvedValueOnce({ bytes: 1000, elapsedMs: 200, peakBps: 999999, cancelled: true });
        expect(await st.startSpeedTest(['a', 'b'])).toBe('stopped');
        expect(st.speedOf('a')).toBeUndefined();
        expect(st.speedOf('b')).toBeUndefined();
        expect(api.speedTestDownload).toHaveBeenCalledTimes(1);
    });
    it('skips timed-out nodes, tests the rest one by one and sorts by speed', async () => {
        const out = await st.startSpeedTest(['a', 'dead', 'b']);
        expect(out).toBe('done');
        expect(st.speedOf('dead')).toEqual({ state: 'skipped' });
        expect(st.speedOf('a')).toMatchObject({ state: 'done', mbps: 10 });
        expect(st.speedOf('b')).toMatchObject({ state: 'done', mbps: 25 });
        expect(api.speedTestDownload).toHaveBeenCalledTimes(2);
        expect(api.speedTestDownload.mock.calls.map((c) => c[0].id)).toEqual(['a', 'b']);
        expect(api.selectSpeedTestNode).toHaveBeenCalledWith('a', 0, expect.any(String));
        expect(st.isSpeedTestRunning()).toBe(false);
        expect(st.sortBySpeed(['x', 'dead', 'a', 'b'])).toEqual(['b', 'a', 'x', 'dead']);
    });

    it('ranks by the measured rate, not the rounded one shown', async () => {
        await st.startSpeedTest(['c', 'b']);
        expect(st.speedOf('c')).toMatchObject({ mbps: 25 });
        expect(st.sortBySpeed(['c', 'b'])).toEqual(['b', 'c']);
    });

    it('starts the next download only after the previous one ends', async () => {
        /** @type {(v: any) => void} */
        let finishA = () => {};
        api.speedTestDownload.mockImplementation(({ id }) => (id === 'a'
            ? new Promise((r) => { finishA = r; })
            : Promise.resolve({ bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 })));
        const running = st.startSpeedTest(['a', 'b']);
        try {
            await vi.waitFor(() => expect(api.speedTestDownload).toHaveBeenCalledTimes(1));
            await new Promise((r) => setTimeout(r, 20));
            expect(api.speedTestDownload).toHaveBeenCalledTimes(1);
            expect(api.selectSpeedTestNode.mock.calls).toEqual([['a', 0, expect.any(String)]]);
        } finally {
            // Always released: a failed assertion must not leave the run going for the next test.
            finishA({ bytes: 1000, elapsedMs: 1000, cancelled: false, peakBps: 1048576 });
        }
        expect(await running).toBe('done');
        expect(api.speedTestDownload.mock.calls.map((c) => c[0].id)).toEqual(['a', 'b']);
    });

    it('Stop ends a run whose setup is still pending, without stopping latency tests', async () => {
        api.speedTestPort.mockReturnValue(new Promise(() => {}));
        const running = st.startSpeedTest(['a']);
        await vi.waitFor(() => expect(api.speedTestPort).toHaveBeenCalled());
        await st.stopSpeedTest();
        expect(await running).toBe('stopped');
        expect(st.isSpeedTestRunning()).toBe(false);
        expect(api.abortLatencyTests).not.toHaveBeenCalled();
    });

    it('leaves latency tests alone when the profile has no download test', async () => {
        api.speedTestPort.mockResolvedValue(null);
        expect(await st.startSpeedTest(['a'])).toBe('unavailable');
        expect(api.abortLatencyTests).not.toHaveBeenCalled();
    });

    it('reports a profile without the speed-test listener', async () => {
        api.speedTestPort.mockResolvedValue(null);
        expect(await st.startSpeedTest(['a'])).toBe('unavailable');
        expect(api.speedTestDownload).not.toHaveBeenCalled();
    });

    it('marks a node whose download fails', async () => {
        api.speedTestDownload.mockRejectedValueOnce(new Error('HTTP 403'));
        await st.startSpeedTest(['a']);
        expect(st.speedOf('a')).toMatchObject({ state: 'failed' });
    });

    it('stop ends the run and clears nodes that never got their turn', async () => {
        /** @type {(v: any) => void} */
        let finish = () => {};
        api.speedTestDownload.mockImplementationOnce(() => new Promise((r) => { finish = r; }));
        api.speedTestCancel.mockImplementation(async () => finish({ bytes: 10, elapsedMs: 10, peakBps: 0, cancelled: true }));
        const run = st.startSpeedTest(['a', 'b']);
        try {
            await vi.waitFor(() => expect(api.speedTestDownload).toHaveBeenCalledTimes(1));
            const heldRun = api.speedTestDownload.mock.calls[0][0].run;
            expect(st.speedOf('a')?.state).toBe('testing');
            expect(st.speedTestProgress()).toEqual({ done: 0, total: 2 });
            await st.stopSpeedTest();
            expect(api.speedTestCancel).toHaveBeenCalledWith(heldRun);
            expect(await run).toBe('stopped');
            expect(st.speedOf('a')).toBeUndefined();
            expect(st.speedOf('b')).toBeUndefined();
            expect(api.speedTestDownload).toHaveBeenCalledTimes(1);
        } finally {
            finish({ bytes: 10, elapsedMs: 10, peakBps: 0, cancelled: true });
            await st.stopSpeedTest();
            await run;
            await st.withSpeedTestGroup(async () => {});
        }
    });

    it('refuses a second run while one is going', async () => {
        /** @type {(v: any) => void} */
        let finish = () => {};
        api.speedTestDownload.mockImplementationOnce(() => new Promise((r) => { finish = r; }));
        const run = st.startSpeedTest(['a']);
        try {
            // Claimed before the first await: a start right after is refused.
            expect(st.isSpeedTestRunning()).toBe(true);
            expect(await st.startSpeedTest(['b'])).toBe('busy');
            await vi.waitFor(() => expect(api.speedTestDownload).toHaveBeenCalled());
        } finally {
            await st.stopSpeedTest();
            finish({ bytes: 1, elapsedMs: 1, peakBps: 1048576, cancelled: false });
            await run;
        }
        expect(api.speedTestDownload).toHaveBeenCalledTimes(1);
    });

    it('keeps latency blocked after Stop until the native download settles', async () => {
        /** @type {(value: any) => void} */
        let finish = () => {};
        api.speedTestDownload.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const states = [];
        const unsubscribe = st.onSpeedTestChange(() => states.push(st.isSpeedTestBusy()));
        const running = st.startSpeedTest(['a']);
        try {
            await vi.waitFor(() => expect(api.speedTestDownload).toHaveBeenCalledOnce());
            await st.stopSpeedTest();
            expect(await running).toBe('stopped');
            expect(st.isSpeedTestRunning()).toBe(false);
            expect(st.isSpeedTestBusy()).toBe(true);
        } finally {
            finish({ bytes: 0, elapsedMs: 0, peakBps: 0, cancelled: true });
            await st.withSpeedTestGroup(async () => {});
            unsubscribe();
        }
        expect(st.isSpeedTestBusy()).toBe(false);
        expect(states.at(-1)).toBe(false);
    });

    it('keeps valid previous results when the user stops a retest', async () => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        expect(previous?.state).toBe('done');
        /** @type {(value: any) => void} */
        let finish = () => {};
        api.speedTestDownload.mockClear();
        api.speedTestDownload.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const pending = st.startSpeedTest(['a']);
        try {
            await vi.waitFor(() => expect(api.speedTestDownload).toHaveBeenCalledOnce());
            await st.stopSpeedTest();
            expect(await pending).toBe('stopped');
            expect(st.speedOf('a')).toEqual(previous);
        } finally {
            finish({ bytes: 0, elapsedMs: 0, peakBps: 0, cancelled: true });
            await st.withSpeedTestGroup(async () => {});
        }
    });

    it('restores a prior speed when Stop interrupts the latency precheck', async () => {
        await st.startSpeedTest(['a']);
        const previous = st.speedOf('a');
        let release = () => {};
        let waiting;
        const probePending = new Promise((resolve) => { waiting = resolve; });
        api.testProxy.mockImplementation((name) => name === 'a' ? Promise.resolve(-1)
            : new Promise((resolve) => { release = () => resolve(-1); waiting(); }));
        const pending = st.startSpeedTest(['a', 'b']);
        try {
            await probePending;
            expect(st.speedOf('a')?.state).toBe('waiting');
            await st.stopSpeedTest();
            expect(await pending).toBe('stopped');
            expect(st.speedOf('a')).toEqual(previous);
            expect(st.speedOf('b')).toBeUndefined();
        } finally { release(); }
    });

    it('starts no download when stopped while the node is being selected', async () => {
        /** @type {(v?: any) => void} */
        let selected = () => {};
        api.selectSpeedTestNode.mockImplementationOnce(() => new Promise((r) => { selected = r; }));
        const run = st.startSpeedTest(['a']);
        try {
            await vi.waitFor(() => expect(api.selectSpeedTestNode).toHaveBeenCalled());
            await st.stopSpeedTest();
            selected();
            expect(await run).toBe('stopped');
        } finally {
            await st.stopSpeedTest();
            selected();
            await st.withSpeedTestGroup(async () => {});
        }
        expect(api.speedTestDownload).not.toHaveBeenCalled();
        expect(st.speedOf('a')).toBeUndefined();
    });

    it('forgets results when the core restarts', async () => {
        const { Bus, Events } = await import('./events.js');
        await st.startSpeedTest(['a']);
        expect(st.speedOf('a')?.state).toBe('done');
        Bus.emit(Events.CORE_RESTARTED, {});
        expect(st.speedOf('a')).toBeUndefined();
    });
    it('turning the test off stops a run like Stop and clears every result', async () => {
        const { Bus, Events } = await import('./events.js');
        await st.startSpeedTest(['b']);
        expect(st.speedOf('b')?.state).toBe('done');
        /** @type {(v: any) => void} */
        let finish = () => {};
        api.speedTestDownload.mockImplementationOnce(() => new Promise((r) => { finish = r; }));
        api.speedTestCancel.mockImplementation(async () => finish({ bytes: 0, elapsedMs: 0, peakBps: 0, cancelled: true }));
        const run = st.startSpeedTest(['a']);
        try {
            await vi.waitFor(() => expect(api.speedTestDownload).toHaveBeenCalledTimes(2));
            const heldRun = api.speedTestDownload.mock.calls[1][0].run;
            Bus.emit(Events.SPEED_TEST_SETTING_CHANGED, false);
            expect(await run).toBe('stopped');
            expect(api.speedTestCancel).toHaveBeenCalledWith(heldRun);
            expect(st.isSpeedTestRunning()).toBe(false);
            expect(st.speedOf('a')).toBeUndefined();
            expect(st.speedOf('b')).toBeUndefined();
        } finally {
            finish({ bytes: 0, elapsedMs: 0, peakBps: 0, cancelled: true });
            await run;
            await st.withSpeedTestGroup(async () => {});
        }
    });
    it('keeps results when the test is turned on', async () => {
        const { Bus, Events } = await import('./events.js');
        await st.startSpeedTest(['a']);
        Bus.emit(Events.SPEED_TEST_SETTING_CHANGED, true);
        expect(st.speedOf('a')?.state).toBe('done');
    });
    it('forgets results after a confirmed background reload', async () => {
        const { Bus, Events } = await import('./events.js');
        await st.startSpeedTest(['a']);
        Bus.emit(Events.DIAGNOSTICS_INVALIDATED, { rulesChanged: false, selectionsPreserved: true });
        expect(st.speedOf('a')).toBeUndefined();
    });
});
