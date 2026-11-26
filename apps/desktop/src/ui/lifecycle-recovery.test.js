// @ts-nocheck
import { describe, it, expect, vi, beforeEach } from 'vitest';

const prism = { rebuild: vi.fn(), overrideApplyAll: vi.fn() };
const memory = { restoreProxySelectionResult: vi.fn(), waitForMihomoReady: vi.fn() };
const proxies = { startSmartAutoTest: vi.fn(), stopSmartAutoTest: vi.fn(), syncCoreConfig: vi.fn() };

vi.mock('../api.js', () => ({ abortLatencyTests: vi.fn(), closeAllConnections: vi.fn(), restartCore: vi.fn(), invoke: vi.fn(), proxySwitchMark: vi.fn(() => 0), settleProxySwitches: vi.fn(async () => true), coreReplacements: vi.fn(() => 0), proxySwitchedSince: vi.fn(() => false) }));
vi.mock('@zephyr/shared', () => ({ COMMANDS: {} }));
vi.mock('./state.js', () => ({ appStore: { getState: vi.fn(() => ({})), setState: vi.fn() } }));
vi.mock('./cache.js', () => ({ invalidateSettingsCache: vi.fn(), invalidateProxiesCache: vi.fn(), invalidateConfigCache: vi.fn() }));
vi.mock('./run-config-cache.js', () => ({ invalidateRunConfigCache: vi.fn() }));
vi.mock('../utils/logger.js', () => ({ apiLogger: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() } }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('../i18n.js', () => ({ t: (_k, fb) => fb }));
vi.mock('./prism.js', () => prism);
vi.mock('./proxy-memory.js', () => memory);
vi.mock('./active-profile.js', () => ({ activeProfile: (s, fb = '') => s?.last_config || fb, noteActiveProfile: vi.fn() }));
vi.mock('./proxies.js', () => proxies);
vi.mock('./events.js', () => ({ Bus: { emit: vi.fn() }, Events: { CONFIG_UPDATED: 'config-updated' } }));

const { postRestartRecovery } = await import('./lifecycle.js');

describe('postRestartRecovery result', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        prism.rebuild.mockResolvedValue({ hot_reload_success: true });
        prism.overrideApplyAll.mockResolvedValue([{ success: true }]);
        memory.restoreProxySelectionResult.mockResolvedValue('restored');
        memory.waitForMihomoReady.mockResolvedValue(true);
        proxies.syncCoreConfig.mockResolvedValue(undefined);
    });

    it('reports no failures when every step completes', async () => {
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 0 });
        expect(prism.rebuild).toHaveBeenCalledWith(undefined, { withOverrides: true });
        expect(prism.overrideApplyAll).not.toHaveBeenCalled();
    });

    it('counts a rejected combined script build and skips selection restoration', async () => {
        prism.rebuild.mockRejectedValue(new Error('script failed'));
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(memory.restoreProxySelectionResult).not.toHaveBeenCalled();
    });

    it('restores selection only when a preparation error proves the live base survived', async () => {
        prism.rebuild.mockRejectedValue(new Error('BASE_RUNTIME_CONFIRMED: script preparation failed'));
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(memory.restoreProxySelectionResult).toHaveBeenCalledWith('a.yaml');
        expect(proxies.startSmartAutoTest).toHaveBeenCalled();
    });

    it('does not trust a base-runtime marker embedded in an unrelated error', async () => {
        prism.rebuild.mockRejectedValue(new Error('Script failed: BASE_RUNTIME_CONFIRMED: text'));
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(memory.restoreProxySelectionResult).not.toHaveBeenCalled();
        expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
    });

    it('does not confirm runtime or start automatic tests after a stopped rebuild', async () => {
        const { Bus } = await import('./events.js');
        prism.rebuild.mockResolvedValue({ hot_reload_success: null, hot_reload_uncertain: false });
        await postRestartRecovery('a.yaml');
        expect(Bus.emit).toHaveBeenCalledWith('config-updated', expect.objectContaining({ reloaded: false }));
        expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
        expect(proxies.stopSmartAutoTest).toHaveBeenCalledOnce();
    });

    it('counts failed steps and still runs the rest', async () => {
        memory.restoreProxySelectionResult.mockRejectedValue(new Error('select'));
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(proxies.startSmartAutoTest).toHaveBeenCalled();
    });

    it('counts a proxy restore that reported failure, not one with nothing to restore', async () => {
        memory.restoreProxySelectionResult.mockResolvedValue('nothing');
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 0 });
        memory.restoreProxySelectionResult.mockResolvedValue('failed');
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
    });

    it('counts a Prism rebuild whose reload the core rejected', async () => {
        prism.rebuild.mockResolvedValue({ hot_reload_success: false });
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        prism.rebuild.mockResolvedValue({ hot_reload_success: null });
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(memory.restoreProxySelectionResult).not.toHaveBeenCalled();
    });

    it('keeps an unanswered combined reload unknown for runtime restoration', async () => {
        const { Bus } = await import('./events.js');
        prism.rebuild.mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: true });
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(memory.restoreProxySelectionResult).not.toHaveBeenCalled();
        expect(Bus.emit).toHaveBeenCalledWith('config-updated', expect.objectContaining({ reloaded: false, restoreRuntime: true }));
        expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
        expect(proxies.stopSmartAutoTest).toHaveBeenCalledOnce();
    });

    it('restores the saved node in the running base after an explicit candidate rejection', async () => {
        prism.rebuild.mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: false, hot_reload_error: 'Core rejected reload with HTTP 400' });
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(memory.restoreProxySelectionResult).toHaveBeenCalledExactlyOnceWith('a.yaml');
    });

    it('counts a core that did not become ready once, waits once, and still refreshes', async () => {
        memory.waitForMihomoReady.mockResolvedValue(false);
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(memory.waitForMihomoReady).toHaveBeenCalledTimes(1);
        expect(memory.restoreProxySelectionResult).not.toHaveBeenCalled();
        expect(proxies.startSmartAutoTest).toHaveBeenCalled();
    });

    it('counts config restores that could not finish after the reload', async () => {
        const { Bus } = await import('./events.js');
        Bus.emit.mockImplementation((_event, data) => {
            data?.waitFor?.(Promise.resolve(false));
            data?.waitFor?.(Promise.reject(new Error('x')));
            data?.waitFor?.(Promise.resolve(true));
        });
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 2 });
        expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
        expect(proxies.stopSmartAutoTest).toHaveBeenCalledOnce();
        Bus.emit.mockReset();
    });

    it('still announces the reload when syncing the core config fails', async () => {
        const { Bus } = await import('./events.js');
        proxies.syncCoreConfig.mockRejectedValue(new Error('sync'));
        await expect(postRestartRecovery('a.yaml')).resolves.toEqual({ failed: 1 });
        expect(Bus.emit).toHaveBeenCalledWith('config-updated', expect.objectContaining({ reloaded: true }));
        expect(proxies.startSmartAutoTest).toHaveBeenCalled();
    });

    it('waits for the work handlers hand back before finishing', async () => {
        const { Bus } = await import('./events.js');
        let finish;
        const restoring = new Promise((r) => { finish = r; });
        Bus.emit.mockImplementation((_event, data) => data?.waitFor?.(restoring));
        let done = false;
        const p = postRestartRecovery('a.yaml').then(() => { done = true; });
        await new Promise((r) => setTimeout(r, 10));
        expect(done).toBe(false);
        expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
        finish();
        await p;
        expect(done).toBe(true);
        expect(proxies.startSmartAutoTest).toHaveBeenCalledWith({ confirmedRuntime: true });
        Bus.emit.mockReset();
    });
});
