// @ts-check
import { describe, it, expect, vi, beforeEach, afterEach, beforeAll } from 'vitest';

vi.mock('../api.js', () => ({
    SPECIAL_PROXY_NAMES: new Set(['DIRECT', 'REJECT', 'REJECT-DROP', 'COMPATIBLE', 'PASS', 'PASS-RULE']),
    invoke: vi.fn().mockImplementation((cmd) => {
        if (cmd === 'list_configs') return Promise.resolve([]);
        return Promise.resolve({});
    }),
    isIpcAvailable: vi.fn().mockReturnValue(true),
    getConnections: vi.fn().mockResolvedValue({ connections: [] }),
    getProxies: vi.fn().mockResolvedValue({ proxies: {} }),
    getProxiesMerged: vi.fn(async (data) => data),
    testProxy: vi.fn().mockResolvedValue({ delay: 100 }),
    coreReplacements: vi.fn(() => 0),
    abortLatencyTests: vi.fn(),
    getLatencyTestSignal: vi.fn(() => new AbortController().signal),
    resetLatencyTestController: vi.fn(),
    switchProxy: vi.fn().mockResolvedValue(true),
    switchProxyResult: vi.fn().mockResolvedValue({ ok: true, reason: null }),
    isLatestSwitch: vi.fn(() => true),
    proxySwitchMark: vi.fn(() => 0),
    proxySwitchedSince: vi.fn(() => false),
    getConfig: vi.fn().mockResolvedValue({ mode: 'rule' }),
    closeAllConnections: vi.fn().mockResolvedValue(true),
}));

// These tests read the figures the console settles on; the count-up between
// two figures (utils/number-tween.js, tested on its own) would only delay them.
vi.mock('../utils/number-tween.js', () => ({
    tweenText: (/** @type {HTMLElement | null} */ el, /** @type {string} */ text) => { if (el) el.textContent = text; },
    // proxies.js (loaded through console-home.js) settles a glide on card clicks.
    settleTween: () => {},
    cancelTween: () => {},
}));
vi.mock('../modules/backend-events.js', () => ({
    subscribeToEvents: vi.fn().mockResolvedValue(() => {}),
    getExtLogEvents: vi.fn().mockReturnValue([]),
}));

vi.mock('./sysproxy.js', () => ({
    setSysProxyEnabled: vi.fn().mockResolvedValue(true),
    refreshSysProxyStatus: vi.fn().mockResolvedValue(false),
}));

vi.mock('./cache.js', () => ({
    invalidateProxiesCache: vi.fn(), invalidateCoreCaches: vi.fn(), invalidateConfigCacheOnly: vi.fn(),
    invalidateSettingsCache: vi.fn(),
    invalidateConfigsCache: vi.fn(),
    getSettingsCached: vi.fn().mockResolvedValue({}),
    getConfigsCached: vi.fn().mockResolvedValue({ configs: [] }),
    getProxiesCached: vi.fn().mockResolvedValue({ proxies: {} }),
    proxiesCacheRevision: vi.fn().mockReturnValue(0),
}));

vi.mock('./run-config-cache.js', () => ({
    getRunConfigCached: vi.fn().mockResolvedValue({}),
    invalidateRunConfigCache: vi.fn(),
}));

vi.mock('./notifications.js', () => ({
    showNotification: vi.fn(),
}));

vi.mock('./tun.js', () => ({
    mirrorTunToggle: vi.fn(() => () => {}),
}));

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
    CONSOLE_EXPAND_BREAKPOINT,
    isConsoleFullyExpanded,
    checkConsoleWidthNotification
} from './console-width.js';
import { activateConsole, deactivateConsole, measureLatency, scheduleLatencyRetry, latencyFromHistory, latencyToShow, failedRetryDelay } from './console-home.js';
import { testProxy, getLatencyTestSignal, resetLatencyTestController } from '../api.js';
import { appStore } from './state.js';
import { showNotification } from './notifications.js';
import { t } from '../i18n.js';
import * as speedTest from './speed-test.js';

const __dirname = path.dirname(fileURLToPath(import.meta.url));

describe('Console Dashboard Width Threshold and Notification', () => {
    const EXPAND_QUERY = `(max-width: ${CONSOLE_EXPAND_BREAKPOINT}px)`;
    const NARROW_WIDTH = CONSOLE_EXPAND_BREAKPOINT;
    const EXPANDED_WIDTH = CONSOLE_EXPAND_BREAKPOINT + 1;
    const mmDesc = typeof window !== 'undefined' ? Object.getOwnPropertyDescriptor(window, 'matchMedia') : undefined;

    beforeEach(() => {
        vi.clearAllMocks();
    });

    afterEach(() => {
        try {
            deactivateConsole();
        } catch {
            // ignore
        }
        vi.clearAllMocks();
        if (typeof window !== 'undefined') {
            if (mmDesc) {
                Object.defineProperty(window, 'matchMedia', mmDesc);
            } else {
                delete window.matchMedia;
            }
        }
    });

    it('defines CONSOLE_EXPAND_BREAKPOINT exactly at 1080px', () => {
        expect(CONSOLE_EXPAND_BREAKPOINT).toBe(1080);
    });

    it('matches the @media (max-width: ...px) responsive breakpoint in styles.css', () => {
        const cssPath = path.resolve(__dirname, '../styles.css');
        const cssContent = fs.readFileSync(cssPath, 'utf8');
        expect(cssContent).toMatch(new RegExp(String.raw`@media\s*\(\s*max-width:\s*${CONSOLE_EXPAND_BREAKPOINT}px\s*\)`));
    });

    describe('isConsoleFullyExpanded()', () => {
        it('returns false at exactly CONSOLE_EXPAND_BREAKPOINT (1px short of expanded layout) via matchMedia', () => {
            const mockWin = /** @type {Window} */ ({
                matchMedia: vi.fn().mockImplementation((query) => ({
                    matches: query === EXPAND_QUERY,
                })),
                innerWidth: NARROW_WIDTH,
            });

            const result = isConsoleFullyExpanded(mockWin);
            expect(result).toBe(false);
            expect(mockWin.matchMedia).toHaveBeenCalledWith(EXPAND_QUERY);
        });

        it('returns true at CONSOLE_EXPAND_BREAKPOINT + 1 (fully expanded layout) via matchMedia', () => {
            const mockWin = /** @type {Window} */ ({
                matchMedia: vi.fn().mockImplementation(() => ({
                    matches: false,
                })),
                innerWidth: EXPANDED_WIDTH,
            });

            const result = isConsoleFullyExpanded(mockWin);
            expect(result).toBe(true);
        });

        it('falls back to innerWidth when matchMedia is not a function', () => {
            const mockWin = /** @type {Window} */ ({
                innerWidth: 1200,
            });
            expect(isConsoleFullyExpanded(mockWin)).toBe(true);
        });

        it('falls back to innerWidth at exactly CONSOLE_EXPAND_BREAKPOINT returning false (1px not enough)', () => {
            const mockWin = /** @type {Window} */ ({
                innerWidth: NARROW_WIDTH,
            });
            expect(isConsoleFullyExpanded(mockWin)).toBe(false);
        });

        it('falls back to innerWidth at CONSOLE_EXPAND_BREAKPOINT + 1 returning true (1px enough)', () => {
            const mockWin = /** @type {Window} */ ({
                innerWidth: EXPANDED_WIDTH,
            });
            expect(isConsoleFullyExpanded(mockWin)).toBe(true);
        });

        it('returns false for default window width (860px)', () => {
            const defaultWin = /** @type {Window} */ ({
                innerWidth: 860,
            });
            expect(isConsoleFullyExpanded(defaultWin)).toBe(false);
        });

        it('returns true if window object is null or unavailable', () => {
            expect(isConsoleFullyExpanded(null)).toBe(true);
        });
    });

    describe('checkConsoleWidthNotification()', () => {
        it('pops up info notification when width is CONSOLE_EXPAND_BREAKPOINT (not fully expanded)', () => {
            const mockWin = /** @type {Window} */ ({
                matchMedia: vi.fn().mockReturnValue({ matches: true }),
                innerWidth: NARROW_WIDTH,
            });

            checkConsoleWidthNotification(mockWin);
            expect(showNotification).toHaveBeenCalledTimes(1);
            expect(showNotification).toHaveBeenCalledWith(t('consoleWidthTip'), 'info', null, { log: false });
        });

        it('does NOT pop up notification when width is CONSOLE_EXPAND_BREAKPOINT + 1 (fully expanded)', () => {
            const mockWin = /** @type {Window} */ ({
                matchMedia: vi.fn().mockReturnValue({ matches: false }),
                innerWidth: EXPANDED_WIDTH,
            });

            checkConsoleWidthNotification(mockWin);
            expect(showNotification).not.toHaveBeenCalled();
        });

        it('pops up notification at default 860px window width without logging spam', () => {
            const mockWin = /** @type {Window} */ ({
                innerWidth: 860,
            });

            checkConsoleWidthNotification(mockWin);
            expect(showNotification).toHaveBeenCalledTimes(1);
            expect(showNotification).toHaveBeenCalledWith(t('consoleWidthTip'), 'info', null, { log: false });
        });

        it('verifies 1px precision boundary: triggers at breakpoint, suppresses at breakpoint + 1', () => {
            // CONSOLE_EXPAND_BREAKPOINT (1080px): exactly 1px not enough
            const winNarrow = /** @type {Window} */ ({ innerWidth: NARROW_WIDTH });
            checkConsoleWidthNotification(winNarrow);
            expect(showNotification).toHaveBeenCalledTimes(1);

            // CONSOLE_EXPAND_BREAKPOINT + 1 (1081px): exactly 1px enough to expand
            const winExpanded = /** @type {Window} */ ({ innerWidth: EXPANDED_WIDTH });
            checkConsoleWidthNotification(winExpanded);
            expect(showNotification).toHaveBeenCalledTimes(1); // count unchanged
        });
    });

    describe('activateConsole() does NOT trigger notification on general navigation', () => {
        beforeAll(() => {
            document.body.innerHTML = '<div data-page="console"></div><div data-page="home"></div>';
        });

        it('does not trigger width notification when user merely visits/activates the console page', () => {
            window.matchMedia = vi.fn().mockImplementation((query) => ({
                matches: query === EXPAND_QUERY,
            }));

            try {
                activateConsole();
                expect(showNotification).not.toHaveBeenCalled();
            } finally {
                deactivateConsole();
            }
        });

        it('hands its TUN switch to the shared home-toggle mirror', async () => {
            // The console DOM is built once per module: load a fresh copy so the
            // build (and its call) happens inside this test.
            document.body.innerHTML = '<div data-page="console"></div><div data-page="home"></div>';
            vi.resetModules();
            const fresh = await import('./console-home.js');
            const { mirrorTunToggle: freshMirror } = await import('./tun.js');
            try {
                fresh.activateConsole();
                const tunToggle = document.getElementById('dz-tun-toggle');
                expect(tunToggle).not.toBeNull();
                expect(freshMirror).toHaveBeenCalledWith(tunToggle);
                /** @type {HTMLInputElement} */ (tunToggle).indeterminate = true;
                tunToggle.dispatchEvent(new Event('tun-state-synced'));
                expect(document.getElementById('dz-tun-sub').dataset.i18n).toBe('unknown');
                /** @type {HTMLInputElement} */ (tunToggle).indeterminate = false;
                tunToggle.dispatchEvent(new Event('tun-state-synced'));
                expect(document.getElementById('dz-tun-sub').dataset.i18n).toBe(appStore.get('isTunEnabled') ? 'stateOn' : 'stateOff');
            } finally {
                fresh.deactivateConsole();
            }
        });

        it('keeps picker focus through a preserved diagnostic refresh and closes on replacement', async () => {
            document.body.innerHTML = '<div data-page="console"></div><div data-page="home"></div>';
            vi.resetModules();
            const groups = await import('./proxy-groups.js');
            const proxies = await import('./proxies.js');
            const api = await import('../api.js');
            const state = await import('./state.js');
            const { Bus, Events } = await import('./events.js');
            const snapshot = {
                uiGroupName: 'Main', mainGroup: 'Main', current: 'A',
                data: { proxies: {
                    Main: { type: 'Selector', now: 'A', all: ['A', 'B'] },
                    A: { name: 'A', type: 'Shadowsocks', history: [{ delay: 20 }] },
                    B: { name: 'B', type: 'Shadowsocks', history: [{ delay: 30 }] },
                } },
            };
            const read = vi.spyOn(groups, 'fetchProxyGroups').mockResolvedValue(/** @type {any} */ (snapshot));
            const sync = vi.spyOn(proxies, 'syncCoreConfig').mockResolvedValue(undefined);
            state.appStore.set({ uiGroupName: 'Main', currentOutboundMode: 'rule', isNetworkUpdating: false });
            const fresh = await import('./console-home.js');
            /** @type {((value: any) => void)|undefined} */
            let finishRead;
            vi.useFakeTimers();
            try {
                fresh.activateConsole();
                await vi.advanceTimersByTimeAsync(0);
                expect(document.querySelectorAll('#dz-picker-list [data-node]')).toHaveLength(2);
                document.getElementById('dz-node-picker-btn')?.click();
                const row = /** @type {HTMLElement} */ (document.querySelector('#dz-picker-list [data-node="B"]'));
                row.focus();
                read.mockImplementationOnce(() => new Promise((resolve) => { finishRead = resolve; }));
                vi.mocked(api.switchProxyResult).mockClear();
                Bus.emit(Events.DIAGNOSTICS_INVALIDATED, { rulesChanged: false, selectionsPreserved: true });
                await vi.advanceTimersByTimeAsync(0);
                expect(finishRead).toBeTypeOf('function');
                expect(document.activeElement).toBe(row);
                expect(row.getAttribute('aria-disabled')).toBe('true');
                row.click();
                await vi.advanceTimersByTimeAsync(0);
                expect(api.switchProxyResult).not.toHaveBeenCalled();
                expect(document.getElementById('dz-node-picker')?.classList.contains('dz-hidden')).toBe(false);
                finishRead?.(snapshot);
                await vi.advanceTimersByTimeAsync(0);
                const refreshed = document.querySelector('#dz-picker-list [data-node="B"]');
                expect(refreshed).not.toBe(row);
                expect(document.activeElement).toBe(refreshed);
                expect(refreshed?.getAttribute('aria-disabled')).not.toBe('true');
                Bus.emit(Events.DIAGNOSTICS_INVALIDATED, { restoreRuntime: true });
                expect(document.getElementById('dz-node-picker')?.classList.contains('dz-hidden')).toBe(true);
                expect(document.activeElement).toBe(document.getElementById('dz-node-picker-btn'));
                await vi.advanceTimersByTimeAsync(0);
            } finally {
                finishRead?.(snapshot);
                fresh.deactivateConsole();
                read.mockRestore(); sync.mockRestore();
                vi.clearAllTimers(); vi.useRealTimers();
                document.body.innerHTML = '';
            }
        });
    });

    describe('Settings home_page_mode switch behavior', () => {
        let appStore;
        let invoke;
        let switchHomePageMode;
        let originalInnerWidth;
        let originalMatchMedia;

        beforeAll(async () => {
            const stateMod = await import('./state.js');
            const apiMod = await import('../api.js');
            const settingsMod = await import('./settings.js');
            appStore = stateMod.appStore;
            invoke = apiMod.invoke;
            switchHomePageMode = settingsMod.switchHomePageMode;
            originalInnerWidth = window.innerWidth;
            originalMatchMedia = window.matchMedia;
        });

        afterEach(() => {
            window.innerWidth = originalInnerWidth;
            window.matchMedia = originalMatchMedia;
            document.body.innerHTML = '';
        });

        it('triggers width notification when switching to console mode in a narrow window via production helper', async () => {
            window.innerWidth = NARROW_WIDTH;
            window.matchMedia = vi.fn().mockImplementation((query) => ({
                matches: query === EXPAND_QUERY,
            }));

            appStore.set('homePageMode', 'minimal');
            const setHomeModeUIMock = vi.fn();
            await switchHomePageMode('console', setHomeModeUIMock);

            expect(setHomeModeUIMock).toHaveBeenCalledWith('console');
            expect(invoke).toHaveBeenCalledWith('patch_settings', { patch: { home_page_mode: 'console' } });
            expect(appStore.get('homePageMode')).toBe('console');
            expect(showNotification).toHaveBeenCalledTimes(1);
            expect(showNotification).toHaveBeenCalledWith(t('consoleWidthTip'), 'info', null, { log: false });
        });

        it('does NOT trigger width notification when switching to console mode in a wide window', async () => {
            window.innerWidth = EXPANDED_WIDTH;
            window.matchMedia = vi.fn().mockImplementation(() => ({
                matches: false,
            }));

            appStore.set('homePageMode', 'minimal');
            const setHomeModeUIMock = vi.fn();
            await switchHomePageMode('console', setHomeModeUIMock);

            expect(setHomeModeUIMock).toHaveBeenCalledWith('console');
            expect(invoke).toHaveBeenCalledWith('patch_settings', { patch: { home_page_mode: 'console' } });
            expect(appStore.get('homePageMode')).toBe('console');
            expect(showNotification).not.toHaveBeenCalled();
        });

        it('does NOT trigger width notification when switching to minimal mode', async () => {
            window.innerWidth = NARROW_WIDTH;
            window.matchMedia = vi.fn().mockImplementation((query) => ({
                matches: query === EXPAND_QUERY,
            }));

            appStore.set('homePageMode', 'console');
            const setHomeModeUIMock = vi.fn();
            await switchHomePageMode('minimal', setHomeModeUIMock);

            expect(setHomeModeUIMock).toHaveBeenCalledWith('minimal');
            expect(invoke).toHaveBeenCalledWith('patch_settings', { patch: { home_page_mode: 'minimal' } });
            expect(appStore.get('homePageMode')).toBe('minimal');
            expect(showNotification).not.toHaveBeenCalled();
        });

        it('restores previous mode and does not trigger width notification when persistence fails', async () => {
            window.innerWidth = NARROW_WIDTH;
            window.matchMedia = vi.fn().mockImplementation((query) => ({
                matches: query === EXPAND_QUERY,
            }));

            appStore.set('homePageMode', 'minimal');
            const setHomeModeUIMock = vi.fn();
            invoke.mockRejectedValueOnce(new Error('Persistence failure'));

            await expect(switchHomePageMode('console', setHomeModeUIMock)).rejects.toThrow('Persistence failure');

            expect(setHomeModeUIMock).toHaveBeenNthCalledWith(1, 'console');
            expect(setHomeModeUIMock).toHaveBeenNthCalledWith(2, 'minimal');
            expect(appStore.get('homePageMode')).toBe('minimal');
            expect(showNotification).toHaveBeenCalledWith('Persistence failure', 'error');
            expect(showNotification).not.toHaveBeenCalledWith(t('consoleWidthTip'), 'info', null, { log: false });
        });

        it('after a failed save shows the mode on disk, not the one the screen had', async () => {
            // Disk holds console (saved earlier), while the screen still shows
            // minimal, as after a reset whose repaint was skipped.
            appStore.set('homePageMode', 'minimal');
            await switchHomePageMode('console', vi.fn());
            appStore.set('homePageMode', 'minimal');
            const setHomeModeUIMock = vi.fn();
            invoke.mockRejectedValueOnce(new Error('Persistence failure'));
            await expect(switchHomePageMode('console', setHomeModeUIMock)).rejects.toThrow('Persistence failure');
            expect(setHomeModeUIMock).toHaveBeenLastCalledWith('console');
            expect(appStore.get('homePageMode')).toBe('console');
        });

        it('saves the mode only after a settings write already queued', async () => {
            const { queueSmartConfigWrite } = await import('./settings/auto-switch.js');
            appStore.set('homePageMode', 'minimal');
            let release;
            const earlier = queueSmartConfigWrite(() => new Promise((resolve) => { release = resolve; }));
            invoke.mockClear();
            const p = switchHomePageMode('console', vi.fn());
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            expect(invoke).not.toHaveBeenCalledWith('patch_settings', { patch: { home_page_mode: 'console' } });
            release();
            await earlier;
            await p;
            expect(invoke).toHaveBeenCalledWith('patch_settings', { patch: { home_page_mode: 'console' } });
        });

        it('a reset does not take over a click that is still waiting to save', async () => {
            const { queueSmartConfigWrite } = await import('./settings/auto-switch.js');
            const { resetKeepsHomeMode, homeModeWritesForTests } = await import('./settings.js');
            appStore.set('homePageMode', 'minimal');
            const resetWrite = homeModeWritesForTests();
            expect(resetKeepsHomeMode(resetWrite)).toBe(true);
            let release;
            const earlier = queueSmartConfigWrite(() => new Promise((resolve) => { release = resolve; }));
            const p = switchHomePageMode('console', vi.fn());
            // Nothing written since, but the click is pending: reset must not repaint.
            expect(resetKeepsHomeMode(resetWrite)).toBe(false);
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            release();
            await earlier;
            await p;
            // Saved after the snapshot: still the click's.
            expect(resetKeepsHomeMode(resetWrite)).toBe(false);
        });

        it('saves a different mode clicked while the first is saving, after it', async () => {
            appStore.set('homePageMode', 'minimal');
            const setUI = vi.fn();
            let resolveInvoke;
            invoke.mockClear();
            invoke.mockReturnValueOnce(new Promise((resolve) => { resolveInvoke = resolve; }));
            // Emitted only after a save has finished.
            const { Bus, Events } = await import('./events.js');
            const settled = [];
            const offSettled = Bus.on(Events.HOME_PAGE_MODE_CHANGED, (/** @type {any} */ e) => settled.push(e.mode));
            const p1 = switchHomePageMode('console', setUI);
            await vi.waitFor(() => expect(resolveInvoke).toBeTypeOf('function'));
            await switchHomePageMode('minimal', setUI);
            // The click shows at once, and is not lost.
            expect(setUI).toHaveBeenLastCalledWith('minimal');
            resolveInvoke({ ok: true });
            await p1;
            await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('patch_settings', { patch: { home_page_mode: 'minimal' } }));
            const writes = invoke.mock.calls.filter((c) => c[0] === 'patch_settings').map((c) => c[1].patch.home_page_mode);
            expect(writes).toEqual(['console', 'minimal']);
            // The second save itself finished (the store started as minimal,
            // so reading it alone would prove nothing), and left it there.
            await vi.waitFor(() => expect(settled).toEqual(['console', 'minimal']));
            offSettled();
            expect(appStore.get('homePageMode')).toBe('minimal');
            expect(setUI).toHaveBeenLastCalledWith('minimal');
        });

        it('keeps the last click when it returns to the mode being saved', async () => {
            appStore.set('homePageMode', 'minimal');
            const ui = vi.fn();
            let resolveInvoke;
            invoke.mockReturnValueOnce(new Promise((resolve) => { resolveInvoke = resolve; }));
            const p1 = switchHomePageMode('console', ui);
            await switchHomePageMode('minimal', ui);
            await switchHomePageMode('console', ui);
            resolveInvoke({ ok: true });
            await p1;
            await new Promise((r) => setTimeout(r, 0));
            const writes = invoke.mock.calls.filter((c) => c[0] === 'patch_settings').map((c) => c[1].patch.home_page_mode);
            expect(writes).toEqual(['console']);
            expect(appStore.get('homePageMode')).toBe('console');
            expect(ui).toHaveBeenLastCalledWith('console');
        });

        it('prevents concurrent mode switches — second call is a no-op while first is in flight', async () => {
            appStore.set('homePageMode', 'minimal');
            const setHomeModeUIMock = vi.fn();

            // Mock invoke to return a controllable promise so we can interleave calls
            let resolveInvoke;
            invoke.mockReturnValueOnce(new Promise((resolve) => { resolveInvoke = resolve; }));

            // Start first switch — don't await yet
            const p1 = switchHomePageMode('console', setHomeModeUIMock);

            // Attempt second switch while first is still in flight
            const p2 = switchHomePageMode('console', setHomeModeUIMock);

            // Resolve the first invocation
            resolveInvoke({ ok: true });
            await Promise.all([p1, p2]);

            // setHomeModeUI should have been called only once (for the first switch)
            expect(setHomeModeUIMock).toHaveBeenCalledTimes(1);
            expect(setHomeModeUIMock).toHaveBeenCalledWith('console');
            // invoke should have been called only once
            expect(invoke).toHaveBeenCalledTimes(1);
        });
    });

    describe('latencyFromHistory()', () => {
        it('shows the core history unless a test from here is newer', () => {
            const history = [{ time: '2026-10-21T05:00:00.000Z', delay: 120 }, { time: '2026-10-21T05:01:00.000Z', delay: 0 }];
            const at = Date.parse('2026-10-21T05:01:00.000Z');
            expect(latencyFromHistory([], undefined)).toBeNull();
            expect(latencyFromHistory(history, undefined)).toEqual({ delay: -1, at });
            const newer = { delay: 85, at: at + 1000 };
            expect(latencyFromHistory(history, newer)).toBe(newer);
            expect(latencyFromHistory(history, { delay: 85, at: at - 1000 })).toEqual({ delay: -1, at });
            // Entries without a readable time keep the history first.
            expect(latencyFromHistory([{ delay: 90 }], newer)?.delay).toBe(90);
        });
    });

    describe('failedRetryDelay()', () => {
        it('waits only for what is left of the retry interval', () => {
            expect(failedRetryDelay(100_000, 100_000)).toBe(30_100);
            expect(failedRetryDelay(100_000, 120_000)).toBe(10_100);
            expect(failedRetryDelay(100_000, 200_000)).toBe(100);
            expect(failedRetryDelay(undefined, 5)).toBe(30_100);
        });
    });

    describe('latencyToShow()', () => {
        it('measures again once our own failed test is old, even with older history', () => {
            const history = [{ time: new Date(1_000).toISOString(), delay: 120 }];
            const failed = { delay: -1, at: 10_000 };
            // Recent failure: shown as a timeout, no new test yet.
            expect(latencyToShow(history, failed, 20_000)).toBe(failed);
            expect(latencyToShow([], failed, 20_000)).toBe(failed);
            // 30 s later: measure again instead of showing it forever.
            expect(latencyToShow(history, failed, 41_000)).toBeNull();
            expect(latencyToShow([], failed, 41_000)).toBeNull();
            // A good result from here is kept; never tested means measure now.
            const ok = { delay: 80, at: 10_000 };
            expect(latencyToShow(history, ok, 999_000)).toBe(ok);
            expect(latencyToShow([], undefined)).toBeNull();
            // Newer core history wins over an old failure from here.
            expect(latencyToShow([{ time: new Date(50_000).toISOString(), delay: 95 }], failed, 60_000)?.delay).toBe(95);
        });

        it('also retries a failure recorded in the core history once it is old', () => {
            const history = [{ time: new Date(10_000).toISOString(), delay: 0 }];
            // The saved value is rebuilt from history on each read, never the same object.
            const seen = latencyFromHistory(history, undefined) ?? undefined;
            expect(latencyToShow(history, seen, 20_000)?.delay).toBe(-1);
            expect(latencyToShow(history, seen, 41_000)).toBeNull();
        });
    });

    describe('measureLatency()', () => {
        afterEach(() => {
            // A failed assertion must not leak a running full test or a stopped signal.
            vi.useRealTimers();
            appStore.set('isTestingLatency', false);
            vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        });

        it('tells a stopped test apart from a failed one', async () => {
            const stop = new AbortController();
            vi.mocked(getLatencyTestSignal).mockReturnValue(stop.signal);
            vi.mocked(testProxy).mockImplementationOnce(async () => {
                stop.abort();
                return -1;
            });
            expect(await measureLatency('HK')).toEqual({ delay: -1, cancelled: true });

            // A controller stopped before the test is replaced first, so a later
            // stop is still told apart and a plain failure stays a failure.
            const fresh = new AbortController();
            vi.mocked(resetLatencyTestController).mockImplementationOnce(() => {
                vi.mocked(getLatencyTestSignal).mockReturnValue(fresh.signal);
            });
            vi.mocked(testProxy).mockResolvedValueOnce(-1);
            expect(await measureLatency('HK')).toEqual({ delay: -1, cancelled: false });
            expect(resetLatencyTestController).toHaveBeenCalledTimes(1);
            vi.mocked(testProxy).mockImplementationOnce(async () => {
                fresh.abort();
                return -1;
            });
            expect(await measureLatency('HK')).toEqual({ delay: -1, cancelled: true });
        });

        it('leaves a stopped full test winding down alone', async () => {
            const stop = new AbortController();
            stop.abort();
            vi.mocked(getLatencyTestSignal).mockReturnValue(stop.signal);
            vi.mocked(resetLatencyTestController).mockClear();
            appStore.set('isTestingLatency', true);
            vi.mocked(testProxy).mockClear();
            expect(await measureLatency('HK')).toEqual({ delay: -1, cancelled: true });
            expect(resetLatencyTestController).not.toHaveBeenCalled();
            expect(testProxy).not.toHaveBeenCalled();
            appStore.set('isTestingLatency', false);
        });

        it('retries a cancelled probe only after a stopped full test has finished', async () => {
            const stop = new AbortController();
            stop.abort();
            vi.mocked(getLatencyTestSignal).mockReturnValue(stop.signal);
            appStore.set('isTestingLatency', true);
            const run = vi.fn();
            scheduleLatencyRetry(run);
            await new Promise((r) => setTimeout(r, 300));
            expect(run).not.toHaveBeenCalled();
            appStore.set('isTestingLatency', false);
            await new Promise((r) => setTimeout(r, 0));
            expect(run).toHaveBeenCalledTimes(1);
        });

        it('never retries in the same tick, and can be cancelled', async () => {
            vi.useFakeTimers();
            vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
            const run = vi.fn();
            scheduleLatencyRetry(run);
            await Promise.resolve();
            expect(run).not.toHaveBeenCalled();
            await vi.advanceTimersByTimeAsync(250);
            expect(run).toHaveBeenCalledTimes(1);
            const cancelled = vi.fn();
            scheduleLatencyRetry(cancelled)();
            await vi.advanceTimersByTimeAsync(250);
            expect(cancelled).not.toHaveBeenCalled();
        });

        it.each([false, true])('waits for the stopped download route before retrying (cancelled=%s)', async (cancelled) => {
            /** @type {() => void} */
            let changed = () => {};
            /** @type {() => void} */
            let release = () => {};
            const running = vi.spyOn(speedTest, 'isSpeedTestBusy').mockReturnValue(true);
            const listen = vi.spyOn(speedTest, 'onSpeedTestChange').mockImplementation((callback) => {
                changed = callback;
                return () => {};
            });
            const barrier = vi.spyOn(speedTest, 'withSpeedTestGroup').mockImplementation(() => new Promise((resolve) => {
                release = () => resolve(undefined);
            }));
            try {
                const run = vi.fn();
                const stop = scheduleLatencyRetry(run);
                running.mockReturnValue(false);
                changed();
                await Promise.resolve();
                expect(run).not.toHaveBeenCalled();
                if (cancelled) stop();
                release();
                await Promise.resolve(); await Promise.resolve();
                expect(run).toHaveBeenCalledTimes(cancelled ? 0 : 1);
                stop();
            } finally {
                running.mockRestore();
                listen.mockRestore();
                barrier.mockRestore();
            }
        });

        it('keeps a usable delay even if a stop lands right after it', async () => {
            const stop = new AbortController();
            vi.mocked(getLatencyTestSignal).mockReturnValue(stop.signal);
            vi.mocked(testProxy).mockImplementationOnce(async () => {
                stop.abort();
                return 87;
            });
            expect(await measureLatency('JP')).toEqual({ delay: 87, cancelled: false });
            vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
            vi.mocked(testProxy).mockResolvedValueOnce(999999);
            expect(await measureLatency('JP')).toEqual({ delay: -1, cancelled: false });
        });

        it('discards a positive delay when a newer pass replaced its controller', async () => {
            const busy = vi.spyOn(speedTest, 'isSpeedTestBusy').mockReturnValue(false);
            vi.mocked(testProxy).mockClear();
            vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
            vi.mocked(testProxy).mockImplementationOnce(async () => {
                vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
                return 42;
            });
            try {
                const outcome = await measureLatency('JP');
                expect(testProxy).toHaveBeenCalledWith('JP', 5000);
                expect(outcome).toEqual({ delay: -1, cancelled: true });
            } finally {
                busy.mockRestore();
            }
        });
    });
});

describe('current node card: unlock check row', () => {
    it('shows the unlock check entry where the host:port line was, for the node the card resolves', async () => {
        document.body.innerHTML = '<div data-page="console"></div><div data-page="home"></div>';
        vi.resetModules();
        const groups = await import('./proxy-groups.js');
        const proxies = await import('./proxies.js');
        const state = await import('./state.js');
        const runner = await import('./unlock/runner.js');
        const entry = await import('./unlock/entry.js');
        // The card shows the group's selection resolved down to its leaf node.
        const snapshot = {
            uiGroupName: 'Main', mainGroup: 'Main', current: 'Auto',
            data: { proxies: {
                Main: { type: 'Selector', now: 'Auto', all: ['Auto', 'JP 01'] },
                Auto: { type: 'URLTest', now: 'JP 01', all: ['JP 01'] },
                'JP 01': { name: 'JP 01', type: 'Vmess', history: [{ delay: 20 }] },
            } },
        };
        const read = vi.spyOn(groups, 'fetchProxyGroups').mockResolvedValue(/** @type {any} */ (snapshot));
        const sync = vi.spyOn(proxies, 'syncCoreConfig').mockResolvedValue(undefined);
        const start = vi.spyOn(runner, 'startUnlockCheck').mockImplementation(() => {});
        state.appStore.set({ uiGroupName: 'Main', currentOutboundMode: 'rule', isNetworkUpdating: false });
        const fresh = await import('./console-home.js');
        vi.useFakeTimers();
        try {
            fresh.activateConsole();
            // The server address is no longer on the card; the row is the unlock entry.
            expect(document.getElementById('dz-node-host')).toBeNull();
            const row = document.getElementById('dz-node-unlock');
            expect(row).not.toBeNull();
            // The exit IP line comes first under the name; the unlock line follows it.
            const ip = document.getElementById('dz-node-ip');
            expect(ip && row && (ip.compareDocumentPosition(row) & Node.DOCUMENT_POSITION_FOLLOWING)).toBeTruthy();
            // Hidden until the card knows its node.
            expect(row?.hidden).toBe(true);
            await vi.advanceTimersByTimeAsync(0);
            expect(read).toHaveBeenCalled();
            expect(document.getElementById('dz-node-name')?.dataset.leaf).toBe('JP 01');
            expect(row?.hidden).toBe(false);
            const startBtn = /** @type {HTMLElement|null} */ (row?.querySelector('[data-entry="start"]') ?? null);
            expect(startBtn).not.toBeNull();
            // The line checks the leaf the console itself resolved, not the group.
            entry.initUnlockEntries();
            startBtn?.click();
            expect(start).toHaveBeenCalledWith(['JP 01']);
            // Leaving proxy mode clears the row at once: the old node is not
            // offered while the card has not confirmed a real node.
            state.appStore.set({ currentOutboundMode: 'direct' });
            // Subscribers are microtask-batched; the card repaint follows.
            await Promise.resolve();
            expect(row?.hidden).toBe(true);
            // The refresh the mode switch starts still reads the group's
            // node; once it has painted the card, the row stays hidden.
            const reads = read.mock.calls.length;
            await vi.advanceTimersByTimeAsync(0);
            expect(read.mock.calls.length).toBeGreaterThan(reads);
            expect(document.getElementById('dz-node-name')?.dataset.leaf).toBe('JP 01');
            expect(row?.hidden).toBe(true);
        } finally {
            fresh.deactivateConsole();
            read.mockRestore(); sync.mockRestore(); start.mockRestore();
            vi.clearAllTimers(); vi.useRealTimers();
            document.body.innerHTML = '';
        }
    });
});

describe('node host label', () => {
    it('drops the colon when a node has no port and keeps a port range', async () => {
        const { hostLabel } = await import('./console-home.js');
        expect(hostLabel({ server: 'sg.example.com', port: 443 })).toBe('sg.example.com:443');
        expect(hostLabel({ server: 'sg.example.com' })).toBe('sg.example.com');
        expect(hostLabel({ server: 'sg.example.com', port: '20000-50000' })).toBe('sg.example.com:20000-50000');
        expect(hostLabel({ server: '2001:db8::1', port: 443 })).toBe('[2001:db8::1]:443');
        expect(hostLabel(undefined)).toBe('');
    });
});

describe('subscription card: scheduled update', () => {
    it('updates a card kept through a rename under its new name', async () => {
        document.body.innerHTML = '<div data-page="console"></div><div data-page="home"></div>';
        vi.resetModules();
        const configs = [{ name: 'a.yaml', url_display: 'https://example.com/sub', sub_info: `upload=0; download=${1024 ** 3}; total=${10 * 1024 ** 3}` }];
        let stored = 'a.yaml';
        let listFails = false;
        const api = await import('../api.js');
        const cache = await import('./cache.js');
        vi.mocked(cache.getSettingsCached).mockImplementation(async () => ({ last_config: stored }));
        vi.mocked(api.invoke).mockImplementation((cmd) => {
            if (cmd === 'list_configs') return listFails ? Promise.reject(new Error('read failed')) : Promise.resolve(configs);
            if (cmd === 'get_settings') return Promise.resolve({ last_config: stored });
            if (cmd === 'download_sub_batch') return Promise.resolve([{ success: true }]);
            return Promise.resolve({});
        });
        const { Bus, Events } = await import('./events.js');
        const { noteProfileRenamed } = await import('./active-profile.js');
        const fresh = await import('./console-home.js');
        const btn = () => /** @type {HTMLButtonElement | null} */ (document.getElementById('dz-sub-update-btn'));
        try {
            fresh.activateConsole();
            await vi.waitFor(() => expect(document.getElementById('dz-sub-used-val')?.textContent).toBe('1 GB'));
            // Renamed; the re-reads of the list fail, so the card keeps a.yaml's figures.
            listFails = true;
            noteProfileRenamed('a.yaml', 'c.yaml');
            stored = 'c.yaml';
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'c.yaml' });
            await new Promise((resolve) => setTimeout(resolve, 0));
            await new Promise((resolve) => setTimeout(resolve, 0));
            // Named as the profile Update Now downloads.
            await vi.waitFor(() => expect(document.getElementById('dz-sub-name')?.textContent).toBe('c'));
            btn()?.click();
            await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('download_sub_batch', expect.objectContaining({ items: [{ name: 'c.yaml' }] })));
        } finally {
            fresh.deactivateConsole();
            vi.mocked(cache.getSettingsCached).mockReset();
            vi.mocked(api.invoke).mockImplementation((cmd) => Promise.resolve(cmd === 'list_configs' ? [] : {}));
            document.body.innerHTML = '';
        }
    });

    it('re-reads the active profile\'s usage after the scheduler saves it, and only for that profile', async () => {
        document.body.innerHTML = '<div data-page="console"></div><div data-page="home"></div>';
        vi.resetModules();
        const GB = 1024 ** 3;
        const profile = (/** @type {number} */ usedGb) => [{
            name: 'a.yaml',
            url_display: 'https://example.com/sub',
            sub_info: `upload=0; download=${usedGb * GB}; total=${100 * GB}`,
        }];
        let configs = profile(14);
        const api = await import('../api.js');
        const cache = await import('./cache.js');
        vi.mocked(cache.getSettingsCached).mockResolvedValue({ last_config: 'a.yaml' });
        vi.mocked(api.invoke).mockImplementation((cmd) => Promise.resolve(cmd === 'list_configs' ? configs : {}));
        const { Bus, Events } = await import('./events.js');
        const fresh = await import('./console-home.js');
        const used = () => document.getElementById('dz-sub-used-val')?.textContent;
        const reads = () => vi.mocked(api.invoke).mock.calls.filter(([cmd]) => cmd === 'list_configs').length;
        try {
            fresh.activateConsole();
            await vi.waitFor(() => expect(used()).toBe('14 GB'));

            configs = profile(30);
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
            await vi.waitFor(() => expect(used()).toBe('30 GB'));

            // A failed re-read of the same profile keeps the last figures.
            vi.mocked(api.invoke).mockImplementationOnce(() => Promise.reject(new Error('read failed')));
            const failedAt = reads();
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
            await vi.waitFor(() => expect(reads()).toBe(failedAt + 1));
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(used()).toBe('30 GB');

            // So does a failed read of the settings themselves.
            vi.mocked(cache.getSettingsCached).mockRejectedValueOnce(new Error('settings read failed'));
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
            await new Promise((resolve) => setTimeout(resolve, 0));
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(used()).toBe('30 GB');

            // Another profile's update leaves the card alone.
            const count = reads();
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'b.yaml' });
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(reads()).toBe(count);

            // Renamed (no CONFIG_UPDATED) while the card kept its old read:
            // the new name's update is still this card's.
            const { noteProfileRenamed } = await import('./active-profile.js');
            noteProfileRenamed('a.yaml', 'c.yaml');
            vi.mocked(cache.getSettingsCached).mockResolvedValue({ last_config: 'c.yaml' });
            // Still the card's profile: a failed re-read keeps its figures.
            vi.mocked(api.invoke).mockImplementationOnce(() => Promise.reject(new Error('read failed')));
            const renamedAt = reads();
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'c.yaml' });
            await vi.waitFor(() => expect(reads()).toBe(renamedAt + 1));
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(used()).toBe('30 GB');

            configs = profile(42).map((c) => ({ ...c, name: 'c.yaml' }));
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'c.yaml' });
            await vi.waitFor(() => expect(used()).toBe('42 GB'));

            // Renamed again while the list was read, which still named c.yaml:
            // the card follows it to d.yaml.
            configs = profile(50).map((c) => ({ ...c, name: 'c.yaml' }));
            vi.mocked(api.invoke).mockImplementationOnce(() => {
                noteProfileRenamed('c.yaml', 'd.yaml');
                return Promise.resolve(configs);
            });
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'c.yaml' });
            await vi.waitFor(() => expect(used()).toBe('50 GB'));
            configs = profile(60).map((c) => ({ ...c, name: 'd.yaml' }));
            vi.mocked(cache.getSettingsCached).mockResolvedValue({ last_config: 'd.yaml' });
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'd.yaml' });
            await vi.waitFor(() => expect(used()).toBe('60 GB'));
        } finally {
            fresh.deactivateConsole();
            vi.mocked(api.invoke).mockImplementation((cmd) => Promise.resolve(cmd === 'list_configs' ? [] : {}));
            document.body.innerHTML = '';
        }
    });
});

describe('Console follows the core\'s background results', () => {
    const map = () => ({
        Main: { type: 'Selector', now: 'Auto', all: ['Auto', 'JP 01'] },
        Auto: { type: 'URLTest', now: 'HK 01', all: ['HK 01', 'JP 01'] },
        'HK 01': { name: 'HK 01', type: 'Vmess', history: [{ delay: 50 }] },
        'JP 01': { name: 'JP 01', type: 'Vmess', history: [{ delay: 80 }] },
        'US 01': { name: 'US 01', type: 'Vmess', history: [{ delay: 90 }] },
    });

    it('reads every failed figure of a member alike in the node signature', async () => {
        const { consoleNodeSignature } = await import('./console-home.js');
        const zero = map(); zero['JP 01'].history = [{ delay: 0 }];
        const capped = map(); capped['JP 01'].history = [{ delay: 999999 }];
        expect(consoleNodeSignature(capped, 'Main')).toBe(consoleNodeSignature(zero, 'Main'));
        // A failure is still not a figure, nor no result at all.
        expect(consoleNodeSignature(zero, 'Main')).not.toBe(consoleNodeSignature(map(), 'Main'));
        const untested = map(); untested['JP 01'].history = [];
        expect(consoleNodeSignature(zero, 'Main')).not.toBe(consoleNodeSignature(untested, 'Main'));
    });

    it('changes the node signature with what the card shows, and only with that', async () => {
        const { consoleNodeSignature } = await import('./console-home.js');
        const base = consoleNodeSignature(map(), 'Main');
        expect(base).not.toBe('');
        const moved = map(); moved.Auto.now = 'JP 01';
        expect(consoleNodeSignature(moved, 'Main')).not.toBe(base);
        const slower = map(); slower['HK 01'].history.push({ delay: 0 });
        expect(consoleNodeSignature(slower, 'Main')).not.toBe(base);
        const unrelated = map(); unrelated['US 01'].history.push({ delay: 300 });
        expect(consoleNodeSignature(unrelated, 'Main')).toBe(base);
        // A newer check that repeats the figure is still a newer result.
        const again = map(); again['HK 01'].history = [{ delay: 50, time: '2026-12-25T13:00:00Z' }];
        const later = map(); later['HK 01'].history = [{ delay: 50, time: '2026-12-25T13:05:00Z' }];
        expect(consoleNodeSignature(later, 'Main')).not.toBe(consoleNodeSignature(again, 'Main'));
        // Another member's figure alone shows: a new time on the same figure is no change.
        const memberAgain = map(); memberAgain['JP 01'].history = [{ delay: 80, time: 'Fri 2026-12-25 9:00 PM CST (UTC+08:00)' }];
        const memberLater = map(); memberLater['JP 01'].history = [{ delay: 80, time: 'Fri 2026-12-25 9:05 PM CST (UTC+08:00)' }];
        expect(consoleNodeSignature(memberLater, 'Main')).toBe(consoleNodeSignature(memberAgain, 'Main'));
        // Another nested selector listing the same nodes is another target
        // for the faster-node buttons.
        const twin = map();
        twin.Main = { type: 'Selector', now: 'S1', all: ['S1', 'S2'] };
        twin.S1 = { type: 'Selector', now: 'HK 01', all: ['HK 01', 'JP 01'] };
        twin.S2 = { type: 'Selector', now: 'HK 01', all: ['HK 01', 'JP 01'] };
        const moved2 = structuredClone(twin); moved2.Main.now = 'S2';
        expect(consoleNodeSignature(moved2, 'Main')).not.toBe(consoleNodeSignature(twin, 'Main'));
        // A node added to the outer group of a nested selector is a new
        // picker and Compare entry, though the leaf and Auto stay the same.
        const added = map(); added.Main.all.push('US 01');
        expect(consoleNodeSignature(added, 'Main')).not.toBe(base);
        // A member replaced under the same name by another kind of node, a
        // member that was missing and is now listed, or a nested group that
        // routes to another leaf (its address shows in the picker).
        const replaced = map(); replaced['JP 01'].type = 'Trojan';
        expect(consoleNodeSignature(replaced, 'Main')).not.toBe(base);
        // The node in use replaced under the same name, kind and figures by
        // another adapter: another server, exit address and unlock results.
        const swapped = map(); swapped['HK 01'].id = 'adapter-2';
        expect(consoleNodeSignature(swapped, 'Main')).not.toBe(base);
        const partial = map(); delete partial['JP 01'];
        expect(consoleNodeSignature(map(), 'Main')).not.toBe(consoleNodeSignature(partial, 'Main'));
        const nested = map();
        nested.Main = { type: 'Selector', now: 'JP 01', all: ['JP 01', 'Auto'] };
        nested.Auto = { type: 'URLTest', all: ['HK 01', 'US 01'], now: 'HK 01', history: [] };
        const nestedMoved = structuredClone(nested); nestedMoved.Auto.now = 'US 01';
        expect(consoleNodeSignature(nestedMoved, 'Main')).not.toBe(consoleNodeSignature(nested, 'Main'));
        // The group turns into an automatic one, or is hidden: the card can
        // no longer switch it.
        const automatic = map(); automatic.Main.type = 'URLTest';
        expect(consoleNodeSignature(automatic, 'Main')).not.toBe(base);
        const hidden = map(); hidden.Main.hidden = true;
        expect(consoleNodeSignature(hidden, 'Main')).not.toBe(base);
        // A nested selector's outer group lists a node of its own: its delay
        // shows in the picker and Compare too.
        const outer = map();
        outer.Main = { type: 'Selector', now: 'Inner', all: ['Inner', 'US 01'] };
        outer.Inner = { type: 'Selector', now: 'HK 01', all: ['HK 01', 'JP 01'] };
        const outerSlower = structuredClone(outer); outerSlower['US 01'].history = [{ delay: 400 }];
        expect(consoleNodeSignature(outerSlower, 'Main')).not.toBe(consoleNodeSignature(outer, 'Main'));
        expect(consoleNodeSignature(map(), 'Missing')).toBe('');
        expect(consoleNodeSignature(undefined, 'Main')).toBe('');
    });

    /**
     * Console open on a core whose /proxies read is `ctx.data` (null: the
     * core gives nothing), with fake timers, for `body`.
     * @param {{ initial?: any, groupsFor?: (ctx: any) => any, sync?: (ctx: any) => void | Promise<void>, prepare?: (ctx: any) => Promise<void> }} setup
     * @param {(ctx: any) => Promise<void>} body
     */
    async function withLiveConsole({ initial = { proxies: map() }, groupsFor, sync, prepare }, body) {
        document.body.innerHTML = '<div data-page="console"></div><div data-page="home" class="hidden"></div>';
        vi.resetModules();
        const groups = await import('./proxy-groups.js');
        const proxies = await import('./proxies.js');
        const state = await import('./state.js');
        const cache = await import('./cache.js');
        /** @type {any} */
        const ctx = { data: initial, group: 'Main', state, leaf: () => document.getElementById('dz-node-name')?.dataset.leaf };
        const mainGroups = (/** @type {any} */ c) => (c.data ? {
            uiGroupName: 'Main', mainGroup: 'Main', current: 'Auto', proxies: ['Auto', 'JP 01'], data: c.data,
        } : null);
        ctx.read = vi.spyOn(groups, 'fetchProxyGroups').mockImplementation(async () => (groupsFor || mainGroups)(ctx));
        const syncSpy = vi.spyOn(proxies, 'syncCoreConfig').mockImplementation(async () => { await sync?.(ctx); });
        vi.mocked(cache.getProxiesCached).mockImplementation(async () => ctx.data || { proxies: {} });
        state.appStore.set({ uiGroupName: 'Main', currentOutboundMode: 'rule', isNetworkUpdating: false });
        await prepare?.(ctx);
        const fresh = await import('./console-home.js');
        vi.useFakeTimers();
        try {
            ctx.console = fresh;
            fresh.activateConsole();
            await body(ctx);
        } finally {
            fresh.deactivateConsole();
            state.appStore.set({ isTestingLatency: false });
            ctx.read.mockRestore(); syncSpy.mockRestore();
            vi.mocked(cache.getProxiesCached).mockReset().mockResolvedValue({ proxies: {} });
            // A failed assertion must not leave the card held for later tests.
            vi.mocked((await import('../api.js')).proxySwitchedSince).mockReturnValue(false);
            vi.mocked(cache.proxiesCacheRevision).mockReturnValue(0);
            vi.clearAllTimers(); vi.useRealTimers();
            document.body.innerHTML = '';
        }
    }
    const autoOnJapan = () => ({ proxies: { ...map(), Auto: { type: 'URLTest', now: 'JP 01', all: ['HK 01', 'JP 01'] } } });

    it('reads the node card again when an Auto group moved to another node in the background', async () => {
        await withLiveConsole({}, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            expect(ctx.leaf()).toBe('HK 01');
            const reads = ctx.read.mock.calls.length;
            // Nothing changed: the background read leaves the card alone.
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.read.mock.calls.length).toBe(reads);
            // A health check stamps a new time on another member's same figure:
            // the card shows nothing new.
            ctx.data = { proxies: map() };
            ctx.data.proxies['JP 01'].history = [{ delay: 80, time: 'Sat 2026-12-26 2:00 AM CST (UTC+08:00)' }];
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.read.mock.calls.length).toBe(reads);
            // The core's url-test moved Auto to JP 01 on its own.
            ctx.data = autoOnJapan();
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.read.mock.calls.length).toBeGreaterThan(reads);
            expect(ctx.leaf()).toBe('JP 01');
            // The shown group is gone from the core: the card is read again too.
            const before = ctx.read.mock.calls.length;
            const { Main: _gone, ...rest } = map();
            ctx.data = { proxies: rest };
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.read.mock.calls.length).toBeGreaterThan(before);
        });
    });
    it('keeps the picker\'s subscription tabs when a background read of them fails, and reads them again', async () => {
        const api = await import('../api.js');
        const configs = [{ name: 'a.yaml', url_display: 'https://example.com/a' }, { name: 'b.yaml', url_display: 'https://example.com/b' }];
        let listFails = false;
        vi.mocked(api.invoke).mockImplementation((cmd) => {
            if (cmd === 'list_configs') return listFails ? Promise.reject(new Error('read failed')) : Promise.resolve(configs);
            return Promise.resolve({});
        });
        const tabs = () => Array.from(document.querySelectorAll('#dz-picker-subs [data-file]')).map((el) => /** @type {HTMLElement} */ (el).dataset.file);
        const listReads = () => vi.mocked(api.invoke).mock.calls.filter(([cmd]) => cmd === 'list_configs').length;
        try {
            await withLiveConsole({}, async (ctx) => {
                await vi.advanceTimersByTimeAsync(0);
                expect(tabs()).toEqual(['a.yaml', 'b.yaml']);
                // The core moved Auto; the subscription list cannot be read this time.
                listFails = true;
                ctx.data = autoOnJapan();
                await vi.advanceTimersByTimeAsync(30_000);
                expect(ctx.leaf()).toBe('JP 01');
                expect(tabs()).toEqual(['a.yaml', 'b.yaml']);
                // Nothing else changed, but the tabs were not read: the next read tries again.
                listFails = false;
                const before = listReads();
                await vi.advanceTimersByTimeAsync(30_000);
                expect(listReads()).toBeGreaterThan(before);
                expect(tabs()).toEqual(['a.yaml', 'b.yaml']);
            });
        } finally {
            vi.mocked(api.invoke).mockImplementation((cmd) => Promise.resolve(cmd === 'list_configs' ? [] : {}));
        }
    }, 20_000);
    it('clears the lower-latency choices when a background read finds no node selected', async () => {
        const onJapan = () => ({ proxies: { ...map(), Main: { type: 'Selector', now: 'JP 01', all: ['HK 01', 'JP 01'] } } });
        const alts = () => Array.from(document.querySelectorAll('#dz-node-alts-list .dz-alt')).map((el) => /** @type {HTMLElement} */ (el).dataset.node);
        await withLiveConsole({
            initial: onJapan(),
            groupsFor: (/** @type {any} */ c) => ({
                uiGroupName: 'Main', mainGroup: 'Main', current: c.data.proxies.Main.now, proxies: c.data.proxies.Main.all, data: c.data,
            }),
        }, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            expect(ctx.leaf()).toBe('JP 01');
            expect(alts()).toEqual(['HK 01']);
            // The group was emptied in the background: nothing is selected any more.
            ctx.data = { proxies: { ...map(), Main: { type: 'Selector', now: '', all: [] } } };
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.leaf() || '').toBe('');
            expect(alts()).toEqual([]);
            expect(document.getElementById('dz-node-alts')?.hidden).toBe(true);
        });
    });
    it('fits the lower-latency tiles to a wide card: caption first, then trailing tiles, then the block', async () => {
        const nodes = (/** @type {Record<string, number>} */ delays) => Object.fromEntries(Object.entries(delays).map(([name, delay]) => [name, { name, type: 'Vmess', history: [{ delay }] }]));
        const data = () => ({ proxies: { ...nodes({ 'A 01': 40, 'B 01': 90, 'C 01': 120, 'D 01': 165, 'E 01': 170, 'JP 01': 200 }), Main: { type: 'Selector', now: 'JP 01', all: ['A 01', 'B 01', 'C 01', 'D 01', 'E 01', 'JP 01'] } } });
        const shown = () => Array.from(document.querySelectorAll('#dz-node-alts-list .dz-alt')).filter((el) => !(/** @type {HTMLElement} */ (el)).hidden).map((el) => /** @type {HTMLElement} */ (el).dataset.node);
        const innerWidth = window.innerWidth;
        try {
            await withLiveConsole({
                initial: data(),
                groupsFor: (/** @type {any} */ c) => ({
                    uiGroupName: 'Main', mainGroup: 'Main', current: c.data.proxies.Main.now, proxies: c.data.proxies.Main.all, data: c.data,
                }),
            }, async (ctx) => {
                await vi.advanceTimersByTimeAsync(0);
                expect(ctx.leaf()).toBe('JP 01');
                // At most four, fastest first, each tile's figure banded like the card's badge.
                expect(shown()).toEqual(['A 01', 'B 01', 'C 01', 'D 01']);
                expect(Array.from(document.querySelectorAll('#dz-node-alts-list .home-alt-ms')).map((el) => /** @type {HTMLElement} */ (el).dataset.q))
                    .toEqual(['fast', 'medium', 'medium', 'slow']);
                // A wide card of fixed height: a caption line and two tiles across.
                const wrap = /** @type {HTMLElement} */ (document.getElementById('dz-node-alts'));
                const card = /** @type {HTMLElement} */ (wrap.closest('.glass-card'));
                let room = 100;
                Object.defineProperty(card, 'clientHeight', { configurable: true, get: () => room });
                Object.defineProperty(card, 'scrollHeight', {
                    configurable: true,
                    get: () => {
                        if (wrap.hidden) return Math.min(room, 40);
                        const lines = Math.ceil(shown().length / 2);
                        return Math.max(room, 40 + (wrap.classList.contains('is-tight') ? 0 : 20) + lines * 30);
                    },
                });
                Object.defineProperty(window, 'innerWidth', { configurable: true, value: 1280 });
                const refit = () => window.dispatchEvent(new Event('resize'));
                refit();
                expect(document.documentElement.classList.contains('dz-wide')).toBe(true);
                // Without the caption all four fit.
                expect(wrap.classList.contains('is-tight')).toBe(true);
                expect(shown()).toEqual(['A 01', 'B 01', 'C 01', 'D 01']);
                // Shorter: a whole line of tiles goes, never half of one. A focused
                // tile that goes hands its focus on, though hiding it drops focus
                // (as the browser does).
                const last = /** @type {HTMLElement} */ (document.querySelector('#dz-node-alts-list .dz-alt[data-node="D 01"]'));
                last.focus();
                Object.defineProperty(last, 'hidden', {
                    configurable: true,
                    get() { return this.hasAttribute('hidden'); },
                    set(v) { this.toggleAttribute('hidden', !!v); if (v) this.blur(); },
                });
                room = 80;
                refit();
                expect(shown()).toEqual(['A 01', 'B 01']);
                expect(/** @type {HTMLElement} */ (document.activeElement).dataset.node).toBe('B 01');
                expect(wrap.hidden).toBe(false);
                // No room for any: the block hides.
                room = 30;
                refit();
                expect(shown()).toEqual([]);
                expect(wrap.hidden).toBe(true);
                // Room again: everything comes back with its caption.
                room = 200;
                refit();
                expect(shown()).toEqual(['A 01', 'B 01', 'C 01', 'D 01']);
                expect(wrap.classList.contains('is-tight')).toBe(false);
                expect(wrap.hidden).toBe(false);
            });
        } finally {
            Object.defineProperty(window, 'innerWidth', { configurable: true, value: innerWidth });
        }
    });
    it('paints nothing from a background read a switch made elsewhere may predate', async () => {
        const api = await import('../api.js');
        // The real comparison: a switch counts only when it lands after the mark the refresh took.
        let switches = 0;
        vi.mocked(api.proxySwitchMark).mockImplementation(() => switches);
        vi.mocked(api.proxySwitchedSince).mockImplementation((mark) => mark !== switches);
        const groupsFor = (/** @type {any} */ c) => {
            // A scheduled failover switches while the refresh reads the groups.
            if (c.failover) switches++;
            return c.data ? { uiGroupName: 'Main', mainGroup: 'Main', current: 'Auto', proxies: ['Auto', 'JP 01'], data: c.data } : null;
        };
        try {
            await withLiveConsole({ groupsFor }, async (ctx) => {
                await vi.advanceTimersByTimeAsync(0);
                ctx.failover = true;
                ctx.data = autoOnJapan();
                await vi.advanceTimersByTimeAsync(30_000);
                expect(ctx.leaf()).toBe('HK 01');
                ctx.failover = false;
                await vi.advanceTimersByTimeAsync(30_000);
                expect(ctx.leaf()).toBe('JP 01');
            });
        } finally {
            vi.mocked(api.proxySwitchMark).mockImplementation(() => 0);
            vi.mocked(api.proxySwitchedSince).mockImplementation(() => false);
        }
    });
    it('measures a same-named replacement again instead of keeping the old server\'s test', async () => {
        const untested = (/** @type {string} */ id) => {
            const proxies = map(); proxies['HK 01'] = { name: 'HK 01', type: 'Vmess', id, history: [] };
            return { proxies };
        };
        vi.mocked(testProxy).mockClear();
        vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        /** @type {(value: number) => void} */
        let finish = () => {};
        vi.mocked(testProxy).mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        await withLiveConsole({ initial: untested('a1') }, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            expect(ctx.leaf()).toBe('HK 01');
            const probes = vi.mocked(testProxy).mock.calls.filter(([name]) => name === 'HK 01').length;
            expect(probes).toBeGreaterThan(0);
            // A provider swaps the server under the same name, still untested,
            // while the old server's test runs; it ends before the card reads.
            ctx.data = untested('a2');
            await vi.advanceTimersByTimeAsync(1_000);
            finish(40);
            await vi.advanceTimersByTimeAsync(35_000);
            expect(vi.mocked(testProxy).mock.calls.filter(([name]) => name === 'HK 01').length).toBeGreaterThan(probes);
        });
    });
    it('files a figure read from a record without an id under the adapter an earlier read named', async () => {
        const read = (/** @type {string | undefined} */ id, /** @type {any[]} */ history) => {
            const proxies = map(); proxies['HK 01'] = { name: 'HK 01', type: 'Vmess', ...(id ? { id } : {}), history };
            return { proxies };
        };
        vi.mocked(testProxy).mockClear().mockResolvedValue(99);
        vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        await withLiveConsole({ initial: read('a1', [{ delay: 50 }]) }, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            const refresh = async () => {
                ctx.console.deactivateConsole();
                ctx.console.activateConsole();
                await vi.advanceTimersByTimeAsync(0);
            };
            // A read whose record carries no id shows a newer figure.
            ctx.data = read(undefined, [{ delay: 70, time: new Date().toISOString() }]);
            await refresh();
            expect(document.getElementById('dz-node-lat')?.textContent).toBe('70');
            const probes = vi.mocked(testProxy).mock.calls.filter(([name]) => name === 'HK 01').length;
            // The same adapter again, without that history: the figure is its own.
            ctx.data = read('a1', []);
            await refresh();
            expect(document.getElementById('dz-node-lat')?.textContent).toBe('70');
            expect(vi.mocked(testProxy).mock.calls.filter(([name]) => name === 'HK 01').length).toBe(probes);
        });
        vi.mocked(testProxy).mockReset();
    });
    it('drops a test that ends after a read named another adapter for the node', async () => {
        const untested = (/** @type {string} */ id) => {
            const proxies = map(); proxies['HK 01'] = { name: 'HK 01', type: 'Vmess', id, history: [] };
            return { proxies };
        };
        vi.mocked(testProxy).mockClear();
        vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        /** @type {(value: number) => void} */
        let finish = () => {};
        vi.mocked(testProxy).mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        await withLiveConsole({ initial: untested('a1') }, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            // A foreground refresh reads the replacement before the old
            // server's test ends.
            ctx.data = untested('a2');
            ctx.console.deactivateConsole();
            ctx.console.activateConsole();
            await vi.advanceTimersByTimeAsync(0);
            finish(40);
            await vi.advanceTimersByTimeAsync(0);
            expect(document.getElementById('dz-node-lat')?.textContent).not.toBe('40');
        });
    });
    it('looks the exit address up again for a same-named replacement', async () => {
        const record = (/** @type {string} */ id) => {
            const proxies = map(); proxies['HK 01'] = { ...proxies['HK 01'], id };
            return { proxies };
        };
        /** @type {any} */
        let forget;
        const prepare = async () => { forget = vi.spyOn(await import('./exit-ip.js'), 'invalidateExitIpNode'); };
        await withLiveConsole({ initial: record('a1'), prepare }, async (ctx) => {
            try {
                await vi.advanceTimersByTimeAsync(0);
                expect(forget).not.toHaveBeenCalled();
                // A read whose record has no id says nothing about the server:
                // the replacement after it is still compared with a1.
                ctx.data = record('');
                await vi.advanceTimersByTimeAsync(30_000);
                expect(forget).not.toHaveBeenCalled();
                ctx.data = record('a2');
                await vi.advanceTimersByTimeAsync(30_000);
                expect(forget).toHaveBeenCalledWith('HK 01');
                // Replaced again while Console was away: the foreground refresh
                // on return (its early paint records the id first) forgets it too.
                forget.mockClear();
                ctx.console.deactivateConsole();
                ctx.data = record('a3');
                ctx.console.activateConsole();
                await vi.advanceTimersByTimeAsync(0);
                expect(forget).toHaveBeenCalledWith('HK 01');
            } finally {
                forget.mockRestore();
            }
        });
    });
    it('keeps the leaf\'s adapter when a read lacks its record and the group stands in', async () => {
        const record = (/** @type {boolean} */ withLeaf) => {
            const proxies = /** @type {any} */ (map());
            proxies.Auto.id = 'g1';
            proxies['HK 01'] = { ...proxies['HK 01'], id: 'a1' };
            if (!withLeaf) delete proxies['HK 01'];
            return { proxies };
        };
        /** @type {any} */
        let forget;
        const prepare = async () => { forget = vi.spyOn(await import('./exit-ip.js'), 'invalidateExitIpNode'); };
        await withLiveConsole({ initial: record(true), prepare }, async (ctx) => {
            try {
                await vi.advanceTimersByTimeAsync(0);
                expect(ctx.leaf()).toBe('HK 01');
                // The provider read failed: the Auto group is no new server for HK 01.
                ctx.data = record(false);
                await vi.advanceTimersByTimeAsync(30_000);
                ctx.data = record(true);
                await vi.advanceTimersByTimeAsync(30_000);
                expect(forget).not.toHaveBeenCalled();
            } finally {
                forget.mockRestore();
            }
        });
    });
    it('keeps the adapter a failed test was filed under when it retries', async () => {
        const failing = (/** @type {string} */ id) => {
            const proxies = map(); proxies['HK 01'] = { name: 'HK 01', type: 'Vmess', id, history: [{ time: new Date().toISOString(), delay: 0 }] };
            return { proxies };
        };
        vi.mocked(testProxy).mockClear().mockResolvedValue(0);
        vi.mocked(getLatencyTestSignal).mockReturnValue(new AbortController().signal);
        /** @type {any} */
        let forget;
        const prepare = async () => { forget = vi.spyOn(await import('./exit-ip.js'), 'invalidateExitIpNode'); };
        await withLiveConsole({ initial: failing('a1'), prepare }, async (ctx) => {
            try {
                await vi.advanceTimersByTimeAsync(0);
                // The failure is retried without a read; the server is then replaced.
                await vi.advanceTimersByTimeAsync(31_000);
                expect(vi.mocked(testProxy).mock.calls.some(([name]) => name === 'HK 01')).toBe(true);
                ctx.data = failing('a2');
                await vi.advanceTimersByTimeAsync(30_000);
                expect(forget).toHaveBeenCalledWith('HK 01');
            } finally {
                forget.mockRestore();
                vi.mocked(testProxy).mockReset().mockResolvedValue({ delay: 100 });
            }
        });
    });
    it('reads the card again when a latency test ends during a background read', async () => {
        /** @type {any} */
        let revision;
        const groupsFor = (/** @type {any} */ c) => {
            if (c.testEnds) { c.testEnds = false; vi.mocked(revision).mockReturnValue(1); }
            return { uiGroupName: 'Main', mainGroup: 'Main', current: 'Auto', proxies: ['Auto', 'JP 01'], data: c.data };
        };
        const prepare = async () => { revision = (await import('./cache.js')).proxiesCacheRevision; };
        await withLiveConsole({ groupsFor, prepare }, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            const reads = ctx.read.mock.calls.length;
            // The read in flight predates the test's figures: it paints nothing
            // and reads again once idle rather than a tick later.
            ctx.testEnds = true;
            ctx.data = autoOnJapan();
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.read.mock.calls.length).toBe(reads + 1);
            expect(ctx.leaf()).toBe('HK 01');
            await vi.advanceTimersByTimeAsync(5_000);
            expect(ctx.read.mock.calls.length).toBe(reads + 2);
            expect(ctx.leaf()).toBe('JP 01');
        });
        vi.mocked(revision).mockReturnValue(0);
    });
    it('does not stay held by a pointer that was on the card when Console was left', async () => {
        await withLiveConsole({}, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            document.querySelector('.dz-node-wrap')?.dispatchEvent(new Event('pointerenter'));
            ctx.console.deactivateConsole();
            ctx.console.activateConsole();
            await vi.advanceTimersByTimeAsync(0);
            ctx.data = autoOnJapan();
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.leaf()).toBe('JP 01');
        });
    });
    it('keeps the exit address line while its details are open, through a background refresh', async () => {
        /** @type {any} */
        let lookup;
        /** @type {any} */
        let open;
        const prepare = async () => {
            lookup = vi.spyOn(await import('./exit-ip.js'), 'exitIpFor').mockResolvedValue(/** @type {any} */ ({ ip: '203.0.113.7' }));
            open = vi.spyOn(await import('./node-details.js'), 'nodeDetailsOpenIn').mockReturnValue(false);
        };
        await withLiveConsole({ prepare }, async (ctx) => {
            try {
                await vi.advanceTimersByTimeAsync(0);
                const line = () => document.querySelector('#dz-node-ip .home-ip-btn');
                expect(line()).not.toBeNull();
                // A newer health check of the node shown: the card is drawn
                // again, and its address lookup is slow.
                /** @type {(v: any) => void} */
                let answer = () => {};
                lookup.mockImplementation(() => new Promise((resolve) => { answer = resolve; }));
                ctx.data = { proxies: map() };
                ctx.data.proxies['HK 01'].history = [{ delay: 50, time: 'Sat 2026-12-26 4:50 AM CST (UTC+08:00)' }];
                await vi.advanceTimersByTimeAsync(30_000);
                // The user opens the details meanwhile; the lookup then fails.
                open.mockReturnValue(true);
                answer(null);
                await vi.advanceTimersByTimeAsync(0);
                expect(line()).not.toBeNull();
                // Once they are done the line is looked up again.
                open.mockReturnValue(false);
                lookup.mockResolvedValue(null);
                await vi.advanceTimersByTimeAsync(2_500);
                expect(line()).toBeNull();
            } finally {
                lookup.mockRestore(); open.mockRestore();
            }
        });
    });
    it('moves keyboard focus to the picker when a background move removes the focused address line', async () => {
        /** @type {any} */
        let lookup;
        const prepare = async () => {
            lookup = vi.spyOn(await import('./exit-ip.js'), 'exitIpFor').mockResolvedValue(/** @type {any} */ ({ ip: '203.0.113.7' }));
        };
        await withLiveConsole({ prepare }, async (ctx) => {
            try {
                await vi.advanceTimersByTimeAsync(0);
                const btn = /** @type {HTMLElement|null} */ (document.querySelector('#dz-node-ip .home-ip-btn'));
                expect(btn).not.toBeNull();
                btn?.focus();
                expect(document.activeElement).toBe(btn);
                // Auto moves to JP 01 in the background; its lookup is slow.
                lookup.mockImplementation(() => new Promise(() => {}));
                ctx.data = autoOnJapan();
                await vi.advanceTimersByTimeAsync(30_000);
                expect(ctx.leaf()).toBe('JP 01');
                expect(btn?.isConnected).toBe(false);
                expect(document.activeElement).toBe(document.getElementById('dz-node-picker-btn'));
            } finally {
                lookup.mockRestore();
            }
        });
    });
    it('holds a moved node\'s address line while the picker opened during its lookup', async () => {
        /** @type {any} */
        let lookup;
        const prepare = async () => {
            lookup = vi.spyOn(await import('./exit-ip.js'), 'exitIpFor').mockResolvedValue(null);
        };
        await withLiveConsole({ prepare }, async (ctx) => {
            try {
                await vi.advanceTimersByTimeAsync(0);
                const line = () => document.querySelector('#dz-node-ip .home-ip-btn');
                /** @type {(v: any) => void} */
                let answer = () => {};
                lookup.mockImplementation(() => new Promise((resolve) => { answer = resolve; }));
                // Auto moved to JP 01 in the background; its lookup is slow.
                ctx.data = autoOnJapan();
                await vi.advanceTimersByTimeAsync(30_000);
                expect(ctx.leaf()).toBe('JP 01');
                // The user opens the picker meanwhile; the address then arrives.
                const picker = document.getElementById('dz-node-picker');
                picker?.classList.remove('dz-hidden');
                answer({ ip: '203.0.113.9' });
                await vi.advanceTimersByTimeAsync(0);
                expect(line()).toBeNull();
                // Once it is closed the line is drawn.
                picker?.classList.add('dz-hidden');
                lookup.mockResolvedValue({ ip: '203.0.113.9' });
                await vi.advanceTimersByTimeAsync(2_500);
                expect(line()).not.toBeNull();
            } finally {
                lookup.mockRestore();
            }
        });
    });
    it('waits for a full latency test begun elsewhere before reading the card again', async () => {
        await withLiveConsole({}, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            expect(ctx.leaf()).toBe('HK 01');
            const reads = ctx.read.mock.calls.length;
            // A full test started on Proxies is still running: its half-way
            // figures do not redraw the card.
            ctx.state.appStore.set({ isTestingLatency: true });
            ctx.data = autoOnJapan();
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.read.mock.calls.length).toBe(reads);
            expect(ctx.leaf()).toBe('HK 01');
            ctx.state.appStore.set({ isTestingLatency: false });
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.leaf()).toBe('JP 01');
        });
    });
    it.each([false, true])('draws an open picker anew when a background read finds its group gone (pressed=%s)', async (pressed) => {
        let openDuringRead = false;
        await withLiveConsole({
            groupsFor: (ctx) => ({
                uiGroupName: ctx.group, mainGroup: ctx.group, current: ctx.data.proxies[ctx.group]?.now,
                proxies: ctx.data.proxies[ctx.group]?.all || [], data: ctx.data,
            }),
            // Like the real one, the sync drops a selected group the core no longer has.
            sync: (ctx) => {
                // The user opens the picker while the background refresh reads.
                if (openDuringRead) document.getElementById('dz-node-picker')?.classList.remove('dz-hidden');
                // Or presses a subscription tab: its controls are not replaced under the press.
                if (openDuringRead && pressed) document.querySelector('.dz-node-wrap')?.dispatchEvent(new Event('pointerdown'));
                const selected = ctx.state.appStore.get('uiGroupName');
                if (selected && !ctx.data.proxies[selected]) ctx.state.appStore.set('uiGroupName', null);
            },
        }, async (ctx) => {
            await vi.advanceTimersByTimeAsync(0);
            expect(ctx.leaf()).toBe('HK 01');
            // The core's config drops Main for Other; the background refresh
            // that follows finds the picker opened during its read.
            openDuringRead = true;
            const { Main: _gone, ...rest } = map();
            ctx.data = { proxies: { ...rest, Other: { type: 'Selector', now: 'US 01', all: ['US 01', 'JP 01'] } } };
            ctx.group = 'Other';
            await vi.advanceTimersByTimeAsync(30_000);
            const listed = () => Array.from(document.querySelectorAll('#dz-picker-list [data-node]'), (row) => /** @type {HTMLElement} */ (row).dataset.node);
            if (pressed) {
                expect(listed()).not.toContain('US 01');
                openDuringRead = false;
                window.dispatchEvent(new Event('pointerup'));
                await vi.advanceTimersByTimeAsync(30_000);
            }
            // The open picker lists Other's nodes, usable, not Main's disabled rows.
            const rows = Array.from(document.querySelectorAll('#dz-picker-list [data-node]'));
            expect(rows.map((row) => /** @type {HTMLElement} */ (row).dataset.node)).toEqual(['US 01', 'JP 01']);
            expect(rows.some((row) => row.getAttribute('aria-disabled') === 'true')).toBe(false);
        });
    });
    it('reads the card again once the core comes back after the opening refresh gave up', async () => {
        await withLiveConsole({ initial: null }, async (ctx) => {
            // The opening refresh and its retries all find nothing.
            await vi.advanceTimersByTimeAsync(10_000);
            expect(ctx.leaf()).toBeFalsy();
            ctx.data = { proxies: map() };
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.leaf()).toBe('HK 01');
            // Painted: from now on only a change reads it again.
            const reads = ctx.read.mock.calls.length;
            await vi.advanceTimersByTimeAsync(60_000);
            expect(ctx.read.mock.calls.length).toBe(reads);
        });
    });
    it('reads the card again at once when a provider replaces a node under the same name after the opening refresh gave up', async () => {
        let coreDown = true;
        await withLiveConsole({
            sync: () => { if (coreDown) throw new Error('config read failed'); },
        }, async (ctx) => {
            await vi.advanceTimersByTimeAsync(60_000);
            expect(ctx.leaf()).toBeFalsy();
            coreDown = false;
            // The groups read the same: not tried again yet.
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.leaf()).toBeFalsy();
            // Only HK 01's adapter changed (another server, same name): tried now.
            ctx.data = { proxies: map() };
            ctx.data.proxies['HK 01'].id = 'replacement';
            await vi.advanceTimersByTimeAsync(30_000);
            expect(ctx.leaf()).toBe('HK 01');
        });
    });
    it('reads the card again after a while when a failure outside the groups clears, the groups unchanged', async () => {
        let coreDown = true;
        await withLiveConsole({
            sync: () => { if (coreDown) throw new Error('config read failed'); },
        }, async (ctx) => {
            // The opening refresh, its retries and the first recovery try all fail.
            await vi.advanceTimersByTimeAsync(60_000);
            expect(ctx.leaf()).toBeFalsy();
            coreDown = false;
            // The groups read the same as before: tried again after a while.
            await vi.advanceTimersByTimeAsync(150_000);
            expect(ctx.leaf()).toBe('HK 01');
        });
    });
});
