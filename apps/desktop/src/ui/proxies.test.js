import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

// Tests for proxies.js: the provider poller and the failover switch.

// ─── Mock all proxies.js dependencies ──────────────────────────────────────
// The tests drive the poller and handleFailoverAction through the mocks below;
// all other imports are mocked as no-ops so the module loads cleanly.

// NOTE: Can't use importOriginal() because it loads the real api.js module graph
// (websocket.js, events.js, etc.) which requires logger exports not mocked here.
vi.mock('../api.js', () => ({
    testProxy: vi.fn(),
    abortLatencyTests: vi.fn(),
    closeAllConnections: vi.fn().mockResolvedValue(undefined),
    getConfig: vi.fn().mockResolvedValue({ mode: 'rule' }),
    invoke: vi.fn(),
    getLatencyTestSignal: vi.fn(),
    resetLatencyTestController: vi.fn(),
    restartCore: vi.fn(),
    getProxies: vi.fn(),
    getProxiesMerged: vi.fn().mockImplementation((data) => Promise.resolve(data)),
    freshProxyRecords: vi.fn((data) => data?.proxies || {}),
    cachedProxyRecords: vi.fn(() => null),
    expireProviderSnapshot: vi.fn(),
    providerSnapshot: vi.fn(() => 0),
    SPECIAL_PROXY_NAMES: Object.freeze(new Set(['DIRECT', 'REJECT', 'REJECT-DROP', 'COMPATIBLE', 'PASS', 'PASS-RULE'])),
    proxySwitchMark: vi.fn(() => 0),
    proxySwitchedSince: vi.fn(() => false),
    isLatestSwitch: vi.fn(() => true),
    coreReplacements: vi.fn(() => 0),
    providerGeneration: vi.fn(() => 0),
    clearProviderCache: vi.fn(),
    canProbeProxyName: vi.fn(() => true),
    // Like api.js: the switch counts as started, then waits for its turn,
    // where canSend may drop it; switchProxy stands for the core's answer.
    ...(() => {
        let starts = 0;
        const api = {
            switchProxy: vi.fn(),
            proxySwitchStartCount: vi.fn(() => starts),
            SWITCH_BUSY: 'busy',
            switchProxyResult: vi.fn(async (group, name, opts = {}) => {
                starts += 1;
                if (opts.canSend && !opts.canSend()) return { ok: false, reason: 'busy', seq: starts };
                try {
                    return { ok: !!(await api.switchProxy(group, name)), reason: null, seq: starts };
                } catch (error) {
                    return { ok: false, reason: error, error, seq: starts };
                }
            }),
        };
        return api;
    })(),
}));

vi.mock('../utils/logger.js', () => ({ proxyLogger: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() } }));
vi.mock('../utils/sanitize.js', () => ({ escapeHtml: vi.fn(s => s) }));
vi.mock('../utils/format.js', () => ({ getDelayColorClass: vi.fn(() => '') }));
vi.mock('../utils/array.js', () => ({ buildLatencyPriorityQueue: vi.fn(() => []) }));
vi.mock('../utils/debounce.js', () => ({ debounce: vi.fn(fn => fn) }));
// The figures land at once: these tests check what a card ends up showing, and
// the glide between two figures (utils/number-tween.js, tested on its own)
// would only delay it.
vi.mock('../utils/number-tween.js', () => ({
    tweenText: (/** @type {HTMLElement | null} */ el, /** @type {string} */ text) => { if (el) el.textContent = text; },
    settleTween: () => {},
    cancelTween: () => {},
}));
vi.mock('../i18n.js', () => ({
    translations: { en: {}, zh: {} },
    currentLang: 'en',
    getDirection: vi.fn(() => 'ltr'),
    // Read as fields (t.loadingNodes) and called with a key (t('failoverSwitched')).
    t: Object.assign(vi.fn((key) => key), { loadingNodes: 'Loading…', noGroupsFound: 'No groups', providerPollExhausted: 'Exhausted', retry: 'Retry' }),
}));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn(), showConfirmModal: vi.fn() }));
vi.mock('./icons.js', () => ({ SVG_ICONS: { loading: '', loadingSmall: '<svg class="animate-spin"></svg>' }, svgElement: () => document.createElementNS('http://www.w3.org/2000/svg', 'svg') }));
vi.mock('./3d-effect.js', () => ({ setup3DEffect: vi.fn() }));
vi.mock('../utils/roving-tabindex.js', () => ({ createRovingTabindex: vi.fn(() => ({ destroy: vi.fn() })), setItemTabStop: vi.fn() }));
vi.mock('@zephyr/shared', () => ({ COMMANDS: { GET_SETTINGS: 'get_settings', GET_SYS_PROXY: 'get_sys_proxy', GET_CORE_INSTANCE_REVISION: 'get_core_instance_revision' } }));
vi.mock('./cache.js', () => ({
    getConfigCached: vi.fn(),
    getProxiesCached: vi.fn(),
    getSettingsCached: vi.fn(),
    invalidateProxiesCache: vi.fn(), invalidateCoreCaches: vi.fn(), invalidateConfigCache: vi.fn(), invalidateConfigCacheOnly: vi.fn(),
    proxiesCacheRevision: vi.fn(() => 0),
}));
vi.mock('./state.js', () => {
    const watchers = new Map();
    return { appStore: { get: vi.fn(), set: vi.fn(), subscribe: vi.fn(),
        watchEach: (key, callback) => { watchers.set(key, callback); return () => watchers.delete(key); },
        emitEach: (key, value) => watchers.get(key)?.(value),
    } };
});
vi.mock('./prism.js', () => ({
    smartScore: vi.fn(), smartNextInterval: vi.fn(), smartSelectBest: vi.fn(),
    smartRank: vi.fn(), smartConfig: vi.fn(), failoverReport: vi.fn(),
}));
vi.mock('./proxy-groups.js', async () => ({
    ...await vi.importActual('./proxy-groups.js'),
    fetchProxyGroups: vi.fn(),
    isWritableGroupType: vi.fn(() => true),
}));
vi.mock('./unlock/runner.js', async (importOriginal) => {
    const actual = /** @type {any} */ (await importOriginal());
    return { ...actual, reconcileUnlockResults: vi.fn(actual.reconcileUnlockResults) };
});
vi.mock('./speed-test.js', () => ({
    onSpeedTestChange: vi.fn(() => () => {}), speedOf: vi.fn(() => null), reconcileSpeedResults: vi.fn(),
    isSpeedTestRunning: vi.fn(() => false), isSpeedTestBusy: vi.fn(() => false),
    speedTestProgress: vi.fn(() => null), speedTestFraction: vi.fn(() => 0),
    startSpeedTest: vi.fn(), stopSpeedTest: vi.fn(), sortBySpeed: vi.fn(),
    readSpeedTestSettings: vi.fn(async () => ({})), maxTrafficBytes: vi.fn(() => 0),
}));
vi.mock('./events.js', () => ({
    Bus: { on: vi.fn(), off: vi.fn(), emit: vi.fn(), offAll: vi.fn() },
    Events: { DIAGNOSTICS_INVALIDATED: 'diagnostics-invalidated' },
}));
vi.mock('./proxy-memory.js', () => ({
    saveProxySelection: vi.fn(),
    savePrimaryGroupPreference: vi.fn(),
}));
vi.mock('./run-config-cache.js', () => ({ invalidateRunConfigCache: vi.fn() }));
vi.mock('./lifecycle.js', () => ({ postRestartRecovery: vi.fn(), restartedProfile: vi.fn(() => ''), withPageBusy: (fn) => fn() }));
vi.mock('./observed-group.js', () => ({
    startObservedGroupWatcher: vi.fn(),
    stopObservedGroupWatcher: vi.fn(),
    resetObservedGroup: vi.fn(),
}));
vi.mock('./navigation.js', () => ({ switchPage: vi.fn() }));
vi.mock('./tun.js', () => ({ syncTunMirrors: vi.fn() }));
vi.mock('./tray.js', () => ({ updateTrayStatus: vi.fn(async () => {}) }));
vi.mock('./known-selection.js', () => {
    const knownSelectionRevision = vi.fn(() => 0);
    return {
        noteKnownSelection: vi.fn(),
        knownSelectionRevision,
        // Any revision change counts here as a record for the running profile.
        knownSelectionChangedSince: vi.fn((since) => knownSelectionRevision() > since),
    };
});

// Import after mocks are set up
import { switchProxy, invoke, getProxies, getConfig, proxySwitchedSince, providerGeneration, coreReplacements } from '../api.js';
import { proxyLogger } from '../utils/logger.js';
import { getConfigCached, getProxiesCached, getSettingsCached, invalidateConfigCacheOnly, invalidateCoreCaches, invalidateProxiesCache, proxiesCacheRevision } from './cache.js';
import { Bus } from './events.js';
import { fetchProxyGroups } from './proxy-groups.js';
import { saveProxySelection } from './proxy-memory.js';
import { appStore } from './state.js';
import { knownSelectionRevision } from './known-selection.js';
import { startProviderPoll, stopProviderPoll, handleFailoverAction, syncCoreConfig, renderProxies, updateSysProxyUI, initProxyControls, syncProxiesLive, stopProxiesLiveSync, startProxiesLiveSync, applySmartSortToDom } from './proxies.js';
import { reconcileSpeedResults, sortBySpeed } from './speed-test.js';
import { reconcileUnlockResults } from './unlock/runner.js';
import { smartRank, smartScore } from './prism.js';

// Registered when the module loads, before any test clears the mocks.
const onDiagnosticsInvalidated = vi.mocked(Bus.on).mock.calls.find(([name]) => name === 'diagnostics-invalidated')?.[1];

describe('proxy configuration readiness', () => {
    it('retries configuration-pending proxies even when the config request fails first', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<section data-page="proxies"><div id="proxies-list"></div></section>';
        let rejectProxy;
        getConfigCached.mockRejectedValueOnce(new Error('temporary config failure'));
        getProxiesCached.mockImplementationOnce(() => new Promise((_resolve, reject) => { rejectProxy = reject; }));
        const rendering = renderProxies();
        try {
            await vi.advanceTimersByTimeAsync(0);
            rejectProxy(Object.assign(new Error('pending'), { name: 'ProxyConfigurationPending' }));
            await rendering;
            expect(document.getElementById('proxies-list').getAttribute('aria-busy')).toBe('true');
            expect(document.getElementById('restart-core-btn')).toBeNull();
        } finally { rejectProxy?.(new Error('cleanup')); await rendering; stopProviderPoll(); vi.clearAllTimers(); vi.useRealTimers(); document.body.innerHTML = ''; }
    });
    it('waits for search rendering during settings or confirmation and rejects changed membership', async () => {
        const { showConfirmModal, showNotification } = await import('./notifications.js');
        const { startSpeedTest, readSpeedTestSettings } = await import('./speed-test.js');
        const values = new Map([['uiGroupName', 'Main'], ['currentOutboundMode', 'rule'], ['currentSortMode', 'default'], ['speedTestEnabled', true]]);
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        const data = { proxies: {
            Main: { type: 'Selector', all: ['Z', 'A'], now: 'A' },
            Z: { type: 'Shadowsocks', history: [{ delay: 40 }] },
            A: { type: 'Shadowsocks', history: [{ delay: 20 }] },
        } };
        const resolved = { uiGroupName: 'Main', mainGroup: 'Main', current: 'A', proxies: ['Z', 'A'], groups: [] };
        getProxiesCached.mockReset().mockResolvedValue(data);
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        getSettingsCached.mockReset().mockResolvedValue({});
        fetchProxyGroups.mockReset().mockResolvedValue(resolved);
        providerGeneration.mockReturnValue(0);
        readSpeedTestSettings.mockReset().mockResolvedValue({ maxSecs: 5, file: null });
        startSpeedTest.mockReset().mockResolvedValue(undefined);
        document.body.innerHTML = '<section data-page="proxies"><input id="proxy-search"><button id="test-all-btn"></button><button id="speed-test-btn"><span id="speed-test-label"></span></button><div id="proxies-list"></div></section>';
        initProxyControls();
        let confirm;
        let finishRead;
        let finishSettings;
        let rendering;
        try {
            for (const [phase, changed] of [['before', false], ['before', true], ['after', false], ['after', true]]) {
                document.getElementById('proxy-search').value = '';
                fetchProxyGroups.mockResolvedValue(resolved);
                await renderProxies();
                startSpeedTest.mockClear();
                showNotification.mockClear();
                confirm = undefined;
                finishRead = undefined;
                finishSettings = undefined;
                readSpeedTestSettings.mockReset().mockResolvedValue({ maxSecs: 5, file: null });
                if (phase === 'before') readSpeedTestSettings.mockImplementationOnce(() => new Promise((resolve) => { finishSettings = resolve; }));
                showConfirmModal.mockReset().mockImplementation(() => new Promise((resolve) => { confirm = resolve; }));
                document.getElementById('speed-test-btn').click();
                if (phase === 'before') await vi.waitFor(() => expect(finishSettings).toBeTypeOf('function'));
                else await vi.waitFor(() => expect(confirm).toBeTypeOf('function'));
                getProxiesCached.mockImplementationOnce(() => new Promise((resolve) => { finishRead = resolve; }));
                document.getElementById('proxy-search').value = 'A';
                if (changed) fetchProxyGroups.mockResolvedValue({ ...resolved, proxies: ['A'] });
                rendering = renderProxies();
                if (phase === 'before') finishSettings({ maxSecs: 5, file: null });
                else confirm(true);
                await new Promise((resolve) => setTimeout(resolve, 0));
                expect(startSpeedTest).not.toHaveBeenCalled();
                if (phase === 'before') expect(showConfirmModal).not.toHaveBeenCalled();
                expect(showNotification).not.toHaveBeenCalledWith('speedTestGroupChanged', 'info');
                finishRead(data);
                await rendering;
                if (phase === 'before' && !changed) {
                    await vi.waitFor(() => expect(confirm).toBeTypeOf('function'));
                    confirm(true);
                }
                await vi.waitFor(() => expect(document.getElementById('speed-test-btn').disabled).toBe(false));
                if (changed) {
                    expect(startSpeedTest).not.toHaveBeenCalled();
                    if (phase === 'before') expect(showConfirmModal).not.toHaveBeenCalled();
                    else expect(showNotification).toHaveBeenCalledWith('speedTestGroupChanged', 'info');
                } else expect(startSpeedTest).toHaveBeenCalledExactlyOnceWith(['Z', 'A'], { maxSecs: 5, file: null });
            }
            // A background read finds new members while their redraw waits for
            // the pointer: the download test takes them, not a node that left.
            document.getElementById('proxy-search').value = '';
            fetchProxyGroups.mockResolvedValue(resolved);
            await renderProxies();
            startSpeedTest.mockClear();
            showConfirmModal.mockReset().mockResolvedValue(true);
            const list = document.getElementById('proxies-list');
            list.dispatchEvent(new Event('pointerenter'));
            getProxiesCached.mockResolvedValue({ proxies: { ...data.proxies, Main: { ...data.proxies.Main, all: ['A', 'Y'] }, Y: { type: 'Shadowsocks', history: [{ delay: 30 }] } } });
            await syncProxiesLive();
            expect([...list.querySelectorAll(':scope > [data-name]')].map((el) => el.dataset.name)).toEqual(['Z', 'A']);
            document.getElementById('speed-test-btn').click();
            await vi.waitFor(() => expect(startSpeedTest).toHaveBeenCalledExactlyOnceWith(['A', 'Y'], { maxSecs: 5, file: null }));
            // The members come back before the redraw: so does the test.
            startSpeedTest.mockClear();
            getProxiesCached.mockResolvedValue(data);
            await syncProxiesLive();
            await vi.waitFor(() => expect(document.getElementById('speed-test-btn').disabled).toBe(false));
            document.getElementById('speed-test-btn').click();
            await vi.waitFor(() => expect(startSpeedTest).toHaveBeenCalledExactlyOnceWith(['Z', 'A'], { maxSecs: 5, file: null }));
            list.dispatchEvent(new Event('pointerleave'));
        } finally {
            finishSettings?.({ maxSecs: 5, file: null }); confirm?.(false); finishRead?.(data); await rendering;
            await new Promise((resolve) => setTimeout(resolve, 0));
            confirm?.(false);
            stopProviderPoll();
            appStore.get.mockReset(); appStore.set.mockReset(); getProxiesCached.mockReset();
            getConfigCached.mockReset(); getSettingsCached.mockReset(); document.body.innerHTML = '';
        }
    });

    it('hides the search clear button on Esc at once, before the redraw runs', async () => {
        document.body.innerHTML = '<section data-page="proxies"><input id="proxy-search"><button id="proxy-search-clear" class="hidden"></button><button id="test-all-btn"></button><button id="speed-test-btn"><span id="speed-test-label"></span></button><div id="proxies-list"></div></section>';
        initProxyControls();
        const input = /** @type {HTMLInputElement} */ (document.getElementById('proxy-search'));
        const clear = document.getElementById('proxy-search-clear');
        try {
            input.value = 'hk';
            input.dispatchEvent(new Event('input'));
            expect(clear.classList.contains('hidden')).toBe(false);
            input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
            expect(input.value).toBe('');
            expect(clear.classList.contains('hidden')).toBe(true);
        } finally {
            await renderProxies().catch(() => {});
            stopProviderPoll(); document.body.innerHTML = '';
        }
    });
    it('shows nothing of the download speed test while it is off, and all of it once on', async () => {
        const { sortBySpeed, speedOf } = await import('./speed-test.js');
        const values = new Map([['uiGroupName', 'Main'], ['currentOutboundMode', 'rule'], ['currentSortMode', 'speed'], ['speedTestEnabled', false]]);
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        providerGeneration.mockReturnValue(0);
        const data = { proxies: {
            Main: { type: 'Selector', all: ['Z', 'A'], now: 'A' },
            Z: { type: 'Shadowsocks', history: [{ delay: 40 }] },
            A: { type: 'Shadowsocks', history: [{ delay: 20 }] },
        } };
        getProxiesCached.mockReset().mockResolvedValue(data);
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        getSettingsCached.mockReset().mockResolvedValue({});
        fetchProxyGroups.mockReset().mockResolvedValue({ uiGroupName: 'Main', mainGroup: 'Main', current: 'A', proxies: ['Z', 'A'], groups: [] });
        sortBySpeed.mockClear();
        // A result left from before: never drawn while the test is off.
        speedOf.mockImplementation(() => ({ state: 'done', mbps: 12.3 }));
        document.body.innerHTML = '<section data-page="proxies"><input id="proxy-search"><button id="test-all-btn"></button><button id="speed-test-btn"><span id="speed-test-label"></span></button><div id="proxies-list"></div></section>';
        try {
            initProxyControls();
            await renderProxies();
            expect(document.getElementById('speed-test-btn').classList.contains('hidden')).toBe(true);
            expect(document.querySelector('#proxies-list .node-speed-btn')).toBeNull();
            expect(document.querySelector('#proxies-list .proxy-speed, #proxies-list .proxy-speed-progress')).toBeNull();
            expect(document.querySelector('#proxies-list .node-retest-btn')).not.toBeNull();
            // The saved "By Download Speed" sorts as the default order, and is kept.
            expect(sortBySpeed).not.toHaveBeenCalled();
            expect([...document.querySelectorAll('#proxies-list [data-name]')].map((el) => el.dataset.name)).toEqual(['Z', 'A']);
            expect(values.get('currentSortMode')).toBe('speed');

            values.set('speedTestEnabled', true);
            sortBySpeed.mockImplementationOnce((names) => names.reverse());
            await renderProxies();
            expect(document.getElementById('speed-test-btn').classList.contains('hidden')).toBe(false);
            expect(document.querySelectorAll('#proxies-list .node-speed-btn')).toHaveLength(2);
            expect(document.querySelector('#proxies-list .proxy-speed')).not.toBeNull();
            expect(sortBySpeed).toHaveBeenCalled();
            expect([...document.querySelectorAll('#proxies-list [data-name]')].map((el) => el.dataset.name)).toEqual(['A', 'Z']);
        } finally {
            speedOf.mockImplementation(() => null);
            stopProviderPoll();
            appStore.get.mockReset(); appStore.set.mockReset(); getProxiesCached.mockReset();
            getConfigCached.mockReset(); getSettingsCached.mockReset(); document.body.innerHTML = '';
        }
    });

    it.each(['sort', 'sort-inflight', 'provider', 'pending', 'group'])('checks queued card membership after a %s refresh', async (change) => {
        const { switchProxyResult } = await import('../api.js');
        const values = new Map([['uiGroupName', 'Main'], ['currentOutboundMode', 'rule'], ['currentSortMode', 'default']]);
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        providerGeneration.mockReturnValue(0);
        const data = { proxies: {
            Main: { type: 'Selector', all: ['Z', 'A'], now: 'A' },
            Z: { type: 'Shadowsocks', history: [{ delay: 40 }] },
            A: { type: 'Shadowsocks', history: [{ delay: 20 }] },
        } };
        const resolved = { uiGroupName: 'Main', mainGroup: 'Main', current: 'A', proxies: ['Z', 'A'], groups: [] };
        getProxiesCached.mockReset().mockResolvedValue(data);
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        getSettingsCached.mockReset().mockResolvedValue({});
        fetchProxyGroups.mockReset().mockResolvedValue(resolved);
        switchProxy.mockReset().mockResolvedValue(false);
        document.body.innerHTML = '<section data-page="proxies"><div id="proxies-list"></div></section>';
        let release;
        let finishRender;
        let rendering;
        const held = new Promise((resolve) => { release = resolve; });
        switchProxyResult.mockImplementationOnce(async (group, name, options) => {
            await held;
            await options.prepare();
            if (options.canSend()) await switchProxy(group, name);
            return { ok: false, reason: 'test refusal', seq: 1 };
        });
        let switching;
        try {
            await renderProxies();
            const card = document.querySelector('[data-name="Z"] .proxy-card');
            expect(card).not.toBeNull();
            switching = card.onclick(new MouseEvent('click'));
            if (change.startsWith('sort')) values.set('currentSortMode', 'name');
            if (change === 'provider') providerGeneration.mockReturnValue(1);
            if (change === 'pending') getProxiesCached.mockRejectedValue(Object.assign(new Error('pending'), { name: 'ProxyConfigurationPending' }));
            if (change === 'group') fetchProxyGroups.mockResolvedValue({ ...resolved, uiGroupName: 'Other', mainGroup: 'Other' });
            if (change === 'sort-inflight') {
                getProxiesCached.mockImplementationOnce(() => new Promise((resolve) => { finishRender = resolve; }));
                rendering = renderProxies();
                release();
                await new Promise((resolve) => setTimeout(resolve, 0));
                expect(switchProxy).not.toHaveBeenCalled();
                finishRender(data);
                await rendering;
            } else await renderProxies();
            if (change === 'sort' || change === 'provider') expect(document.querySelector('[data-name="Z"] .proxy-card')).toBe(card);
            if (change === 'pending') expect(document.getElementById('proxies-list').getAttribute('aria-busy')).toBe('true');
            release();
            await switching;
            if (change.startsWith('sort')) expect(switchProxy).toHaveBeenCalledExactlyOnceWith('Main', 'Z');
            else expect(switchProxy).not.toHaveBeenCalled();
        } finally {
            finishRender?.(data); release?.(); await rendering; await switching; stopProviderPoll();
            providerGeneration.mockReturnValue(0); appStore.get.mockReset(); appStore.set.mockReset();
            getProxiesCached.mockReset(); getConfigCached.mockReset(); getSettingsCached.mockReset();
            document.body.innerHTML = '';
        }
    });

    it('shows core stopped even when the OS proxy query fails', async () => {
        document.body.innerHTML = '<main id="app-main-container" class="core-down"><span id="proxy-status-text">On</span><input id="sys-proxy-toggle" type="checkbox" checked></main>';
        invoke.mockRejectedValueOnce(new Error('OS query failed'));
        await updateSysProxyUI();
        expect(invoke).toHaveBeenCalledWith('get_sys_proxy');
        expect(document.getElementById('proxy-status-text').dataset.i18n).toBe('coreNotRunning');
        expect(document.getElementById('sys-proxy-toggle').checked).toBe(true);
        document.body.innerHTML = '';
    });
    it.each([false, true])('waits and retries without a restart action while configuration is pending (existing=%s)', async (existing) => {
        vi.useFakeTimers();
        document.body.innerHTML = '<section data-page="proxies"><div id="proxies-list"></div></section>';
        const list = document.getElementById('proxies-list');
        if (existing) list.innerHTML = '<div data-name="old-node">Existing node</div>';
        const card = list.firstElementChild;
        getProxiesCached.mockReset().mockRejectedValue(Object.assign(new Error('pending'), { name: 'ProxyConfigurationPending' }));
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        const visibility = vi.spyOn(document, 'hidden', 'get').mockReturnValue(false);
        try {
            await renderProxies();
            if (existing) expect(list.firstElementChild).toBe(card);
            else expect(document.getElementById('proxies-loading-state')).not.toBeNull();
            expect(list.getAttribute('aria-busy')).toBe('true');
            if (existing) expect(card.getAttribute('aria-disabled')).toBe('true');
            expect(list.querySelector('button')).toBeNull();
            await vi.advanceTimersByTimeAsync(1500);
            expect(getProxiesCached).toHaveBeenCalledTimes(2);
            expect(list.querySelector('button')).toBeNull();
            stopProviderPoll();
            await vi.advanceTimersByTimeAsync(9000);
            expect(getProxiesCached).toHaveBeenCalledTimes(2);
            expect(document.getElementById('restart-core-btn')).toBeNull();
        } finally {
            stopProviderPoll(); visibility.mockRestore(); vi.clearAllTimers(); vi.useRealTimers();
            getProxiesCached.mockReset(); getConfigCached.mockReset(); document.body.innerHTML = '';
        }
    });

    it.each([false, true])('offers an enabled restart after bounded configuration waiting (existing=%s)', async (existing) => {
        vi.useFakeTimers();
        stopProviderPoll();
        document.body.innerHTML = '<section data-page="proxies"><div id="proxies-list"></div></section>';
        const list = document.getElementById('proxies-list');
        if (existing) list.innerHTML = '<div data-name="old-node"><button>Old action</button></div>';
        const card = list.firstElementChild;
        getProxiesCached.mockReset().mockRejectedValue(Object.assign(new Error('pending'), { name: 'ProxyConfigurationPending' }));
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        const visibility = vi.spyOn(document, 'hidden', 'get').mockReturnValue(false);
        try {
            await renderProxies();
            await vi.advanceTimersByTimeAsync(29_999);
            expect(list.querySelector('.configuration-recovery')).toBeNull();
            await vi.advanceTimersByTimeAsync(1501);
            const restart = list.querySelector('.configuration-recovery button');
            expect(restart).not.toBeNull();
            expect(restart.disabled).toBe(false);
            expect(restart.textContent).toBe('Restart Core');
            expect(list.hasAttribute('aria-busy')).toBe(false);
            if (existing) {
                expect(list.firstElementChild).toBe(card);
                expect(card.getAttribute('aria-disabled')).toBe('true');
                expect(card.querySelector('button').disabled).toBe(true);
            }
            const attempts = getProxiesCached.mock.calls.length;
            await vi.advanceTimersByTimeAsync(5000);
            expect(getProxiesCached).toHaveBeenCalledTimes(attempts);
        } finally {
            stopProviderPoll(); visibility.mockRestore(); vi.clearAllTimers(); vi.useRealTimers();
            getProxiesCached.mockReset(); getConfigCached.mockReset(); document.body.innerHTML = '';
        }
    });

    it('renders the group mismatch dismiss control with a centered SVG icon', async () => {
        document.body.innerHTML = '<section data-page="proxies"><div id="group-explanation-bar" class="hidden"></div><div id="proxies-list"></div></section>';
        const proxyMap = {
            Proxy: { type: 'Selector', all: ['n1'], now: 'n1' },
            Other: { type: 'Selector', all: ['n2'], now: 'n2' },
            n1: { type: 'Shadowsocks', history: [] },
            n2: { type: 'Shadowsocks', history: [] },
        };
        getProxiesCached.mockReset().mockResolvedValue({ proxies: proxyMap });
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        fetchProxyGroups.mockReset().mockResolvedValue({
            proxies: ['n2'],
            allGroups: ['Proxy', 'Other'],
            uiGroupName: 'Other',
            effectiveGroupName: 'Proxy',
            providerLoading: false,
        });
        try {
            await renderProxies();
            const bar = document.getElementById('group-explanation-bar');
            expect(bar?.classList.contains('hidden')).toBe(false);
            const dismiss = bar?.querySelector('.group-mismatch-close');
            expect(dismiss).not.toBeNull();
            expect(dismiss?.querySelector('svg[aria-hidden="true"] path')).not.toBeNull();
            expect(dismiss?.textContent).toBe('');
        } finally {
            getProxiesCached.mockReset();
            getConfigCached.mockReset();
            fetchProxyGroups.mockReset();
            document.body.innerHTML = '';
        }
    });
});

describe('core selection reconciliation', () => {
    it('does not replay a mode read across an away-and-back mode change', async () => {
        const values = new Map([['currentOutboundMode', 'global']]);
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        let finish;
        getConfig.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        document.body.innerHTML = '';
        const reading = syncCoreConfig();
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            appStore.emitEach('isNetworkUpdating', true);
            values.set('currentOutboundMode', 'rule');
            appStore.emitEach('isNetworkUpdating', false);
            appStore.emitEach('isNetworkUpdating', true);
            values.set('currentOutboundMode', 'global');
            appStore.emitEach('isNetworkUpdating', false);
            finish({ mode: 'rule' });
            await reading;
            expect(values.get('currentOutboundMode')).toBe('global');
        } finally { finish?.({}); await reading; appStore.get.mockReset(); appStore.set.mockReset(); }
    });
    it.each([false, true])('publishes observed TUN only without an unanswered PATCH (unconfirmed=%s)', async (unconfirmed) => {
        const values = /** @type {Map<string, unknown>} */ (new Map([['isNetworkUpdating', true], ['isTunEnabled', false], ['currentOutboundMode', 'rule']]));
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        getConfig.mockResolvedValueOnce({ tun: { enable: true } });
        invoke.mockReset().mockImplementation(async (command) => command === 'get_core_instance_revision' ? 1 : null);
        document.body.innerHTML = '<input id="tun-proxy-toggle" type="checkbox"><span id="tun-status-text"></span>';
        if (unconfirmed) document.getElementById('tun-proxy-toggle').dataset.tunUnconfirmedInstance = '1';
        try {
            await syncCoreConfig(undefined, { owningNetworkChange: true });
            expect(values.get('isTunEnabled')).toBe(!unconfirmed);
            expect(document.getElementById('tun-proxy-toggle').checked).toBe(!unconfirmed);
        } finally { appStore.get.mockReset(); appStore.set.mockReset(); invoke.mockReset().mockResolvedValue(null); }
    });

    it.each([
        ['1', 1, 1, false], ['1', 2, 2, true], ['1', null, null, false],
        ['1', 1, 2, false], ['1', 2, 3, false], ['unknown', 2, 2, false],
    ])('clears TUN uncertainty only for a stable new native instance (%s, %s -> %s)', async (marker, before, after, cleared) => {
        const values = /** @type {Map<string, unknown>} */ (new Map([['isNetworkUpdating', true], ['isTunEnabled', false], ['currentOutboundMode', 'rule']]));
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        coreReplacements.mockReturnValue(4); // A renderer restart attempt is not native replacement proof.
        getConfig.mockReset().mockResolvedValue({ tun: { enable: true } });
        let reads = 0;
        invoke.mockReset().mockImplementation(async (command) => command === 'get_core_instance_revision' ? (++reads === 1 ? before : after) : null);
        document.body.innerHTML = '<input id="tun-proxy-toggle" type="checkbox"><span id="tun-status-text"></span>';
        const toggle = document.getElementById('tun-proxy-toggle');
        toggle.dataset.tunUnconfirmedInstance = marker;
        toggle.indeterminate = true;
        try {
            await syncCoreConfig(undefined, { owningNetworkChange: true });
            expect(reads).toBe(2);
            expect(values.get('isTunEnabled')).toBe(cleared);
            expect(toggle.checked).toBe(cleared);
            expect(toggle.indeterminate).toBe(!cleared);
            expect(toggle.dataset.tunUnconfirmedInstance).toBe(cleared ? undefined : marker);
        } finally {
            coreReplacements.mockReturnValue(0); getConfig.mockReset().mockResolvedValue({ mode: 'rule' });
            appStore.get.mockReset(); appStore.set.mockReset(); invoke.mockReset().mockResolvedValue(null); document.body.innerHTML = '';
        }
    });
    it('does not overwrite TUN from a read started while a network change was running', async () => {
        const values = /** @type {Map<string, unknown>} */ (new Map([['isNetworkUpdating', true], ['isTunEnabled', false], ['currentOutboundMode', 'rule']]));
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        let answer = (/** @type {any} */ _value) => {};
        getConfig.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
        document.body.innerHTML = '<input id="tun-proxy-toggle" type="checkbox"><span id="tun-status-text"></span>';
        const toggle = document.getElementById('tun-proxy-toggle');
        const syncing = syncCoreConfig();
        try {
            values.set('isTunEnabled', true);
            values.set('isNetworkUpdating', false);
            toggle.checked = true;
            answer({ tun: { enable: false } });
            await syncing;
            expect(values.get('isTunEnabled')).toBe(true);
            expect(toggle.checked).toBe(true);
        } finally { answer({}); appStore.get.mockReset(); appStore.set.mockReset(); }
    });
    it.each(['none', 'group', 'reload', 'mode', 'pending'])('does not replace a newer selection (change=%s)', async (change) => {
        const values = new Map([['currentOutboundMode', 'rule'], ['uiGroupName', 'Old']]);
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        /** @type {(value: any) => void} */
        let answer = () => {};
        fetchProxyGroups.mockClear();
        fetchProxyGroups.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
        document.body.innerHTML = '<span id="current-node-name" data-home-switch-pending="1">new node</span>';
        try {
            const syncing = change === 'pending' ? syncCoreConfig() : syncCoreConfig(() => true);
            await vi.waitFor(() => expect(fetchProxyGroups).toHaveBeenCalled());
            if (change === 'group') values.set('uiGroupName', 'New');
            if (change === 'reload') providerGeneration.mockReturnValue(1);
            if (change === 'mode') values.set('currentOutboundMode', 'global');
            answer({ uiGroupName: 'Old', current: 'old node', data: { proxies: { Old: { now: 'old node' } } } });
            await syncing;
            expect(document.getElementById('current-node-name').textContent).toBe(change === 'none' ? 'old node' : 'new node');
            expect(document.getElementById('current-node-name').hasAttribute('data-home-switch-pending')).toBe(change !== 'none');
        } finally {
            appStore.get.mockReset();
            appStore.set.mockReset();
            fetchProxyGroups.mockClear();
            providerGeneration.mockReturnValue(0);
        }
    });
});

describe('Provider poller state machine', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        stopProviderPoll(); // Reset all poller state
    });

    afterEach(() => {
        stopProviderPoll();
        vi.useRealTimers();
    });

    // ─── Cancellation ───────────────────────────────────────────────────
    describe('cancellation', () => {
        it('stopProviderPoll prevents scheduled timer callback from executing', () => {
            vi.useFakeTimers();

            startProviderPoll('MyGroup', 'MyGroup', 0);
            stopProviderPoll();

            vi.advanceTimersByTime(5000);

            expect(getProxies).not.toHaveBeenCalled();
        });

        it('stopProviderPoll during in-flight await prevents stale update', async () => {
            vi.useFakeTimers();

            // Make getProxies return a promise that we control
            let resolveGetProxies;
            getProxies.mockReturnValue(new Promise(r => { resolveGetProxies = r; }));

            startProviderPoll('MyGroup', 'MyGroup', 0);
            vi.advanceTimersByTime(1500); // Fire the timer

            // getProxies is now in-flight — cancel while awaiting
            stopProviderPoll();

            // Resolve the in-flight promise — should be ignored due to generation check
            resolveGetProxies({ proxies: { MyGroup: { type: 'Selector', all: ['n1'] } } });
            await vi.advanceTimersByTimeAsync(100);

            expect(invalidateProxiesCache).not.toHaveBeenCalled();
        });
    });

    // ─── Success ────────────────────────────────────────────────────────
    describe('successful node delivery', () => {
        it('calls invalidateProxiesCache when nodes arrive during polling', async () => {
            vi.useFakeTimers();

            const proxyData = { proxies: { MyGroup: { type: 'Selector', all: ['n1', 'n2'] }, n1: { type: 'Shadowsocks' }, n2: { type: 'Shadowsocks' } } };
            getProxies.mockResolvedValue(proxyData);
            getConfigCached.mockResolvedValue({ mode: 'rule' });
            fetchProxyGroups.mockResolvedValue({
                proxies: ['n1', 'n2'],
                providerLoading: false,
                uiGroupName: 'MyGroup',
            });

            startProviderPoll('MyGroup', 'MyGroup', 0);
            await vi.advanceTimersByTimeAsync(1500);

            expect(getProxies).toHaveBeenCalledTimes(1);
            expect(getConfigCached).toHaveBeenCalledTimes(1);
            expect(fetchProxyGroups).toHaveBeenCalledTimes(1);
            expect(invalidateProxiesCache).toHaveBeenCalledTimes(1);
        });

        it('retries when fetchProxyGroups returns empty proxies', async () => {
            vi.useFakeTimers();

            getProxies.mockResolvedValue({ proxies: { MyGroup: { type: 'Selector', all: [] } } });
            getConfigCached.mockResolvedValue({ mode: 'rule' });
            fetchProxyGroups.mockResolvedValue({
                proxies: [],
                providerLoading: true,
                uiGroupName: 'MyGroup',
            });

            startProviderPoll('MyGroup', 'MyGroup', 0);
            await vi.advanceTimersByTimeAsync(1500);

            // After first poll with empty result, it should schedule another attempt
            // Verify by checking that getProxies was called once and a new timer is set
            expect(getProxies).toHaveBeenCalledTimes(1);

            // Advance to the next poll
            await vi.advanceTimersByTimeAsync(1500);
            expect(getProxies).toHaveBeenCalledTimes(2);
        });
    });

    // ─── Missing node details ─────────────────────────────────────────
    describe('missing node details', () => {
        it('retries when proxy names exist in all[] but details missing from data.proxies', async () => {
            vi.useFakeTimers();

            // Group has nodes in all[], but data.proxies doesn't have their details
            // (mihomo half-updated state)
            getProxies.mockResolvedValue({ proxies: { MyGroup: { type: 'Selector', all: ['n1', 'n2'] } } });
            getConfigCached.mockResolvedValue({ mode: 'rule' });
            fetchProxyGroups.mockResolvedValue({
                proxies: ['n1', 'n2'],
                providerLoading: false,
                uiGroupName: 'MyGroup',
            });

            startProviderPoll('MyGroup', 'MyGroup', 0);
            await vi.advanceTimersByTimeAsync(1500);

            // Should NOT call invalidateProxiesCache — nodes are still missing details
            expect(invalidateProxiesCache).not.toHaveBeenCalled();
            // Should retry — schedule next poll
            expect(getProxies).toHaveBeenCalledTimes(1);

            await vi.advanceTimersByTimeAsync(1500);
            expect(getProxies).toHaveBeenCalledTimes(2);
        });

        it('does not retry when all[] contains special names (DIRECT, COMPATIBLE) alongside detailed nodes', async () => {
            vi.useFakeTimers();

            // Group has DIRECT + COMPATIBLE (special, no detail records) + real nodes
            getProxies.mockResolvedValue({ proxies: { MyGroup: { type: 'Selector', all: ['DIRECT', 'COMPATIBLE', 'n1'] }, n1: { type: 'Shadowsocks' } } });
            getConfigCached.mockResolvedValue({ mode: 'rule' });
            fetchProxyGroups.mockResolvedValue({
                proxies: ['DIRECT', 'COMPATIBLE', 'n1'],
                providerLoading: false,
                uiGroupName: 'MyGroup',
            });

            startProviderPoll('MyGroup', 'MyGroup', 0);
            await vi.advanceTimersByTimeAsync(1500);

            // Should call invalidateProxiesCache — special names are excluded from check
            expect(invalidateProxiesCache).toHaveBeenCalledTimes(1);
        });

        it('handles lowercase and mixed-case special names (direct, Compatible)', async () => {
            vi.useFakeTimers();

            // Mixed-case special names should also be excluded (case-insensitive)
            getProxies.mockResolvedValue({ proxies: { MyGroup: { type: 'Selector', all: ['direct', 'Compatible', 'n1'] }, n1: { type: 'Shadowsocks' } } });
            getConfigCached.mockResolvedValue({ mode: 'rule' });
            fetchProxyGroups.mockResolvedValue({
                proxies: ['direct', 'Compatible', 'n1'],
                providerLoading: false,
                uiGroupName: 'MyGroup',
            });

            startProviderPoll('MyGroup', 'MyGroup', 0);
            await vi.advanceTimersByTimeAsync(1500);

            // Should call invalidateProxiesCache — lowercase specials are excluded too
            expect(invalidateProxiesCache).toHaveBeenCalledTimes(1);
        });
    });


    // ─── Exhaustion ─────────────────────────────────────────────────────
    describe('exhaustion after max retries', () => {
        it('stops polling after PROVIDER_POLL_MAX attempts', async () => {
            vi.useFakeTimers();

            // Always return empty — simulate provider that never loads
            getProxies.mockResolvedValue({ proxies: { MyGroup: { type: 'Selector', all: [] } } });
            getConfigCached.mockResolvedValue({ mode: 'rule' });
            fetchProxyGroups.mockResolvedValue({
                proxies: [],
                providerLoading: true,
                uiGroupName: 'MyGroup',
            });

            startProviderPoll('MyGroup', 'MyGroup', 0);

            // Advance through 20 poll cycles (PROVIDER_POLL_MAX = 20)
            for (let i = 0; i < 20; i++) {
                await vi.advanceTimersByTimeAsync(1500);
            }

            // After exhaustion, no more polls should be scheduled
            const callsAfterExhaustion = getProxies.mock.calls.length;
            await vi.advanceTimersByTimeAsync(5000);
            expect(getProxies.mock.calls.length).toBe(callsAfterExhaustion);
        });

        it('handles malformed response as retryable', async () => {
            vi.useFakeTimers();

            getProxies.mockResolvedValue(null); // Malformed response
            getConfigCached.mockResolvedValue({ mode: 'rule' });

            startProviderPoll('MyGroup', 'MyGroup', 0);
            await vi.advanceTimersByTimeAsync(1500);

            // Should have retried — schedule next poll
            expect(getProxies).toHaveBeenCalledTimes(1);

            await vi.advanceTimersByTimeAsync(1500);
            expect(getProxies).toHaveBeenCalledTimes(2);
        });
    });

    // ─── Network error recovery ─────────────────────────────────────────
    describe('network error handling', () => {
        it('retries on network error', async () => {
            vi.useFakeTimers();

            getProxies.mockRejectedValue(new Error('Network error'));
            getConfigCached.mockResolvedValue({ mode: 'rule' });

            startProviderPoll('MyGroup', 'MyGroup', 0);
            await vi.advanceTimersByTimeAsync(1500);

            // Should retry despite the error
            expect(getProxies).toHaveBeenCalledTimes(1);

            await vi.advanceTimersByTimeAsync(1500);
            expect(getProxies).toHaveBeenCalledTimes(2);
        });
    });

    // ─── stopProviderPoll state cleanup ─────────────────────────────────
    describe('stopProviderPoll cleanup', () => {
        it('can be called multiple times without error', () => {
            expect(() => {
                stopProviderPoll();
                stopProviderPoll();
                stopProviderPoll();
            }).not.toThrow();
        });

        it('allows starting a new poll after stop', async () => {
            vi.useFakeTimers();

            getProxies.mockResolvedValue({ proxies: { G: { type: 'Selector', all: ['n1'] }, n1: { type: 'Shadowsocks' } } });
            getConfigCached.mockResolvedValue({ mode: 'rule' });
            fetchProxyGroups.mockResolvedValue({ proxies: ['n1'], providerLoading: false });

            startProviderPoll('G', 'G', 0);
            vi.advanceTimersByTime(1000); // Before timer fires
            stopProviderPoll();

            // Start fresh
            startProviderPoll('G', 'G', 0);
            await vi.advanceTimersByTimeAsync(1500);

            expect(getProxies).toHaveBeenCalled();
            expect(invalidateProxiesCache).toHaveBeenCalled();
        });
    });
});

// The UI group is Main and failover is on unless a test says otherwise.
const failoverStore = (enabled = true) => (key) => (key === 'uiGroupName' ? 'Main' : key === 'failoverEnabled' ? enabled : null);
// The current node of Main failed three times; the engine asks for `target`.
const failover = (target, ...args) => handleFailoverAction({ failedNode: 'failed.example.com', failureCount: 3, target }, ...args);

const proxyMap = {
    Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'good.example.com'] },
    'failed.example.com': { type: 'Vmess', history: [] },
    'good.example.com': { type: 'Vmess', history: [{ delay: 80 }] },
};

describe('failover switch', () => {
    afterEach(() => {
        appStore.get.mockReset();
    });

    beforeEach(() => {
        vi.clearAllMocks();
        appStore.get.mockImplementation(failoverStore());
        knownSelectionRevision.mockImplementation(() => 0);
        getProxiesCached.mockResolvedValue({ proxies: proxyMap });
        // The live read sees what the cached one saw unless a test says otherwise.
        getProxies.mockImplementation(() => getProxiesCached());
        invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: 'a.yaml' } : null));
    });

    it('saves the node it switched to as the choice of the running profile', async () => {
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).toHaveBeenCalledWith('Main', 'good.example.com');
        expect(saveProxySelection).toHaveBeenCalledWith('a.yaml', { group: 'Main', node: 'good.example.com' });
    });

    it('records nothing when the switch was not applied', async () => {
        switchProxy.mockResolvedValue(false);
        await failover('next');
        expect(saveProxySelection).not.toHaveBeenCalled();
    });

    it('records nothing when another profile runs once the switch is done', async () => {
        const running = ['a.yaml', 'a.yaml', 'b.yaml'];
        invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: running.shift() ?? 'b.yaml' } : null));
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).toHaveBeenCalledWith('Main', 'good.example.com');
        expect(saveProxySelection).not.toHaveBeenCalled();
    });

    it('does not switch when another profile came up while the groups loaded', async () => {
        const running = ['a.yaml', 'b.yaml'];
        invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: running.shift() ?? 'b.yaml' } : null));
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).not.toHaveBeenCalled();
        expect(saveProxySelection).not.toHaveBeenCalled();
    });

    it('does not switch once Stop aborted the test that called for it', async () => {
        switchProxy.mockResolvedValue(true);
        const stopped = new AbortController();
        stopped.abort();
        await failover('next', 'a.yaml', stopped.signal);
        expect(switchProxy).not.toHaveBeenCalled();
        // Also when Stop comes while the live selection is read: the run is
        // the current one until then, so the check reaches that read.
        const { getLatencyTestSignal } = await import('../api.js');
        const later = new AbortController();
        vi.mocked(getLatencyTestSignal).mockReturnValue(later.signal);
        getProxies.mockImplementation(async () => {
            later.abort();
            return getProxiesCached();
        });
        await failover('next', 'a.yaml', later.signal);
        expect(getProxies).toHaveBeenCalled();
        expect(later.signal.aborted).toBe(true);
        expect(switchProxy).not.toHaveBeenCalled();
        vi.mocked(getLatencyTestSignal).mockReset();
    });

    it('does not switch once a newer test of the failed node replaced the one that failed', async () => {
        switchProxy.mockResolvedValue(true);
        await failover('next', 'a.yaml', undefined, () => false);
        expect(switchProxy).not.toHaveBeenCalled();
        await failover('next', 'a.yaml', undefined, () => true);
        expect(switchProxy).toHaveBeenCalled();
    });

    it('does not switch for a test that a newer test run replaced', async () => {
        const { getLatencyTestSignal } = await import('../api.js');
        switchProxy.mockResolvedValue(true);
        const older = new AbortController();
        const newer = new AbortController();
        vi.mocked(getLatencyTestSignal).mockReturnValue(newer.signal);
        await failover('next', 'a.yaml', older.signal);
        expect(switchProxy).not.toHaveBeenCalled();
        await failover('next', 'a.yaml', newer.signal);
        expect(switchProxy).toHaveBeenCalled();
        vi.mocked(getLatencyTestSignal).mockReset();
    });

    it('does not switch while a profile, mode or TUN change is under way', async () => {
        // Failover on: only the network change stops it.
        appStore.get.mockImplementation((key) => (key === 'isNetworkUpdating' ? true : failoverStore()(key)));
        try {
            switchProxy.mockResolvedValue(true);
            await failover('next');
            expect(switchProxy).not.toHaveBeenCalled();
        } finally {
            appStore.get.mockImplementation(failoverStore());
        }
    });

    it('does not switch once failover was turned off while the checks ran', async () => {
        // On when failover begins, turned off while the live selection is read.
        let enabled = true;
        appStore.get.mockImplementation((key) => failoverStore(enabled)(key));
        const live = getProxies.getMockImplementation();
        getProxies.mockImplementation(async (...args) => {
            enabled = false;
            return live ? live(...args) : getProxiesCached();
        });
        try {
            switchProxy.mockResolvedValue(true);
            await failover('next');
            expect(getProxies).toHaveBeenCalled();
            expect(switchProxy).not.toHaveBeenCalled();
        } finally {
            if (live) getProxies.mockImplementation(live);
            appStore.get.mockImplementation(failoverStore());
        }
    });

    it('never switches to an outbound that hands the traffic back to the rules', async () => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'PASS-RULE', 'Again', 'Real'] },
                'failed.example.com': { type: 'Vmess', history: [] },
                'PASS-RULE': { type: 'PassRule', history: [{ delay: 1 }] },
                Again: { type: 'Rematch', history: [{ delay: 1 }] },
                Real: { type: 'Vmess', history: [{ delay: 90 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await failover('PASS-RULE');
        expect(switchProxy).toHaveBeenCalledTimes(1);
        expect(switchProxy).toHaveBeenCalledWith('Main', 'Real');
    });

    it('picks the engine target when it is a candidate, else the lowest delay', async () => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'slow.example.com', 'fast.example.com', 'none.example.com', 'block'] },
                'failed.example.com': { type: 'Vmess', history: [] },
                'slow.example.com': { type: 'Vmess', history: [{ delay: 300 }] },
                'fast.example.com': { type: 'Vmess', history: [{ delay: 900 }, { delay: 40 }] },
                'none.example.com': { type: 'Vmess', history: [{ delay: 0 }] },
                block: { type: 'Reject', history: [{ delay: 1 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).toHaveBeenLastCalledWith('Main', 'fast.example.com');
        await failover('slow.example.com');
        expect(switchProxy).toHaveBeenLastCalledWith('Main', 'slow.example.com');
        await failover('block');
        expect(switchProxy).toHaveBeenLastCalledWith('Main', 'fast.example.com');
    });
    it('keeps a choice recorded while the switch ran', async () => {
        // The user picked a node during the switch: that record is newer.
        // (Read before, when the switch's turn comes, and after it.)
        const revisions = [4, 4, 5];
        knownSelectionRevision.mockImplementation(() => revisions.shift() ?? 5);
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).toHaveBeenCalledWith('Main', 'good.example.com');
        expect(saveProxySelection).not.toHaveBeenCalled();
    });

    it('is not sent when the user\'s pick was started after the checks, ahead of it', async () => {
        const { switchProxyResult, proxySwitchedSince: switchedSince } = await import('../api.js');
        switchProxy.mockResolvedValue(true);
        // The user's switch starts between the checks and the failover's
        // turn: against the checks' mark, more started than its own.
        let bumped = false;
        switchedSince.mockImplementation((mark, own = 0) => bumped && own === 1);
        switchProxyResult.mockImplementationOnce(async (group, name, opts) => {
            bumped = true;
            return opts.canSend() ? { ok: true, reason: null, seq: 1 } : { ok: false, reason: 'busy', seq: 1 };
        });
        try {
            await failover('next');
            expect(switchProxy).not.toHaveBeenCalled();
            expect(saveProxySelection).not.toHaveBeenCalled();
            // Checked against the mark the checks used, allowing its own switch.
            expect(switchedSince).toHaveBeenLastCalledWith(0, 1, { ownInFlight: 1 });
        } finally {
            switchedSince.mockReset();
            switchedSince.mockReturnValue(false);
        }
    });

    it('leaves the user\'s later switch alone: no save, no notice, no closed connections', async () => {
        const api = await import('../api.js');
        const { showNotification } = await import('./notifications.js');
        vi.mocked(showNotification).mockClear();
        vi.mocked(api.closeAllConnections).mockClear();
        switchProxy.mockResolvedValue(true);
        api.isLatestSwitch.mockReturnValue(false);
        try {
            await failover('next');
            expect(switchProxy).toHaveBeenCalled();
            expect(saveProxySelection).not.toHaveBeenCalled();
            expect(showNotification).not.toHaveBeenCalled();
            expect(api.closeAllConnections).not.toHaveBeenCalled();
        } finally {
            api.isLatestSwitch.mockReturnValue(true);
        }
    });

    it('is not sent when failover was turned off before its turn came', async () => {
        const { switchProxyResult } = await import('../api.js');
        let enabled = true;
        appStore.get.mockImplementation((key) => failoverStore(enabled)(key));
        switchProxy.mockResolvedValue(true);
        switchProxyResult.mockImplementationOnce(async (group, name, opts) => {
            // Turned off while it waited behind an earlier switch.
            enabled = false;
            return opts.canSend() ? { ok: true, reason: null, seq: 1 } : { ok: false, reason: 'busy', seq: 1 };
        });
        try {
            await failover('next');
            expect(switchProxy).not.toHaveBeenCalled();
            expect(saveProxySelection).not.toHaveBeenCalled();
        } finally {
            appStore.get.mockImplementation(failoverStore());
        }
    });

    it('is not sent when a choice was recorded before its turn came', async () => {
        const revisions = [4, 5];
        knownSelectionRevision.mockImplementation(() => revisions.shift() ?? 5);
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).not.toHaveBeenCalled();
    });

    it('never switches to an outbound that is not a proxy', async () => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'DIRECT', 'drop', 'dns-out'] },
                'failed.example.com': { type: 'Vmess', history: [] },
                DIRECT: { type: 'Direct', history: [{ delay: 1 }] },
                drop: { type: 'RejectDrop', history: [{ delay: 1 }] },
                'dns-out': { type: 'Dns', history: [{ delay: 1 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await failover('DIRECT');
        expect(switchProxy).not.toHaveBeenCalled();
    });

    it('never switches to a nested group that leads to a non-proxy outbound', async () => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'Bypass', 'Listed', 'blocked', 'Real'] },
                'failed.example.com': { type: 'Vmess', history: [] },
                // A selector sitting on DIRECT (not listed in the map itself).
                Bypass: { type: 'Selector', now: 'DIRECT', all: ['DIRECT'], history: [{ delay: 1 }] },
                // A selector sitting on a listed reject outbound.
                Listed: { type: 'Selector', now: 'drop', all: ['drop'], history: [{ delay: 1 }] },
                drop: { type: 'Reject-Drop', history: [{ delay: 1 }] },
                blocked: { type: 'Reject-Drop', history: [{ delay: 1 }] },
                Real: { type: 'Selector', now: 'good.example.com', all: ['good.example.com'] },
                'good.example.com': { type: 'Vmess', history: [{ delay: 80 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await failover('Bypass');
        expect(switchProxy).toHaveBeenCalledTimes(1);
        expect(switchProxy).toHaveBeenCalledWith('Main', 'Real');
    });

    it('never switches to another group that leads to the node a failed group leads to', async () => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'Auto', all: ['Auto', 'Manual', 'Real'] },
                Auto: { type: 'Selector', now: 'bad.example.com', all: ['bad.example.com'] },
                Manual: { type: 'Selector', now: 'bad.example.com', all: ['bad.example.com'] },
                'bad.example.com': { type: 'Vmess', history: [{ delay: 1 }] },
                Real: { type: 'Selector', now: 'good.example.com', all: ['good.example.com'] },
                'good.example.com': { type: 'Vmess', history: [{ delay: 80 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await handleFailoverAction({ failedNode: 'Auto', failureCount: 3, target: 'Manual' });
        expect(switchProxy).toHaveBeenCalledTimes(1);
        expect(switchProxy).toHaveBeenCalledWith('Main', 'Real');
    });

    it('never switches to a load balancer that has DIRECT among its members', async () => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'Balance', 'good.example.com'] },
                Balance: { type: 'LoadBalance', all: ['fast.example.com', 'DIRECT'] },
                'fast.example.com': { type: 'Vmess', history: [{ delay: 1 }] },
                DIRECT: { type: 'Direct' },
                'failed.example.com': { type: 'Vmess', history: [{ delay: 0 }] },
                'good.example.com': { type: 'Vmess', history: [{ delay: 90 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await failover('Balance');
        expect(switchProxy).toHaveBeenCalledTimes(1);
        expect(switchProxy).toHaveBeenCalledWith('Main', 'good.example.com');
    });

    it.each([['LoadBalance'], ['Smart']])('never switches to a %s group with a DIRECT member, even when it reports a now', async (type) => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'Balance', 'good.example.com'] },
                Balance: { type, now: 'fast.example.com', all: ['fast.example.com', 'DIRECT'] },
                'fast.example.com': { type: 'Vmess', history: [{ delay: 1 }] },
                DIRECT: { type: 'Direct' },
                'failed.example.com': { type: 'Vmess', history: [{ delay: 0 }] },
                'good.example.com': { type: 'Vmess', history: [{ delay: 90 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await failover('Balance');
        expect(switchProxy).toHaveBeenCalledTimes(1);
        expect(switchProxy).toHaveBeenCalledWith('Main', 'good.example.com');
    });

    it.each([['URLTest'], ['Fallback']])('never switches to a %s group that lists DIRECT, wherever it sits now', async (type) => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'Auto', 'good.example.com'] },
                // On a proxy now, but free to move to DIRECT on its own later.
                Auto: { type, now: 'fast.example.com', all: ['fast.example.com', 'DIRECT'] },
                'fast.example.com': { type: 'Vmess', history: [{ delay: 1 }] },
                DIRECT: { type: 'Direct' },
                'failed.example.com': { type: 'Vmess', history: [{ delay: 0 }] },
                'good.example.com': { type: 'Vmess', history: [{ delay: 90 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await failover('Auto');
        expect(switchProxy).toHaveBeenCalledTimes(1);
        expect(switchProxy).toHaveBeenCalledWith('Main', 'good.example.com');
    });

    it.each([
        ['with a DIRECT member the core does not list', 'DIRECT'],
        ['that lists the failed node', 'failed.example.com'],
    ])('never switches to a load balancer %s', async (_case, member) => {
        getProxiesCached.mockResolvedValue({
            proxies: {
                Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'Balance', 'good.example.com'] },
                Balance: { type: 'LoadBalance', all: ['fast.example.com', member] },
                'fast.example.com': { type: 'Vmess', history: [{ delay: 1 }] },
                'failed.example.com': { type: 'Vmess', history: [{ delay: 0 }] },
                'good.example.com': { type: 'Vmess', history: [{ delay: 90 }] },
            },
        });
        switchProxy.mockResolvedValue(true);
        await failover('Balance');
        expect(switchProxy).toHaveBeenCalledTimes(1);
        expect(switchProxy).toHaveBeenCalledWith('Main', 'good.example.com');
    });

    it('keeps a choice recorded while the running profile was read', async () => {
        // The snapshot is taken before the first await of the switch flow.
        const revisions = [4, 5];
        knownSelectionRevision.mockImplementation(() => revisions.shift() ?? 5);
        invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: 'a.yaml' } : null));
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(knownSelectionRevision.mock.invocationCallOrder[0]).toBeLessThan(invoke.mock.invocationCallOrder[0]);
        expect(saveProxySelection).not.toHaveBeenCalled();
    });

    it('does not replace a node the user picked while the failover ran', async () => {
        getProxies.mockResolvedValue({ proxies: { ...proxyMap, Main: { ...proxyMap.Main, now: 'good.example.com' } } });
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).not.toHaveBeenCalled();
    });

    it('does not switch when the running profile cannot be read', async () => {
        for (const failing of [1, 2]) {
            let calls = 0;
            invoke.mockImplementation(async (cmd) => {
                if (cmd !== 'get_settings') return null;
                calls += 1;
                if (calls === failing) throw new Error('settings unavailable');
                return { last_config: 'a.yaml' };
            });
            switchProxy.mockResolvedValue(true);
            await failover('next');
        }
        expect(switchProxy).not.toHaveBeenCalled();
        expect(saveProxySelection).not.toHaveBeenCalled();
    });

    it('does not switch while a node switch is on its way', async () => {
        proxySwitchedSince.mockReturnValueOnce(true);
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).not.toHaveBeenCalled();
    });

    it('does not switch when a node switch starts during the checks', async () => {
        // None at the first check; one counted at the last check before switching.
        proxySwitchedSince.mockReturnValueOnce(false).mockReturnValue(true);
        try {
            switchProxy.mockResolvedValue(true);
            await failover('next');
            expect(switchProxy).not.toHaveBeenCalled();
        } finally {
            proxySwitchedSince.mockReset();
            proxySwitchedSince.mockReturnValue(false);
        }
    });

    it('a failed settings read is not taken for the minimal config', async () => {
        // '' = the minimal config runs; a failed read must not match it.
        let calls = 0;
        invoke.mockImplementation(async (cmd) => {
            if (cmd !== 'get_settings') return null;
            calls += 1;
            if (calls === 3) throw new Error('settings unavailable');
            return { last_config: 'a.yaml' };
        });
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).toHaveBeenCalledTimes(1);
        expect(saveProxySelection).not.toHaveBeenCalled();
    });
    it('does not switch to a target the core has moved to DIRECT since the cached read', async () => {
        const nested = {
            Main: { type: 'Selector', now: 'failed.example.com', all: ['failed.example.com', 'Sub'] },
            Sub: { type: 'Selector', now: 'good.example.com', all: ['good.example.com', 'DIRECT'] },
            'failed.example.com': { type: 'Vmess', history: [] },
            'good.example.com': { type: 'Vmess', history: [{ delay: 80 }] },
            DIRECT: { type: 'Direct' },
        };
        getProxiesCached.mockResolvedValue({ proxies: nested });
        getProxies.mockResolvedValue({ proxies: { ...nested, Sub: { ...nested.Sub, now: 'DIRECT' } } });
        switchProxy.mockResolvedValue(true);
        await failover('next');
        expect(switchProxy).not.toHaveBeenCalled();
        // Still a proxy live: switched.
        getProxies.mockResolvedValue({ proxies: nested });
        await failover('next');
        expect(switchProxy).toHaveBeenCalledWith('Main', 'Sub');
    });

    it('reads the live selection before the last profile check', async () => {
        switchProxy.mockResolvedValue(true);
        await failover('next');
        const settingsReads = invoke.mock.calls
            .map((call, i) => (call[0] === 'get_settings' ? invoke.mock.invocationCallOrder[i] : null))
            .filter((order) => order !== null);
        // Read 2 is the check right before the switch: after the live read.
        expect(getProxies.mock.invocationCallOrder[0]).toBeLessThan(settingsReads[1]);
        expect(settingsReads[1]).toBeLessThan(switchProxy.mock.invocationCallOrder[0]);
    });

    it('does nothing for a test that ran under another profile', async () => {
        switchProxy.mockResolvedValue(true);
        await failover('next', 'b.yaml');
        await failover('next', null);
        expect(switchProxy).not.toHaveBeenCalled();
        await failover('next', 'a.yaml');
        expect(switchProxy).toHaveBeenCalledWith('Main', 'good.example.com');
    });

    it('logs a switch the core refused', async () => {
        switchProxy.mockRejectedValue(new Error('HTTP 400: Bad Request'));
        await failover('next');
        expect(proxyLogger.warn).toHaveBeenCalledWith(
            expect.stringContaining('good.example.com'),
            expect.any(Error),
        );
        expect(saveProxySelection).not.toHaveBeenCalled();
    });
});

describe('diagnostics invalidation', () => {
    it('drops the core\'s proxies and /configs but keeps settings and the profile list', () => {
        vi.mocked(invalidateCoreCaches).mockClear();
        vi.mocked(invalidateConfigCacheOnly).mockClear();
        vi.mocked(invalidateProxiesCache).mockClear();
        expect(onDiagnosticsInvalidated).toBeTypeOf('function');
        onDiagnosticsInvalidated?.();
        expect(invalidateProxiesCache).toHaveBeenCalled();
        expect(invalidateConfigCacheOnly).toHaveBeenCalled();
        expect(invalidateCoreCaches).not.toHaveBeenCalled();
    });
});

describe('live sync with the core\'s background latency results', () => {
    const node = (delay) => ({ type: 'Shadowsocks', history: delay === null ? [] : [{ delay }] });
    let values;
    let data;
    let settings;

    async function setup({ sortMode = 'default', hide = true, groups = [], before = null, extra = {} } = {}) {
        values = new Map([['uiGroupName', 'Main'], ['currentOutboundMode', 'rule'], ['currentSortMode', sortMode]]);
        appStore.get.mockImplementation((key) => values.get(key));
        appStore.set.mockImplementation((key, value) => values.set(key, value));
        data = { proxies: {
            Main: { type: 'Selector', all: ['A', 'B', 'C'], now: 'A' },
            A: node(20), B: node(30), C: node(40), ...extra,
        } };
        settings = { hide_timeout_nodes: hide };
        getProxiesCached.mockReset().mockImplementation(async () => data);
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        getSettingsCached.mockReset().mockImplementation(async () => settings);
        fetchProxyGroups.mockReset().mockImplementation(async () => ({
            uiGroupName: 'Main', mainGroup: 'Main', current: data.proxies.Main.now, proxies: [...data.proxies.Main.all], groups,
        }));
        providerGeneration.mockReturnValue(0);
        document.body.innerHTML = '<section data-page="proxies"><span id="proxy-hidden-chip" class="hidden"></span><input id="proxy-search"><div id="proxies-list"></div></section>';
        before?.();
        await renderProxies();
        return document.getElementById('proxies-list');
    }
    const names = (list) => [...list.querySelectorAll(':scope > [data-name]')].map((el) => el.dataset.name);
    const shownOrder = (list) => [...list.querySelectorAll(':scope > [data-name]')]
        .sort((a, b) => Number(a.style.order) - Number(b.style.order)).map((el) => el.dataset.name);
    const settle = async () => { for (let i = 0; i < 5; i++) await new Promise((r) => setTimeout(r, 5)); };
    /** Wait (real timers) for a background redraw to put cards back. */
    const cardsBack = async (list) => {
        for (let i = 0; i < 20 && names(list).length === 0; i++) await new Promise((r) => setTimeout(r, 10));
    };
    /** The core's config read fails while a redraw is owed: the list shows the error state. */
    const intoErrorState = async (list) => {
        getConfigCached.mockRejectedValue(new Error('config down'));
        data.proxies.C = node(0);
        await syncProxiesLive();
        expect(names(list)).toEqual([]);
    };

    afterEach(() => {
        stopProxiesLiveSync();
        stopProviderPoll();
        vi.useRealTimers();
        appStore.get.mockReset(); appStore.set.mockReset(); getProxiesCached.mockReset();
        getConfigCached.mockReset(); getSettingsCached.mockReset(); fetchProxyGroups.mockReset();
        document.body.innerHTML = '';
    });

    it('paints a changed delay and status dot in place, without redrawing the card', async () => {
        const list = await setup({ hide: false });
        const card = list.querySelector('[data-name="B"]').firstElementChild;
        expect(card.querySelector('#latency-B').textContent).toBe('30ms');
        data.proxies.B = node(650);
        await syncProxiesLive();
        const after = list.querySelector('[data-name="B"]').firstElementChild;
        expect(after).toBe(card);
        expect(after.querySelector('#latency-B').textContent).toBe('650ms');
        expect(after.querySelector('.delay-dot').dataset.tier).toBe('bad');
        expect(list.querySelector('[data-name="B"]').dataset.latency).toBe('650');
    });

    it('does not touch the cards while a latency test owns them', async () => {
        const list = await setup({ hide: false });
        values.set('isTestingLatency', true);
        data.proxies.B = node(650);
        await syncProxiesLive();
        expect(list.querySelector('#latency-B').textContent).toBe('30ms');
    });

    it('hides a node that timed out in the background, keeps the current node and says how many are hidden', async () => {
        const list = await setup();
        data.proxies.A = node(0); // the current node stays even when it times out
        data.proxies.B = node(0);
        await syncProxiesLive();
        expect(names(list)).toEqual(['A', 'C']);
        const chip = document.getElementById('proxy-hidden-chip');
        expect(chip.classList.contains('hidden')).toBe(false);
        expect(chip.textContent).toContain('hiddenTimeoutNodes');

        // It comes back, fading in, once the core measures it again.
        data.proxies.B = node(35);
        await syncProxiesLive();
        expect(names(list)).toEqual(['A', 'B', 'C']);
        expect(list.querySelector('[data-name="B"]').classList.contains('is-live-entering')).toBe(true);
    });

    it('waits until the pointer has left the list before cards disappear', async () => {
        const list = await setup();
        vi.useFakeTimers();
        list.dispatchEvent(new Event('pointerenter'));
        data.proxies.C = node(0);
        await syncProxiesLive();
        // Painted at once, still on screen.
        expect(names(list)).toEqual(['A', 'B', 'C']);
        expect(list.querySelector('#latency-C').textContent).toBe('Timeout');
        await vi.advanceTimersByTimeAsync(10_000);
        expect(names(list)).toEqual(['A', 'B', 'C']);
        list.dispatchEvent(new Event('pointerleave'));
        for (let i = 0; i < 10 && names(list).length === 3; i++) await vi.advanceTimersByTimeAsync(500);
        expect(names(list)).toEqual(['A', 'B']);
    });

    it('moves cards to their new place in the latency sort only once the list is idle', async () => {
        const list = await setup({ sortMode: 'latency', hide: false });
        expect(shownOrder(list)).toEqual(['A', 'B', 'C']);
        vi.useFakeTimers();
        list.dispatchEvent(new Event('scroll'));
        data.proxies.C = node(10);
        await syncProxiesLive();
        expect(list.querySelector('#latency-C').textContent).toBe('10ms');
        expect(shownOrder(list)).toEqual(['A', 'B', 'C']);
        await vi.advanceTimersByTimeAsync(3000);
        // The selected node stays first.
        expect(shownOrder(list)).toEqual(['A', 'C', 'B']);
    });

    it('brings back the only search match once it recovers, after the search came up empty', async () => {
        const list = await setup();
        const search = document.getElementById('proxy-search');
        search.value = 'b';
        await renderProxies();
        expect(names(list)).toEqual(['B']);
        data.proxies.B = node(0);
        await syncProxiesLive();
        expect(names(list)).toEqual([]);
        data.proxies.B = node(35);
        await syncProxiesLive();
        expect(names(list)).toEqual(['B']);
    });

    it('updates the hidden count when a node outside the search times out', async () => {
        const list = await setup();
        document.querySelector('[data-page="proxies"]').insertAdjacentHTML('afterbegin', '<span id="proxy-search-count"></span>');
        const search = document.getElementById('proxy-search');
        search.value = 'b';
        await renderProxies();
        expect(document.getElementById('proxy-search-count').textContent).toBe('1/3');
        data.proxies.C = node(0);
        await syncProxiesLive();
        expect(names(list)).toEqual(['B']);
        expect(document.getElementById('proxy-search-count').textContent).toBe('1/2');
        // The chip and its Show action come up, as for a redraw.
        const chip = document.getElementById('proxy-hidden-chip');
        expect(chip.classList.contains('hidden')).toBe(false);
        // Keyboard focus on its button survives the next count change.
        chip.querySelector('button').focus();
        data.proxies.C = node(35);
        data.proxies.D = node(0);
        data.proxies.Main.all.push('D');
        await syncProxiesLive();
        expect(chip.textContent).toContain('hiddenTimeoutNodes');
        expect(document.activeElement).toBe(chip.querySelector('button'));
    });

    it('re-sorts the smart order when the backend ranks move without any figure changing', async () => {
        smartRank.mockReset().mockResolvedValue([
            { name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }, { name: 'C', rank: 3, score: 70 },
        ]);
        const list = await setup({ sortMode: 'smart', hide: false });
        expect(shownOrder(list)).toEqual(['A', 'B', 'C']);
        smartRank.mockResolvedValue([
            { name: 'A', rank: 1, score: 90 }, { name: 'C', rank: 2, score: 85 }, { name: 'B', rank: 3, score: 60 },
        ]);
        await syncProxiesLive();
        expect(shownOrder(list)).toEqual(['A', 'C', 'B']);
        smartRank.mockReset();
    });

    it('gives way when the user comes back while a background redraw reads, and redraws once they are done', async () => {
        const list = await setup();
        const read = fetchProxyGroups.getMockImplementation();
        let interrupt = true;
        fetchProxyGroups.mockImplementation(async (...args) => {
            if (interrupt) { interrupt = false; list.dispatchEvent(new Event('pointerenter')); }
            return read(...args);
        });
        vi.useFakeTimers();
        data.proxies.C = node(0);
        const first = syncProxiesLive();
        await vi.advanceTimersByTimeAsync(1000);
        await first;
        expect(names(list)).toEqual(['A', 'B', 'C']);
        // No later tick: the interrupted redraw reads again by itself.
        list.dispatchEvent(new Event('pointerleave'));
        await vi.advanceTimersByTimeAsync(5000);
        expect(names(list)).toEqual(['A', 'B']);
    });

    it('keeps the node in use first after a latency-order rebuild', async () => {
        const list = await setup({ sortMode: 'latency' });
        data.proxies.A = node(100); data.proxies.B = node(20); data.proxies.C = node(50);
        await renderProxies();
        expect(shownOrder(list)[0]).toBe('A');
        data.proxies.C = node(0);
        await syncProxiesLive();
        expect(names(list)).toEqual(expect.arrayContaining(['A', 'B']));
        expect(shownOrder(list)).toEqual(['A', 'B']);
    });

    it('draws the list again when the core leaves direct mode', async () => {
        const list = await setup();
        getConfigCached.mockReset().mockResolvedValue({ mode: 'direct' });
        await renderProxies();
        expect(names(list)).toEqual([]);
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        await syncProxiesLive();
        await cardsBack(list);
        expect(names(list)).toEqual(['A', 'B', 'C']);
    });

    it('tries again when a recovery redraw fails on a passing error with the same reads', async () => {
        const list = await setup();
        await intoErrorState(list);
        await syncProxiesLive(); await settle();
        // The signature reads the config fine, the render's own read blips.
        getConfigCached.mockReset().mockResolvedValueOnce({ mode: 'rule' })
            .mockRejectedValueOnce(new Error('blip')).mockResolvedValue({ mode: 'rule' });
        await syncProxiesLive(); await settle();
        expect(names(list)).toEqual([]);
        await syncProxiesLive();
        await cardsBack(list);
        expect(names(list)).toEqual(['A', 'B']);
    });

    it('recovers from a background redraw that could not read the core', async () => {
        const list = await setup();
        data.proxies.C = node(0);
        getConfigCached.mockRejectedValueOnce(new Error('core down'));
        await syncProxiesLive();
        expect(names(list)).toEqual([]);
        await syncProxiesLive();
        await cardsBack(list);
        expect(names(list)).toEqual(['A', 'B']);
    });

    /** Main also lists Auto, a group with no history of its own routed to B (30ms). */
    async function withAutoGroup() {
        const list = await setup({ hide: false });
        data.proxies.Main.all.push('Auto');
        data.proxies.Auto = { type: 'URLTest', all: ['B', 'D'], now: 'B', history: [] };
        data.proxies.D = node(null);
        fetchProxyGroups.mockImplementation(async () => ({
            uiGroupName: 'Main', mainGroup: 'Main', current: 'A', proxies: [...data.proxies.Main.all], groups: [],
        }));
        await renderProxies();
        expect(list.querySelector('[id="latency-Auto"]').textContent).toBe('30ms');
        return list;
    }

    it('stops showing the previous node\'s figure when a group moves to a node never tested', async () => {
        const list = await withAutoGroup();
        data.proxies.Auto = { ...data.proxies.Auto, now: 'D' };
        await syncProxiesLive();
        const card = list.querySelector('[data-name="Auto"]');
        expect(card.querySelector('.proxy-meta').textContent).toContain('D');
        expect(card.querySelector('[id="latency-Auto"]').textContent).toBe('--');
        expect(card.querySelector('.delay-dot').dataset.tier).toBe('none');
    });

    it('says "not tested" again when the core cleared the result a card showed', async () => {
        const list = await setup({ hide: false });
        expect(list.querySelector('#latency-B').textContent).toBe('30ms');
        // A new read (the core's map is a fresh object each time).
        data = { proxies: { ...data.proxies, B: node(null) } };
        await syncProxiesLive();
        const card = list.querySelector('[data-name="B"]');
        expect(card.querySelector('#latency-B').textContent).toBe('--');
        expect(card.querySelector('.delay-dot').dataset.tier).toBe('none');
        expect(card.dataset.latency).not.toBe('30');
    });

    it('drops a figure measured here once a provider replaces the adapter', async () => {
        const list = await setup({ hide: false });
        data = { proxies: { ...data.proxies, C: { ...node(null), id: 'c1' } } };
        await syncProxiesLive();
        const shown = () => list.querySelector('#latency-C').textContent;
        expect(shown()).toBe('--');
        // A retest painted a figure the core's reads do not carry yet.
        const measure = () => {
            list.querySelector('#latency-C').textContent = '55ms';
            list.querySelector('[data-name="C"]').dataset.latency = '55';
        };
        measure();
        data = { proxies: { ...data.proxies, C: { ...node(null), id: 'c1' } } };
        await syncProxiesLive();
        expect(shown()).toBe('55ms');
        data = { proxies: { ...data.proxies, C: { ...node(null), id: 'c2' } } };
        await syncProxiesLive();
        expect(shown()).toBe('--');
        expect(list.querySelector('[data-name="C"]').dataset.latency).not.toBe('55');
    });

    it('says "not tested" on a group card when the node it still routes to loses its result', async () => {
        const list = await withAutoGroup();
        data = { proxies: { ...data.proxies, B: node(null) } };
        await syncProxiesLive();
        const card = list.querySelector('[data-name="Auto"]');
        expect(card.querySelector('[id="latency-Auto"]').textContent).toBe('--');
        expect(card.querySelector('.delay-dot').dataset.tier).toBe('none');
    });

    it('takes a fading card out of the Tab order while it leaves, and gives it back if it stays', async () => {
        const list = await setup();
        vi.useFakeTimers();
        data.proxies.C = node(0);
        const sync = syncProxiesLive();
        await vi.advanceTimersByTimeAsync(0);
        const leaving = list.querySelector('[data-name="C"]');
        expect(leaving.classList.contains('is-live-leaving')).toBe(true);
        expect(leaving.hasAttribute('inert')).toBe(true);
        // The user comes back mid-fade: the card shows and responds again.
        list.dispatchEvent(new Event('pointerenter'));
        expect(leaving.hasAttribute('inert')).toBe(false);
        await vi.advanceTimersByTimeAsync(1000);
        await sync;
        expect(names(list)).toEqual(['A', 'B', 'C']);
    });

    it('does not rebuild an error state on every read while the core reads the same', async () => {
        const list = await setup();
        await intoErrorState(list);
        // The first retry draws it again (the read it came from is not known).
        await syncProxiesLive(); await settle();
        const shown = list.firstElementChild;
        expect(shown).not.toBeNull();
        await syncProxiesLive(); await settle();
        await syncProxiesLive(); await settle();
        expect(list.firstElementChild).toBe(shown);
        // The core's groups changed: drawn again, and back once the core reads.
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        data.proxies.Main.all.push('D');
        data.proxies.D = node(50);
        await syncProxiesLive();
        await cardsBack(list);
        expect(names(list)).toEqual(['A', 'B', 'D']);
    });

    it('leaves the error state once the core\'s config reads again, with the groups unchanged', async () => {
        const list = await setup();
        await intoErrorState(list);
        await syncProxiesLive(); await settle();
        await syncProxiesLive(); await settle();
        expect(names(list)).toEqual([]);
        // Only the config comes back: /proxies reads exactly as before.
        getConfigCached.mockReset().mockResolvedValue({ mode: 'rule' });
        await syncProxiesLive();
        await cardsBack(list);
        expect(names(list)).toEqual(['A', 'B']);
    });

    it('redraws a card whose node a provider replaced under the same name with another kind', async () => {
        const list = await setup({ hide: false });
        expect(list.querySelector('[data-name="B"] .proxy-meta').title).toBe('Shadowsocks');
        data.proxies.B = { type: 'Vmess', history: [{ delay: 30 }] };
        await syncProxiesLive();
        expect(list.querySelector('[data-name="B"] .proxy-meta').title).toBe('Vmess');
    });

    it('sorts the smart order once the user leaves, when they came back while the ranks loaded', async () => {
        smartRank.mockReset().mockResolvedValue([
            { name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }, { name: 'C', rank: 3, score: 70 },
        ]);
        const list = await setup({ sortMode: 'smart', hide: false });
        const moved = [{ name: 'A', rank: 1, score: 90 }, { name: 'C', rank: 2, score: 85 }, { name: 'B', rank: 3, score: 60 }];
        smartRank.mockImplementationOnce(async () => { list.dispatchEvent(new Event('pointerenter')); return moved; })
            .mockResolvedValue(moved);
        vi.useFakeTimers();
        await syncProxiesLive();
        expect(shownOrder(list)).toEqual(['A', 'B', 'C']);
        list.dispatchEvent(new Event('pointerleave'));
        await vi.advanceTimersByTimeAsync(3000);
        expect(shownOrder(list)).toEqual(['A', 'C', 'B']);
        smartRank.mockReset();
    });

    it('drops background ranks asked for before a latency pass ended, and sorts from the new ones', async () => {
        smartRank.mockReset().mockResolvedValue([
            { name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }, { name: 'C', rank: 3, score: 70 },
        ]);
        const list = await setup({ sortMode: 'smart', hide: false });
        const stale = [{ name: 'A', rank: 1, score: 90 }, { name: 'C', rank: 2, score: 85 }, { name: 'B', rank: 3, score: 60 }];
        // A full pass ends (dropping the cache) while these ranks load.
        smartRank.mockImplementationOnce(async () => { proxiesCacheRevision.mockReturnValue(1); return stale; });
        vi.useFakeTimers();
        try {
            await syncProxiesLive();
            expect(shownOrder(list)).toEqual(['A', 'B', 'C']);
            await vi.advanceTimersByTimeAsync(3000);
            // Read again once idle: the ranks from the new figures apply.
            expect(shownOrder(list)).toEqual(['A', 'B', 'C']);
            expect(smartRank.mock.calls.length).toBeGreaterThan(2);
        } finally {
            proxiesCacheRevision.mockReturnValue(0);
            smartRank.mockReset();
        }
    });

    it('sorts again right after a periodic read whose ranks went stale', async () => {
        smartRank.mockReset().mockResolvedValue([
            { name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }, { name: 'C', rank: 3, score: 70 },
        ]);
        const list = await setup({ sortMode: 'smart', hide: false });
        const fresh = [{ name: 'A', rank: 1, score: 90 }, { name: 'C', rank: 2, score: 85 }, { name: 'B', rank: 3, score: 60 }];
        vi.useFakeTimers();
        try {
            stopProxiesLiveSync();
            startProxiesLiveSync();
            // A pass ends while the periodic read waits for its ranks: the
            // retry must not be dropped by that read, which is still running.
            smartRank.mockImplementationOnce(async () => { proxiesCacheRevision.mockReturnValue(1); return fresh; })
                .mockResolvedValue(fresh);
            await vi.advanceTimersByTimeAsync(20_000);
            // Well before the next tick.
            await vi.advanceTimersByTimeAsync(5000);
            expect(shownOrder(list)).toEqual(['A', 'C', 'B']);
        } finally {
            stopProxiesLiveSync();
            proxiesCacheRevision.mockReturnValue(0);
            smartRank.mockReset();
        }
    });

    it('clears the score badge of a node the backend no longer scores', async () => {
        smartRank.mockReset().mockResolvedValue([
            { name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }, { name: 'C', rank: 3, score: 70 },
        ]);
        const list = await setup({ sortMode: 'smart', hide: false });
        const badge = (name) => list.querySelector(`[data-name="${name}"] [data-score-badge]`);
        await syncProxiesLive();
        expect(badge('B').textContent).toBe('80');
        // History cleared for everyone but A.
        smartRank.mockResolvedValue([{ name: 'A', rank: 1, score: 90 }]);
        await syncProxiesLive();
        expect(badge('A').textContent).toBe('90');
        expect(badge('B').textContent).toBe('');
        expect(badge('C').textContent).toBe('');
        smartRank.mockResolvedValue([]);
        await syncProxiesLive();
        expect(badge('A').textContent).toBe('');
        smartRank.mockReset();
    });

    it('keeps the node in use first when the smart ranks come back empty', async () => {
        smartRank.mockReset().mockResolvedValue([
            { name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }, { name: 'C', rank: 3, score: 70 },
        ]);
        const list = await setup({ sortMode: 'smart', hide: false });
        list.querySelector('[data-name="A"]').dataset.selected = '0';
        list.querySelector('[data-name="C"]').dataset.selected = '1';
        expect(await applySmartSortToDom()).toBe(true);
        expect(shownOrder(list)).toEqual(['C', 'A', 'B']);
        // Nothing scored any more: the group's order, the node in use still first.
        smartRank.mockResolvedValue([]);
        expect(await applySmartSortToDom()).toBe(true);
        expect(shownOrder(list)).toEqual(['C', 'A', 'B']);
        smartRank.mockReset();
    });

    it('keeps a node a provider read left out through the background redraw, instead of showing loading', async () => {
        const list = await setup();
        await syncProxiesLive();
        // The provider read fails this once (C has no record) while B times out.
        data = { proxies: { ...data.proxies, B: node(0) } };
        delete data.proxies.C;
        await syncProxiesLive();
        await cardsBack(list);
        expect(names(list)).toEqual(['A', 'C']);
        expect(list.querySelector('#latency-C').textContent).toBe('40ms');
    });

    it('does not let an older score reply repaint badges a newer one set', async () => {
        document.documentElement.style.setProperty('--smart-enabled', '1');
        smartRank.mockReset().mockResolvedValue([{ name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }]);
        const list = await setup({ sortMode: 'smart', hide: false });
        const badge = (name) => list.querySelector(`[data-name="${name}"] [data-score-badge]`);
        let late;
        // The in-place render sorts first, then its backfill waits on a slow reply.
        smartRank.mockResolvedValueOnce([{ name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }])
            .mockImplementationOnce(() => new Promise((resolve) => { late = resolve; }));
        const rendering = renderProxies();
        await settle();
        smartRank.mockResolvedValue([{ name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 60 }]);
        await syncProxiesLive();
        expect(badge('B').textContent).toBe('60');
        late([{ name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }]);
        await rendering;
        await settle();
        expect(badge('B').textContent).toBe('60');
        smartRank.mockReset();
        document.documentElement.style.removeProperty('--smart-enabled');
    });

    it('sorts again when an empty rank reply lost the badges to a newer score', async () => {
        document.documentElement.style.setProperty('--smart-enabled', '1');
        smartRank.mockReset().mockResolvedValue([{ name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }, { name: 'C', rank: 3, score: 70 }]);
        const api = await import('../api.js');
        vi.mocked(api.getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        vi.mocked(api.testProxy).mockResolvedValue(25);
        /** @type {((v: number) => void) | undefined} */
        let hold;
        try {
            const list = await setup({ sortMode: 'smart', hide: false });
            startProxiesLiveSync();
            /** @type {((v: any) => void) | undefined} */
            let late;
            smartRank.mockImplementationOnce(() => new Promise((resolve) => { late = resolve; }));
            const sorting = applySmartSortToDom();
            // Two samples go to the backend: C's lands (a newer score), B's is still being written.
            vi.mocked(smartScore).mockReset().mockResolvedValueOnce(70)
                .mockImplementationOnce(() => new Promise((resolve) => { hold = resolve; }));
            list.querySelector('[data-name="C"] .node-retest-btn').click();
            list.querySelector('[data-name="B"] .node-retest-btn').click();
            await settle();
            smartRank.mockResolvedValue([{ name: 'C', rank: 1, score: 95 }, { name: 'B', rank: 2, score: 80 }, { name: 'A', rank: 3, score: 60 }]);
            // The slow reply comes back empty: its group order must not stand.
            late?.([]);
            expect(await sorting).toBe(true);
            await settle(); await settle();
            expect(shownOrder(list)).toEqual(['A', 'C', 'B']);
        } finally {
            hold?.(80);
            await settle();
            smartRank.mockReset();
            vi.mocked(smartScore).mockReset();
            vi.mocked(api.getLatencyTestSignal).mockReset();
            vi.mocked(api.testProxy).mockReset();
            document.documentElement.style.removeProperty('--smart-enabled');
        }
    });

    it('does not put a retest result back over the history the core has read since', async () => {
        const list = await setup({ hide: true });
        const api = await import('../api.js');
        let revision = 0;
        proxiesCacheRevision.mockImplementation(() => revision);
        vi.mocked(invalidateProxiesCache).mockImplementation(() => { revision += 1; });
        vi.mocked(api.getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        vi.mocked(api.testProxy).mockResolvedValue(0);
        try {
            // B's retest times out (the core records it): B is hidden.
            data = { proxies: { ...data.proxies, B: node(0) } };
            list.querySelector('[data-name="B"] .node-retest-btn').click();
            await settle(); await settle();
            expect(names(list)).toEqual(['A', 'C']);
            // A read since then finds B's history cleared: B is back, untested.
            data = { proxies: { ...data.proxies, B: node(null) } };
            await syncProxiesLive();
            await settle(); await settle();
            expect(names(list)).toContain('B');
            // The same history served again from the provider cache: the
            // old timeout is not put back, so B stays.
            vi.mocked(api.freshProxyRecords).mockImplementation((d) => {
                const { B: _b, ...rest } = d?.proxies || {};
                return rest;
            });
            await syncProxiesLive();
            await settle(); await settle();
            expect(names(list)).toContain('B');
            expect(list.querySelector('#latency-B').textContent).toBe('--');
        } finally {
            proxiesCacheRevision.mockImplementation(() => 0);
            vi.mocked(invalidateProxiesCache).mockReset();
            vi.mocked(api.getLatencyTestSignal).mockReset();
            vi.mocked(api.testProxy).mockReset();
            vi.mocked(api.freshProxyRecords).mockImplementation((d) => d?.proxies || {});
        }
    });

    it('does not put a retest result back over history another view fetched from the provider since', async () => {
        const list = await setup({ hide: true });
        const api = await import('../api.js');
        let revision = 0;
        let snapshot = 0;
        proxiesCacheRevision.mockImplementation(() => revision);
        vi.mocked(invalidateProxiesCache).mockImplementation(() => { revision += 1; });
        vi.mocked(api.providerSnapshot).mockImplementation(() => snapshot);
        vi.mocked(api.expireProviderSnapshot).mockImplementation(() => { snapshot += 1; });
        vi.mocked(api.getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        vi.mocked(api.testProxy).mockResolvedValue(0);
        const withoutB = (/** @type {any} */ d) => {
            const { B: _b, ...rest } = d?.proxies || {};
            return rest;
        };
        try {
            // B is a provider node: no read of the node page fetches it itself.
            vi.mocked(api.freshProxyRecords).mockImplementation(withoutB);
            data = { proxies: { ...data.proxies, B: node(0) } };
            list.querySelector('[data-name="B"] .node-retest-btn').click();
            await settle(); await settle();
            expect(names(list)).toEqual(['A', 'C']);
            // The node page's next read comes from the provider cache that
            // Console's request (begun after the retest) filled: B's history
            // is cleared there.
            data = { proxies: { ...data.proxies, B: node(null) } };
            vi.mocked(api.cachedProxyRecords).mockImplementation((d) => ({ records: { B: d.proxies.B }, fetchedAt: 0, snapshot }));
            await syncProxiesLive();
            await settle(); await settle();
            expect(names(list)).toContain('B');
            expect(list.querySelector('#latency-B').textContent).toBe('--');
        } finally {
            proxiesCacheRevision.mockImplementation(() => 0);
            vi.mocked(invalidateProxiesCache).mockReset();
            vi.mocked(api.providerSnapshot).mockImplementation(() => 0);
            vi.mocked(api.expireProviderSnapshot).mockReset();
            vi.mocked(api.getLatencyTestSignal).mockReset();
            vi.mocked(api.testProxy).mockReset();
            vi.mocked(api.freshProxyRecords).mockImplementation((d) => d?.proxies || {});
            vi.mocked(api.cachedProxyRecords).mockImplementation(() => null);
        }
    });

    it('keeps a retest result over provider records kept from before it', async () => {
        const list = await setup({ hide: false });
        const api = await import('../api.js');
        let revision = 0;
        let snapshot = 0;
        proxiesCacheRevision.mockImplementation(() => revision);
        vi.mocked(invalidateProxiesCache).mockImplementation(() => { revision += 1; });
        vi.mocked(api.providerSnapshot).mockImplementation(() => snapshot);
        vi.mocked(api.expireProviderSnapshot).mockImplementation(() => { snapshot += 1; });
        vi.mocked(api.getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        vi.mocked(api.testProxy).mockResolvedValue(0);
        const withoutB = (/** @type {any} */ d) => {
            const { B: _b, ...rest } = d?.proxies || {};
            return rest;
        };
        try {
            vi.mocked(api.freshProxyRecords).mockImplementation(withoutB);
            list.querySelector('[data-name="B"] .node-retest-btn').click();
            await settle(); await settle();
            const measured = list.querySelector('#latency-B').textContent;
            expect(measured).not.toBe(list.querySelector('#latency-A').textContent);
            // The provider request failed: the cache hands back B's record
            // fetched before the retest, under the snapshot the retest expired.
            const before = snapshot - 1;
            vi.mocked(api.cachedProxyRecords).mockImplementation((d) => ({ records: { B: d.proxies.B }, fetchedAt: 0, snapshot: before }));
            await syncProxiesLive();
            await settle(); await settle();
            expect(list.querySelector('#latency-B').textContent).toBe(measured);
        } finally {
            proxiesCacheRevision.mockImplementation(() => 0);
            vi.mocked(invalidateProxiesCache).mockReset();
            vi.mocked(api.providerSnapshot).mockImplementation(() => 0);
            vi.mocked(api.expireProviderSnapshot).mockReset();
            vi.mocked(api.getLatencyTestSignal).mockReset();
            vi.mocked(api.testProxy).mockReset();
            vi.mocked(api.freshProxyRecords).mockImplementation((d) => d?.proxies || {});
            vi.mocked(api.cachedProxyRecords).mockImplementation(() => null);
        }
    });

    it('drops a background redraw whose history a retest made stale meanwhile', async () => {
        const list = await setup();
        const read = fetchProxyGroups.getMockImplementation();
        let revision = 0;
        proxiesCacheRevision.mockImplementation(() => revision);
        let retest = true;
        fetchProxyGroups.mockImplementation(async (...args) => {
            const result = await read(...args);
            // B's retest succeeds while the redraw reads: the cache is invalidated.
            if (retest) { retest = false; revision += 1; }
            return result;
        });
        data.proxies.C = node(0);
        try {
            await syncProxiesLive();
            // The stale redraw did not take; the list is as it was.
            expect(names(list)).toEqual(['A', 'B', 'C']);
        } finally {
            proxiesCacheRevision.mockImplementation(() => 0);
        }
    });

    it('redraws on the next read when the core was replaced during a background redraw', async () => {
        const list = await setup();
        const read = fetchProxyGroups.getMockImplementation();
        let core = 0;
        coreReplacements.mockImplementation(() => core);
        let replace = true;
        fetchProxyGroups.mockImplementation(async (...args) => {
            const result = await read(...args);
            if (replace) { replace = false; core += 1; }
            return result;
        });
        data.proxies.C = node(0);
        try {
            await syncProxiesLive();
            expect(names(list)).toEqual(['A', 'B', 'C']);
            // Nothing was drawn for it: the next read does not take it as applied.
            await syncProxiesLive(); await settle();
            expect(shownOrder(list)).toEqual(['A', 'B']);
        } finally {
            coreReplacements.mockImplementation(() => 0);
        }
    });

    it('drops download and unlock results a background read finds on another adapter', async () => {
        await setup({ hide: false });
        reconcileSpeedResults.mockClear();
        vi.mocked(reconcileUnlockResults).mockClear();
        data.proxies.B = { ...node(30), id: 'replaced' };
        await syncProxiesLive();
        expect(reconcileSpeedResults).toHaveBeenCalledWith(expect.objectContaining({ B: data.proxies.B }), null, expect.any(Number));
        // Its unlock results too, against the same read.
        expect(reconcileUnlockResults).toHaveBeenCalledWith(expect.objectContaining({ B: data.proxies.B }), { cached: true });
    });

    it('retires no result with a record kept from the previous read', async () => {
        await setup({ hide: false });
        reconcileSpeedResults.mockClear();
        vi.mocked(reconcileUnlockResults).mockClear();
        // B's provider read failed this time: the card keeps its old record,
        // which is no evidence against a result measured on a newer adapter.
        data = { proxies: { ...data.proxies } };
        delete data.proxies.B;
        await syncProxiesLive();
        expect(reconcileSpeedResults).toHaveBeenCalled();
        expect(reconcileSpeedResults.mock.calls.at(-1)?.[0]).not.toHaveProperty('B');
        expect(vi.mocked(reconcileUnlockResults).mock.calls.at(-1)?.[0]).not.toHaveProperty('B');
    });

    it('moves a node that lost its download result after the measured ones in the speed sort', async () => {
        let rate = { A: 3, B: 2, C: 1 };
        sortBySpeed.mockImplementation((list) => list.sort((x, y) => (rate[y] ?? -1) - (rate[x] ?? -1)));
        try {
            const list = await setup({ hide: false });
            values.set('speedTestEnabled', true);
            values.set('currentSortMode', 'speed');
            await renderProxies();
            expect(shownOrder(list)).toEqual(['A', 'B', 'C']);
            // A was replaced under the same name: its result is gone.
            rate = { B: 2, C: 1 };
            await syncProxiesLive();
            expect(shownOrder(list)).toEqual(['B', 'C', 'A']);
        } finally {
            sortBySpeed.mockReset();
        }
    });

    it('puts unmeasured nodes back in the group order once a replaced node loses its result', async () => {
        let rate = { C: 1 };
        sortBySpeed.mockImplementation((list) => list.sort((x, y) => (rate[y] ?? -1) - (rate[x] ?? -1)));
        try {
            const list = await setup({ hide: false });
            values.set('speedTestEnabled', true);
            values.set('currentSortMode', 'speed');
            await renderProxies();
            expect(shownOrder(list)).toEqual(['C', 'A', 'B']);
            rate = {};
            await syncProxiesLive();
            expect(shownOrder(list)).toEqual(['A', 'B', 'C']);
        } finally {
            sortBySpeed.mockReset();
        }
    });

    it('moves focus to the search field when a background read hides the chip it was on', async () => {
        const list = await setup();
        data.proxies.B = node(0);
        await syncProxiesLive();
        await cardsBack(list);
        const chipBtn = document.querySelector('#proxy-hidden-chip button');
        expect(chipBtn).not.toBeNull();
        chipBtn.focus();
        data.proxies.B = node(30);
        await syncProxiesLive();
        await cardsBack(list);
        await settle();
        expect(document.getElementById('proxy-hidden-chip').classList.contains('hidden')).toBe(true);
        expect(document.activeElement?.id).toBe('proxy-search');
    });

    it('moves the group menu\'s routes along with a background read, keeping the open menu', async () => {
        const selector = () => {
            const box = document.createElement('div');
            box.id = 'proxy-group-selector';
            const trigger = document.createElement('button');
            trigger.id = 'proxy-group-trigger';
            const label = document.createElement('span');
            label.id = 'proxy-group-label';
            trigger.append(label);
            box.append(trigger);
            document.body.prepend(box);
        };
        const auto = { type: 'URLTest', all: ['A', 'B'], now: 'A' };
        const list = await setup({ groups: ['Main', 'Auto'], before: selector, extra: { Auto: auto } });
        expect(list).not.toBeNull();
        const route = () => document.querySelector('#proxy-group-menu [data-group="Auto"] .proxy-group-route');
        expect(route()?.textContent).toBe('A');
        const item = document.querySelector('#proxy-group-menu [data-group="Auto"]');
        data.proxies.Auto.now = 'B';
        await syncProxiesLive();
        expect(route()?.textContent).toBe('B');
        expect(route()?.getAttribute('title')).toBe('B');
        // The item itself stays (an open menu keeps its focus).
        expect(document.querySelector('#proxy-group-menu [data-group="Auto"]')).toBe(item);
    });

    it('follows a nested group\'s new node with the routing explanation, without a redraw', async () => {
        const bar = () => document.getElementById('group-explanation-bar');
        const before = () => {
            const el = document.createElement('div');
            el.id = 'group-explanation-bar';
            el.className = 'hidden';
            document.body.prepend(el);
            values.set('observedGroupName', 'Sel');
            values.set('observedNodeName', 'A');
        };
        const list = await setup({ hide: false, before, extra: {
            Main: { type: 'Selector', all: ['Auto', 'B', 'C'], now: 'Auto' },
            Auto: { type: 'URLTest', all: ['A', 'B'], now: 'A' },
            Sel: { type: 'Selector', all: ['A', 'B'], now: 'A' },
        } });
        // Traffic leaves through A, where the open group leads too: nothing to explain.
        expect(bar()?.classList.contains('hidden')).toBe(true);
        const card = list.querySelector('[data-name="B"]');
        data.proxies.Auto.now = 'B';
        await syncProxiesLive();
        expect(bar()?.classList.contains('hidden')).toBe(false);
        expect(bar()?.textContent).toContain('groupMismatchTrafficTitle');
        // Back on A: the explanation goes again.
        data.proxies.Auto.now = 'A';
        await syncProxiesLive();
        expect(bar()?.classList.contains('hidden')).toBe(true);
        expect(list.querySelector('[data-name="B"]')).toBe(card);
    });

    it('moves keyboard focus on when a background redraw finds no group left', async () => {
        const nav = () => {
            const btn = document.createElement('button');
            btn.dataset.nav = 'proxies';
            document.body.prepend(btn);
        };
        const list = await setup({ before: nav });
        vi.useFakeTimers();
        const card = list.querySelector('[data-name="B"]');
        card.focus();
        expect(list.contains(document.activeElement)).toBe(true);
        // Past the quiet period the list counts as idle; the read then finds no group.
        await vi.advanceTimersByTimeAsync(5_000);
        fetchProxyGroups.mockResolvedValue(null);
        data.proxies.C = node(0);
        const sync = syncProxiesLive();
        await vi.advanceTimersByTimeAsync(2_000);
        await sync;
        await vi.advanceTimersByTimeAsync(2_000);
        expect(list.querySelector('[data-name]')).toBeNull();
        expect(document.activeElement).toBe(document.querySelector('[data-nav="proxies"]'));
    });

    it.each([
        ['the resolver answers with no writable group', () => {
            fetchProxyGroups.mockResolvedValue({ uiGroupName: null, mainGroup: null, current: null, proxies: [], groups: [] });
            data.proxies.C = node(0);
        }],
        ['the group is left with no real node', () => {
            fetchProxyGroups.mockResolvedValue({ uiGroupName: 'Main', mainGroup: 'Main', current: 'DIRECT', proxies: ['DIRECT'], groups: [] });
            data.proxies = { Main: { type: 'Selector', all: ['DIRECT'], now: 'DIRECT' } };
        }],
    ])('moves keyboard focus on when a background redraw finds %s', async (_label, change) => {
        const nav = () => {
            const btn = document.createElement('button');
            btn.dataset.nav = 'proxies';
            document.body.prepend(btn);
        };
        const list = await setup({ before: nav });
        vi.useFakeTimers();
        list.querySelector('[data-name="B"]').focus();
        await vi.advanceTimersByTimeAsync(5_000);
        change();
        const sync = syncProxiesLive();
        await vi.advanceTimersByTimeAsync(2_000);
        await sync;
        await vi.advanceTimersByTimeAsync(2_000);
        expect(list.querySelector('[data-name]')).toBeNull();
        expect(document.activeElement).toBe(document.querySelector('[data-nav="proxies"]'));
    });

    it('updates score badges from the backend in a sort other than smart', async () => {
        document.documentElement.style.setProperty('--smart-enabled', '1');
        smartRank.mockReset().mockResolvedValue([{ name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 80 }]);
        try {
            const list = await setup({ hide: false });
            await settle();
            smartRank.mockResolvedValue([{ name: 'A', rank: 1, score: 90 }, { name: 'B', rank: 2, score: 55 }]);
            await syncProxiesLive();
            await settle();
            expect(list.querySelector('[data-name="B"] [data-score-badge]').textContent).toBe('55');
        } finally {
            smartRank.mockReset();
            document.documentElement.style.removeProperty('--smart-enabled');
        }
    });

    it('does not stay held by a pointer that was on the list when the page was left', async () => {
        const list = await setup();
        list.dispatchEvent(new Event('pointerenter'));
        stopProxiesLiveSync();
        startProxiesLiveSync();
        data.proxies.B = node(0);
        await syncProxiesLive();
        await cardsBack(list);
        expect(names(list)).toEqual(['A', 'C']);
    });

    it('leaves the list alone when nothing changed', async () => {
        const list = await setup();
        const before = [...list.children];
        const renders = fetchProxyGroups.mock.calls.length;
        await syncProxiesLive();
        expect([...list.children]).toEqual(before);
        expect(fetchProxyGroups.mock.calls.length).toBe(renders);
    });
});
