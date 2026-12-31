import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('../api.js', () => ({ getConnections: vi.fn(), getProxiesMerged: vi.fn(), lookupExitIp: vi.fn(), SPECIAL_PROXY_NAMES: new Set(['DIRECT', 'REJECT', 'REJECT-DROP', 'COMPATIBLE', 'PASS', 'PASS-RULE']) }));
vi.mock('./cache.js', () => ({ getProxiesCached: vi.fn(), getSettingsCached: vi.fn(async () => ({})), proxiesCacheRevision: vi.fn(() => 0) }));
vi.mock('./exit-ip.js', () => ({ exitIpFor: vi.fn(async () => null), exitIpLookupGeneration: vi.fn(() => 0), invalidateExitIpNode: vi.fn(), resetExitIp: vi.fn(), retryFailedExitIp: vi.fn(), onExitIpRefreshed: vi.fn(() => () => {}) }));
vi.mock('./speed-test.js', () => ({ isSpeedTestBusy: vi.fn(() => false), onSpeedTestChange: vi.fn(() => () => {}) }));
vi.mock('./node-details.js', () => ({ exitIpSummary: vi.fn(), openNodeDetails: vi.fn(), closeNodeDetails: vi.fn(), adoptNodeDetails: vi.fn(), dropOrphanedNodeDetails: vi.fn() }));
vi.mock('./proxies.js', () => ({ syncCoreConfig: vi.fn(async () => {}) }));
vi.mock('./unlock/runner.js', () => ({ reconcileUnlockResults: vi.fn() }));

const { splitBytes, resolveLeaf, displayedLeaf, initHomeStats, splitFlag, lastDelay, lowerLatencyNodes, altsGroup } = await import('./home-stats.js');
const api = await import('../api.js');
const cache = await import('./cache.js');
const ip = await import('./exit-ip.js');
const speedTest = await import('./speed-test.js');
const details = await import('./node-details.js');
const proxiesUi = await import('./proxies.js');
const unlockRunner = await import('./unlock/runner.js');
const { appStore } = await import('./state.js');
const { Bus, Events } = await import('./events.js');
const { _resetTweensForTest } = await import('../utils/number-tween.js');

describe('home stats helpers', () => {
    it.each([false, true])('publishes a held proxy snapshot only while its cache revision is current (invalidated=%s)', async (invalidated) => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', 'Select');
        let finish;
        const data = { Select: { all: ['HK'], now: 'HK' }, HK: { name: 'HK', history: [{ delay: 40 }] } };
        vi.mocked(cache.getProxiesCached).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(cache.getProxiesCached).toHaveBeenCalledOnce();
            if (invalidated) vi.mocked(cache.proxiesCacheRevision).mockReturnValue(1);
            finish(data);
            await vi.advanceTimersByTimeAsync(0);
            if (invalidated) {
                expect(document.querySelector('.home-ms-value')?.textContent).not.toBe('40 ms');
                expect(proxiesUi.syncCoreConfig).not.toHaveBeenCalled();
            } else expect(document.querySelector('.home-ms-value')?.textContent).toBe('40 ms');
        } finally {
            finish?.(data); stop(); vi.useRealTimers(); document.body.innerHTML = '';
        }
    });
    beforeEach(async () => {
        vi.mocked(api.getConnections).mockReset().mockResolvedValue({ connections: [] });
        vi.mocked(api.getProxiesMerged).mockReset().mockImplementation(async (data) => data);
        vi.mocked(cache.getProxiesCached).mockReset().mockResolvedValue({});
        vi.mocked(cache.proxiesCacheRevision).mockReset().mockReturnValue(0);
        vi.mocked(ip.exitIpFor).mockReset().mockResolvedValue(null);
        vi.mocked(ip.exitIpLookupGeneration).mockReset().mockReturnValue(0);
        vi.mocked(ip.invalidateExitIpNode).mockReset();
        vi.mocked(speedTest.isSpeedTestBusy).mockReset().mockReturnValue(false);
        vi.mocked(proxiesUi.syncCoreConfig).mockReset().mockResolvedValue(undefined);
        appStore.set({ uiGroupName: null, uiPrimaryGroupName: null, observedGroupName: null, observedNodeName: null, currentOutboundMode: 'rule' });
        // Finish prior/setup store notifications before mounting this test's view.
        await Promise.resolve();
    });

    it('clears alternatives immediately when only the effective group changes', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span><div id="home-alts"><div id="home-alts-list"></div></div></div></div>';
        appStore.set('uiGroupName', 'First');
        appStore.set('uiPrimaryGroupName', null);
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({
            First: { all: ['HK', 'JP'], now: 'HK' },
            HK: { name: 'HK', history: [{ delay: 60 }] },
            JP: { name: 'JP', history: [{ delay: 20 }] },
        });
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-alt')?.getAttribute('data-group')).toBe('First');
            vi.mocked(cache.getProxiesCached).mockRejectedValueOnce(new Error('new group unavailable'));
            appStore.set('uiGroupName', 'Second');
            // Store subscribers publish in a microtask, before the new read settles.
            await Promise.resolve();
            expect(document.querySelector('.home-alt')).toBeNull();
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-alt')).toBeNull();
        } finally {
            stop();
            appStore.set('uiGroupName', null);
            vi.useRealTimers();
            document.body.innerHTML = '';
        }
    });

    it('polls a settled node named Switching and honors the explicit pending marker', async () => {
        const { t } = await import('../i18n.js');
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name"></span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        const pill = document.getElementById('current-node-name');
        const name = t('switching');
        pill.textContent = name;
        pill.dataset.group = name;
        appStore.set('uiGroupName', null);
        appStore.set('uiPrimaryGroupName', null);
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ [name]: { name, history: [{ delay: 30 }] } });
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('30 ms');
            pill.dataset.homeSwitchPending = '1';
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('—');
            delete pill.dataset.homeSwitchPending;
            await vi.advanceTimersByTimeAsync(2000);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('30 ms');
        } finally { stop(); vi.useRealTimers(); document.body.innerHTML = ''; }
    });

    it('drops previous-mode latency immediately when the new mode read fails', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', null);
        appStore.set('uiPrimaryGroupName', null);
        appStore.set('currentOutboundMode', 'rule');
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', history: [{ delay: 30 }] } });
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('30 ms');
            vi.mocked(cache.getProxiesCached).mockRejectedValueOnce(new Error('unavailable'));
            appStore.set('currentOutboundMode', 'global');
            await Promise.resolve();
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('—');
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('—');
        } finally { stop(); appStore.set('currentOutboundMode', 'rule'); vi.useRealTimers(); document.body.innerHTML = ''; }
    });

    it('does not renew the automatic IP retry after a speed test interrupts it', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', null);
        appStore.set('uiPrimaryGroupName', null);
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK' } });
        vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(false);
        let finishRetry = (/** @type {any} */ _value) => {};
        vi.mocked(ip.exitIpFor).mockClear().mockResolvedValueOnce(null)
            .mockImplementationOnce(() => new Promise((resolve) => { finishRetry = resolve; }));
        const stop = initHomeStats();
        try {
            // The retry deadline starts when the initial lookup returns null.
            await vi.advanceTimersByTimeAsync(0);
            expect(ip.exitIpFor).toHaveBeenCalledOnce();
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ip.exitIpFor).toHaveBeenCalledTimes(2);
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(true);
            finishRetry(null);
            await vi.advanceTimersByTimeAsync(0);
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(false);
            await vi.advanceTimersByTimeAsync(60_000);
            expect(ip.exitIpFor).toHaveBeenCalledTimes(2);
        } finally {
            finishRetry(null);
            stop();
            vi.mocked(ip.exitIpFor).mockResolvedValue(null);
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(false);
            vi.useRealTimers();
            document.body.innerHTML = '';
        }
    });

    it('splits a formatted size into figure and unit', () => {
        expect(splitBytes(0)).toEqual(['0', 'B']);
        expect(splitBytes(1_500_000)).toEqual(['1.50', 'MB']);
        expect(splitBytes(-5)).toEqual(['0', 'B']);
    });

    it('follows a group chain down to the leaf node', () => {
        const proxies = {
            'Select': { name: 'Select', all: ['Auto', 'HK'], now: 'Auto' },
            'Auto': { name: 'Auto', all: ['HK'], now: 'HK' },
            'HK': { name: 'HK', history: [{ delay: 24 }] },
        };
        expect(resolveLeaf(proxies, 'Select')?.name).toBe('HK');
        expect(resolveLeaf(proxies, 'HK')?.name).toBe('HK');
        expect(resolveLeaf(proxies, 'missing')).toBeUndefined();
    });

    it('follows chains deeper than eight groups', () => {
        /** @type {Record<string, any>} */
        const proxies = { Leaf: { name: 'Leaf' } };
        for (let i = 0; i < 12; i++) proxies[`G${i}`] = { name: `G${i}`, all: ['x'], now: i === 11 ? 'Leaf' : `G${i + 1}` };
        expect(resolveLeaf(proxies, 'G0')?.name).toBe('Leaf');
    });

    it('does not loop forever on a cyclic group', () => {
        const proxies = { A: { name: 'A', all: ['B'], now: 'B' }, B: { name: 'B', all: ['A'], now: 'A' } };
        expect(['A', 'B']).toContain(resolveLeaf(proxies, 'A')?.name);
    });

    it('names the observed exit node when it belongs to the selected group', () => {
        const proxies = {
            'Select': { name: 'Select', all: ['Auto', 'JP'], now: 'Auto' },
            'Auto': { name: 'Auto', all: ['HK', 'SG'], now: 'HK' },
            'HK': { name: 'HK' }, 'SG': { name: 'SG' }, 'JP': { name: 'JP' }, 'US': { name: 'US' },
        };
        appStore.set('observedGroupName', 'Auto');
        appStore.set('observedNodeName', 'SG');
        expect(displayedLeaf(proxies, 'Auto')?.name).toBe('SG');
        proxies.Auto.now = null;
        expect(displayedLeaf(proxies, 'Auto')).toBe(proxies.Auto);
        expect(displayedLeaf(proxies, 'Select')).toBe(proxies.Auto);
        proxies.Auto.now = 'HK';
        expect(displayedLeaf(proxies, 'Select')?.name).toBe('HK');
        appStore.set('observedGroupName', 'Manual');
        expect(displayedLeaf(proxies, 'Auto')?.name).toBe('HK');
        appStore.set('observedGroupName', 'Auto');
        appStore.set('observedNodeName', 'US');
        expect(displayedLeaf(proxies, 'Select')?.name).toBe('HK');
        appStore.set('observedNodeName', null);
        appStore.set('observedGroupName', null);
        expect(displayedLeaf(proxies, 'Select')?.name).toBe('HK');
    });

    it('ignores an observed node outside the group even when the group name matches', () => {
        const proxies = {
            'Select': { name: 'Select', all: ['HK'], now: 'HK' },
            'HK': { name: 'HK' }, 'US': { name: 'US' },
        };
        appStore.set('observedGroupName', 'Select');
        appStore.set('observedNodeName', 'US');
        expect(displayedLeaf(proxies, 'Select')?.name).toBe('HK');
        appStore.set('observedNodeName', 'Select');
        expect(displayedLeaf(proxies, 'Select')?.name).toBe('HK');
        appStore.set('observedNodeName', null);
        appStore.set('observedGroupName', null);
    });

    it('ignores an old observed exit after a selector changes its current route', () => {
        const proxies = { Main: { name: 'Main', type: 'Selector', all: ['HK', 'JP', 'DIRECT'], now: 'HK' },
            HK: { name: 'HK' }, JP: { name: 'JP' }, DIRECT: { name: 'DIRECT', type: 'Direct' } };
        appStore.set('observedGroupName', 'Main');
        appStore.set('observedNodeName', 'HK');
        proxies.Main.now = 'JP';
        expect(displayedLeaf(proxies, 'Main')).toBe(proxies.JP);
        proxies.Main.now = 'DIRECT';
        expect(displayedLeaf(proxies, 'Main')).toBe(proxies.DIRECT);
    });

    it('uses the selected outer selector observation only for its current nested member', () => {
        const proxies = {
            Select: { name: 'Select', type: 'Selector', all: ['Auto'], now: 'Auto' },
            Auto: { name: 'Auto', type: 'URLTest', all: ['HK', 'SG'], now: 'HK' },
            Manual: { name: 'Manual', type: 'Selector', all: ['SG'], now: 'SG' },
            HK: { name: 'HK' }, SG: { name: 'SG' }, US: { name: 'US' },
        };
        appStore.set('uiGroupName', 'Select');
        appStore.set('observedGroupName', 'Select');
        appStore.set('observedNodeName', 'SG');
        expect(displayedLeaf(proxies, 'Auto')?.name).toBe('SG');
        appStore.set('observedGroupName', 'Manual');
        expect(displayedLeaf(proxies, 'Auto')?.name).toBe('HK');
        appStore.set('observedGroupName', 'Select');
        appStore.set('observedNodeName', 'US');
        expect(displayedLeaf(proxies, 'Auto')?.name).toBe('HK');
        appStore.set('uiGroupName', null);
        appStore.set('observedGroupName', null);
        appStore.set('observedNodeName', null);
    });

    it('reads the proxy map for latency only every fifth poll unless the node changes', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', history: [{ delay: 30 }] } });
        const stop = initHomeStats();
        const flush = async () => { for (let i = 0; i < 5; i++) await Promise.resolve(); };
        await flush();
        expect(cache.getProxiesCached).toHaveBeenCalledTimes(1);
        for (let i = 0; i < 4; i++) { await vi.advanceTimersByTimeAsync(2000); await flush(); }
        expect(api.getConnections).toHaveBeenCalledTimes(5);
        expect(cache.getProxiesCached).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(2000); await flush();
        expect(cache.getProxiesCached).toHaveBeenCalledTimes(2);
        const pill = document.getElementById('current-node-name');
        if (pill) pill.dataset.group = 'JP';
        await vi.advanceTimersByTimeAsync(2000); await flush();
        expect(cache.getProxiesCached).toHaveBeenCalledTimes(3);
        // Switching node inside the same group keeps data-group but relabels the pill.
        if (pill) pill.textContent = 'JP - Tokyo 02';
        await vi.advanceTimersByTimeAsync(2000); await flush();
        expect(cache.getProxiesCached).toHaveBeenCalledTimes(4);
        stop();
        vi.useRealTimers();
        document.body.innerHTML = '';
    });

    it('retires the shown address when the existing node poll finds a same-name adapter replacement', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><button id="home-node-trigger"><span id="current-node-name" data-group="HK">HK</span></button><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', id: 'old', history: [{ delay: 40 }] } });
        vi.mocked(ip.exitIpFor).mockResolvedValueOnce({ ip: '192.0.2.1', country: 'US', source: 'cloudflare', nodeId: 'old' });
        vi.mocked(details.exitIpSummary).mockReturnValue({ ip: 'IP 192.0.2.1', place: 'US', title: '' });
        let finish;
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ip-btn')).not.toBeNull();
            vi.mocked(details.closeNodeDetails).mockClear();
            vi.mocked(ip.exitIpFor).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
            vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', id: 'new', history: [{ delay: 42 }] } });
            await vi.advanceTimersByTimeAsync(10_000);
            expect(cache.getProxiesCached).toHaveBeenCalledTimes(2);
            expect(ip.invalidateExitIpNode).toHaveBeenCalledExactlyOnceWith('HK');
            // The unlock results were the replaced adapter's too.
            await vi.advanceTimersByTimeAsync(0);
            expect(unlockRunner.reconcileUnlockResults).toHaveBeenCalledWith({ HK: expect.objectContaining({ id: 'new' }) }, { cached: true });
            expect(ip.exitIpFor).toHaveBeenCalledTimes(2);
            expect(document.querySelector('.home-ip-btn')).toBeNull();
            expect(details.closeNodeDetails).toHaveBeenCalledWith(false, document.querySelector('[data-page="home"]'));
        } finally {
            finish?.(null); stop(); vi.useRealTimers(); document.body.innerHTML = '';
        }
    });

    it('hands a record that lost its adapter id to the unlock reconciler', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><button id="home-node-trigger"><span id="current-node-name" data-group="HK">HK</span></button><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', id: 'old', history: [{ delay: 40 }] } });
        vi.mocked(ip.exitIpFor).mockResolvedValue(null);
        vi.mocked(unlockRunner.reconcileUnlockResults).mockClear();
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', history: [{ delay: 42 }] } });
            await vi.advanceTimersByTimeAsync(10_000);
            await vi.advanceTimersByTimeAsync(0);
            // The reconciler drops results saved under the old id; a queued check keeps its place.
            expect(unlockRunner.reconcileUnlockResults).toHaveBeenCalledWith({ HK: expect.not.objectContaining({ id: expect.anything() }) }, { cached: true });
        } finally {
            stop(); vi.useRealTimers(); document.body.innerHTML = '';
        }
    });

    it('hands the node record to the unlock reconciler on every poll, so a failed re-read is tried again', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><button id="home-node-trigger"><span id="current-node-name" data-group="HK">HK</span></button><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', id: 'old', history: [{ delay: 40 }] } });
        vi.mocked(ip.exitIpFor).mockResolvedValue(null);
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', id: 'new', history: [{ delay: 42 }] } });
            await vi.advanceTimersByTimeAsync(10_000);
            await vi.advanceTimersByTimeAsync(0);
            vi.mocked(unlockRunner.reconcileUnlockResults).mockClear();
            vi.mocked(ip.invalidateExitIpNode).mockClear();
            // The next poll shows the same new adapter: the record is handed over again.
            await vi.advanceTimersByTimeAsync(10_000);
            await vi.advanceTimersByTimeAsync(0);
            expect(unlockRunner.reconcileUnlockResults).toHaveBeenCalledWith({ HK: expect.objectContaining({ id: 'new' }) }, { cached: true });
            // The exit address is retired only once per change.
            expect(ip.invalidateExitIpNode).not.toHaveBeenCalled();
        } finally {
            stop(); vi.useRealTimers(); document.body.innerHTML = '';
        }
    });

    it('preserves whitespace in the selected proxy-map key', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group=" HK ">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', 'Select');
        appStore.set('uiPrimaryGroupName', null);
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ Select: { all: [' HK '], now: ' HK ' }, ' HK ': { name: ' HK ', history: [{ delay: 40 }] } });
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('40 ms');
            expect(document.getElementById('home-node-name')?.title).toBe(' HK ');
        } finally {
            stop();
            appStore.set('uiGroupName', null);
            vi.useRealTimers();
            document.body.innerHTML = '';
        }
    });

    it('keeps IP focus on latency updates and returns it to the trigger when the address disappears', async () => {
        vi.useFakeTimers();
        // A frame left queued by an earlier test's fake clock would hold up this test's glide.
        _resetTweensForTest();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><button id="home-node-trigger"><span id="current-node-name" data-group="HK">HK</span></button><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', null);
        appStore.set('uiPrimaryGroupName', null);
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', history: [{ delay: 40 }] } });
        vi.mocked(ip.exitIpFor).mockResolvedValue({ ip: '192.0.2.1', country: 'US', source: 'cloudflare' });
        vi.mocked(details.exitIpSummary).mockReturnValue({ ip: 'IP 192.0.2.1', place: 'US', title: '' });
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            const button = /** @type {HTMLButtonElement} */ (document.querySelector('.home-ip-btn'));
            expect(button).not.toBeNull();
            button.focus();
            vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', history: [{ delay: 45 }] } });
            await vi.advanceTimersByTimeAsync(10_000);
            expect(document.querySelector('.home-ip-btn')).toBe(button);
            expect(document.activeElement).toBe(button);
            // The first change after the line was built glides too (its text was seeded).
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('40 ms');
            await vi.advanceTimersByTimeAsync(500);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('45 ms');
            vi.mocked(ip.exitIpFor).mockResolvedValue(null);
            vi.mocked(cache.getProxiesCached).mockResolvedValue({ JP: { name: 'JP' } });
            const pill = /** @type {HTMLElement} */ (document.getElementById('current-node-name'));
            pill.dataset.group = 'JP';
            pill.textContent = 'JP';
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ip-btn')).toBeNull();
            expect(document.activeElement).toBe(document.getElementById('home-node-trigger'));
        } finally {
            stop();
            vi.useRealTimers();
            vi.mocked(ip.exitIpFor).mockResolvedValue(null);
            document.body.innerHTML = '';
        }
    });

    it.each([false, true, 'missing'])('clears the old node and address when its group no longer has a selection (nested: %s)', async (nested) => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', 'Select');
        appStore.set('uiPrimaryGroupName', null);
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        const node = { name: 'HK', history: [{ delay: 40 }] };
        const selected = nested === true ? 'Auto' : 'HK';
        document.getElementById('current-node-name').dataset.group = selected;
        const initial = { Select: { all: [selected], now: selected }, Auto: { all: ['HK'], now: 'HK', history: [{ delay: 5 }] }, HK: node };
        vi.mocked(cache.getProxiesCached).mockResolvedValue(initial);
        vi.mocked(ip.exitIpFor).mockResolvedValue({ ip: '192.0.2.1', country: 'US', source: 'cloudflare' });
        vi.mocked(details.exitIpSummary).mockReturnValue({ ip: 'IP 192.0.2.1', place: 'US', title: '' });
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ip-btn')).not.toBeNull();
            const lookups = vi.mocked(ip.exitIpFor).mock.calls.length;
            appStore.set('observedGroupName', nested === true ? 'Auto' : 'Select');
            appStore.set('observedNodeName', 'HK');
            vi.mocked(cache.getProxiesCached).mockResolvedValue(nested === 'missing' ? { HK: node } : nested
                ? { ...initial, Auto: { all: ['HK'], now: null, history: [{ delay: 5 }] } }
                : { ...initial, Select: { all: ['HK'], now: null } });
            await vi.advanceTimersByTimeAsync(10_000);
            expect(document.getElementById('home-node-name')?.textContent).toBe('—');
            expect(document.querySelector('.home-ip-btn')).toBeNull();
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('—');
            expect(ip.exitIpFor).toHaveBeenCalledTimes(lookups);
            vi.mocked(cache.getProxiesCached).mockResolvedValue(initial);
            await vi.advanceTimersByTimeAsync(10_000);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('40 ms');
            expect(ip.exitIpFor).toHaveBeenLastCalledWith('HK');
            expect(ip.exitIpFor).toHaveBeenCalledTimes(lookups + 1);
            expect(document.querySelector('.home-ip-btn')).not.toBeNull();
        } finally {
            stop();
            appStore.set('uiGroupName', null);
            appStore.set('observedGroupName', null);
            appStore.set('observedNodeName', null);
            vi.useRealTimers();
            vi.mocked(ip.exitIpFor).mockResolvedValue(null);
            document.body.innerHTML = '';
        }
    });

    it('keeps the node unknown when the selected name changed but reconciliation fails', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', 'Select');
        const nodes = { HK: { name: 'HK', type: 'Shadowsocks', history: [{ delay: 40 }] }, JP: { name: 'JP', type: 'Shadowsocks', history: [{ delay: 20 }] } };
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ ...nodes, Select: { all: ['HK', 'JP'], now: 'HK' } });
        vi.mocked(proxiesUi.syncCoreConfig).mockRejectedValue(new Error('unavailable'));
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(document.getElementById('home-node-name').textContent).toBe('HK');
            vi.mocked(cache.getProxiesCached).mockResolvedValue({ ...nodes, Select: { all: ['HK', 'JP'], now: 'JP' } });
            await vi.advanceTimersByTimeAsync(10_000);
            expect(proxiesUi.syncCoreConfig).toHaveBeenCalled();
            expect(document.getElementById('current-node-name').textContent).toBe('HK');
            expect(document.getElementById('home-node-name').textContent).toBe('—');
            expect(document.querySelector('.home-ms-value').textContent).toBe('—');
            expect(document.querySelector('.home-ip-btn')).toBeNull();
            await vi.advanceTimersByTimeAsync(1000);
            expect(document.getElementById('home-node-name').textContent).toBe('—');
        } finally { stop(); appStore.set('uiGroupName', null); vi.useRealTimers(); document.body.innerHTML = ''; }
    });

    it('clears a cached address while the selected leaf is absent from refreshed proxies', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', 'Select');
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ Select: { all: ['HK'], now: 'HK' }, HK: { name: 'HK', history: [{ delay: 40 }] } });
        vi.mocked(ip.exitIpFor).mockResolvedValue({ ip: '192.0.2.1', country: 'US', source: 'cloudflare' });
        vi.mocked(details.exitIpSummary).mockReturnValue({ ip: 'IP 192.0.2.1', place: 'US', title: '' });
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(document.querySelector('.home-ip-btn')).not.toBeNull();
            const lookups = vi.mocked(ip.exitIpFor).mock.calls.length;
            vi.mocked(cache.getProxiesCached).mockResolvedValue({ Select: { all: ['HK'], now: 'HK' } });
            await vi.advanceTimersByTimeAsync(10_000);
            expect(document.querySelector('.home-ip-btn')).toBeNull();
            expect(document.getElementById('home-node-name')?.textContent).toBe('—');
            expect(ip.exitIpFor).toHaveBeenCalledTimes(lookups);
            vi.mocked(cache.getProxiesCached).mockResolvedValue({ Select: { all: ['HK'], now: 'HK' }, HK: { name: 'HK', history: [{ delay: 20 }] } });
            await vi.advanceTimersByTimeAsync(10_000);
            expect(document.querySelector('.home-ms-value')?.textContent).toBe('20 ms');
            expect(ip.exitIpFor).toHaveBeenCalledTimes(lookups + 1);
        } finally { stop(); appStore.set('uiGroupName', null); vi.useRealTimers(); document.body.innerHTML = ''; }
    });

    it('resumes a retired lookup even if the interrupting download already finished', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK' } });
        let finish;
        vi.mocked(ip.exitIpFor).mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        vi.mocked(ip.retryFailedExitIp).mockClear();
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(finish).toBeTypeOf('function');
            vi.mocked(ip.exitIpLookupGeneration).mockReturnValue(1);
            finish(null);
            await vi.advanceTimersByTimeAsync(0);
            await vi.advanceTimersByTimeAsync(10_000);
            expect(ip.exitIpFor).toHaveBeenCalledTimes(2);
            expect(ip.retryFailedExitIp).not.toHaveBeenCalled();
        } finally { finish?.(null); stop(); vi.clearAllTimers(); vi.useRealTimers(); document.body.innerHTML = ''; }
    });

    it.each([false, true])('waits through a long download batch without spending the IP retry (initial failure: %s)', async (initialFailure) => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        appStore.set('uiGroupName', null);
        appStore.set('uiPrimaryGroupName', null);
        vi.mocked(api.getConnections).mockResolvedValue({ connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK' } });
        vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(!initialFailure);
        vi.mocked(ip.exitIpFor).mockResolvedValue(null);
        const reads = vi.mocked(ip.exitIpFor).mock.calls.length;
        const retries = vi.mocked(ip.retryFailedExitIp).mock.calls.length;
        const stop = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(true);
            await vi.advanceTimersByTimeAsync(40_000);
            expect(ip.exitIpFor).toHaveBeenCalledTimes(reads + Number(initialFailure));
            expect(ip.retryFailedExitIp).toHaveBeenCalledTimes(retries);
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(false);
            vi.mocked(ip.exitIpFor).mockResolvedValue({ ip: '192.0.2.4', country: 'US', source: 'cloudflare' });
            vi.mocked(details.exitIpSummary).mockReturnValue({ ip: 'IP 192.0.2.4', place: 'US', title: '' });
            await vi.advanceTimersByTimeAsync(10_000);
            expect(document.querySelector('.home-ip-btn')?.textContent).toContain('192.0.2.4');
            expect(ip.retryFailedExitIp).toHaveBeenCalledTimes(retries + Number(initialFailure));
        } finally {
            stop();
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(false);
            vi.mocked(ip.exitIpFor).mockResolvedValue(null);
            vi.useRealTimers();
            document.body.innerHTML = '';
        }
    });

    it.each(['page', 'document'])('does not start a node read after Home becomes hidden during connection polling (%s)', async (hiddenBy) => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div></div>';
        let hidden = false;
        const visibility = vi.spyOn(document, 'hidden', 'get').mockImplementation(() => hidden);
        let finish;
        vi.mocked(api.getConnections).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
        const stop = initHomeStats();
        try {
            expect(api.getConnections).toHaveBeenCalledOnce();
            if (hiddenBy === 'page') document.querySelector('[data-page="home"]').classList.add('hidden');
            else hidden = true;
            finish({ connections: [] });
            await vi.advanceTimersByTimeAsync(0);
            expect(cache.getProxiesCached).not.toHaveBeenCalled();
            expect(api.getProxiesMerged).not.toHaveBeenCalled();
            hidden = false;
            document.querySelector('[data-page="home"]').classList.remove('hidden');
            await vi.advanceTimersByTimeAsync(2000);
            expect(cache.getProxiesCached).toHaveBeenCalledOnce();
        } finally {
            finish?.({ connections: [] }); stop(); visibility.mockRestore();
            vi.useRealTimers(); document.body.innerHTML = '';
        }
    });

    it('does not let a stopped instance update a newly mounted home', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div><span id="home-total-down"></span></div>';
        /** @type {(value: any) => void} */
        let finishOld = () => {};
        vi.mocked(api.getConnections).mockReturnValueOnce(new Promise((resolve) => { finishOld = resolve; }));
        const stopOld = initHomeStats();
        stopOld();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name" data-group="HK">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div><span id="home-total-down"></span></div>';
        vi.mocked(api.getConnections).mockResolvedValue({ downloadTotal: 1234, connections: [] });
        vi.mocked(cache.getProxiesCached).mockResolvedValue({ HK: { name: 'HK', history: [{ delay: 10 }] } });
        const stopNew = initHomeStats();
        try {
            await vi.advanceTimersByTimeAsync(0);
            const before = document.getElementById('home-total-down')?.textContent;
            expect(before).toContain('1.23 KB');
            const nodeReads = vi.mocked(cache.getProxiesCached).mock.calls.length;
            finishOld({ downloadTotal: 9999999, connections: [] });
            await vi.advanceTimersByTimeAsync(0);
            expect(document.getElementById('home-total-down')?.textContent).toBe(before);
            expect(cache.getProxiesCached).toHaveBeenCalledTimes(nodeReads);
        } finally {
            stopNew();
            vi.useRealTimers();
            document.body.innerHTML = '';
        }
    });

    it('drops connection counters from a core replaced while the request was pending', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="home"><div id="home-node"><span id="current-node-name">HK</span><span id="home-node-name"></span><span id="home-node-sub"></span></div><span id="home-total-down"></span><span id="home-total-up"></span><span id="home-conn-text"></span></div>';
        /** @type {(value: any) => void} */
        let finish = () => {};
        vi.mocked(api.getConnections).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
        const stop = initHomeStats();
        try {
            Bus.emit(Events.CORE_RESTARTED);
            finish({ downloadTotal: 999999, uploadTotal: 55555, connections: [{}] });
            await vi.advanceTimersByTimeAsync(0);
            expect(document.getElementById('home-total-down')?.textContent).toBe('—');
            expect(document.getElementById('home-conn-text')?.dataset.i18n).toBe('navConnections');
            expect(document.getElementById('home-conn-text')?.textContent).not.toBe('—');
        } finally {
            stop();
            vi.useRealTimers();
            document.body.innerHTML = '';
        }
    });

    it('splits a leading flag off a node name', () => {
        expect(splitFlag('🇭🇰 香港 03')).toEqual({ flag: '🇭🇰', label: '香港 03' });
        expect(splitFlag('🇭🇰')).toEqual({ flag: '', label: '🇭🇰' });
        expect(splitFlag('Tokyo 01')).toEqual({ flag: '', label: 'Tokyo 01' });
    });

    it('reads the newest delay and treats timeouts as none', () => {
        expect(lastDelay({ history: [{ delay: 40 }, { delay: 22 }] })).toBe(22);
        expect(lastDelay({ history: [{ delay: 0 }] })).toBeNull();
        expect(lastDelay({})).toBeNull();
    });

    it('offers the group\'s fastest real nodes, current one and groups left out', () => {
        const proxies = {
            Select: { all: ['Auto', 'DIRECT', 'Resolver', 'A', 'B', 'C', 'D'] },
            Auto: { all: ['A'], history: [{ delay: 5 }] },
            DIRECT: { type: 'Direct', history: [{ delay: 1 }] },
            A: { history: [{ delay: 60 }] },
            B: { history: [{ delay: 20 }] },
            C: { history: [{ delay: 0 }] },
            D: { history: [{ delay: 40 }] },
            Resolver: { type: 'Dns', history: [{ delay: 2 }] },
        };
        // Shown even when the current node is already the fastest.
        expect(lowerLatencyNodes(proxies, 'Select', 'B')).toEqual([{ name: 'D', delay: 40 }, { name: 'A', delay: 60 }]);
        expect(lowerLatencyNodes(proxies, 'Select', 'A')).toEqual([{ name: 'B', delay: 20 }, { name: 'D', delay: 40 }]);
        expect(lowerLatencyNodes(proxies, 'Select', 'X', 1)).toEqual([{ name: 'B', delay: 20 }]);
        expect(lowerLatencyNodes(proxies, 'missing', 'X')).toEqual([]);
    });

    it('takes the alternatives from the Selector the current node sits in', () => {
        const proxies = {
            GFW: { type: 'Selector', all: ['Manual', 'Auto', 'DIRECT'], now: 'Manual' },
            Manual: { type: 'Selector', all: ['SG', 'TW', 'JP'], now: 'SG' },
            Auto: { type: 'URLTest', all: ['SG', 'TW'], now: 'TW' },
            Fallback: { type: 'Selector', all: ['Auto'], now: 'Auto' },
            SG: { history: [{ delay: 80 }] },
            TW: { history: [{ delay: 60 }] },
            JP: { history: [{ delay: 120 }] },
        };
        expect(altsGroup(proxies, 'GFW')).toBe('Manual');
        expect(lowerLatencyNodes(proxies, 'GFW', 'SG')).toEqual([]);
        expect(lowerLatencyNodes(proxies, altsGroup(proxies, 'GFW'), 'SG')).toEqual([{ name: 'TW', delay: 60 }, { name: 'JP', delay: 120 }]);
        // An automatic group's pick cannot be switched by hand: stay above it.
        expect(altsGroup(proxies, 'Fallback')).toBe('Fallback');
        expect(altsGroup(proxies, 'Manual')).toBe('Manual');
        expect(altsGroup(proxies, 'missing')).toBe('missing');
        // A selection cycle ends the walk.
        expect(altsGroup({ A: { type: 'Selector', all: ['B'], now: 'B' }, B: { type: 'Selector', all: ['A'], now: 'A' } }, 'A')).toBe('B');
    });
});
