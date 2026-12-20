// @ts-nocheck
import { describe, it, expect, vi, beforeEach } from 'vitest';

const prism = { rebuild: vi.fn(), overrideApplyAll: vi.fn() };
const memory = { restoreProxySelectionResult: vi.fn(), waitForMihomoReady: vi.fn() };
const proxies = { startSmartAutoTest: vi.fn(), stopSmartAutoTest: vi.fn(), syncCoreConfig: vi.fn() };

vi.mock('../api.js', () => ({ abortLatencyTests: vi.fn(), closeAllConnections: vi.fn(), restartCore: vi.fn(), invoke: vi.fn(), proxySwitchMark: vi.fn(() => 0), settleProxySwitches: vi.fn(async () => true), coreReplacements: vi.fn(() => 0), proxySwitchedSince: vi.fn(() => false) }));
vi.mock('@zephyr/shared', () => ({ COMMANDS: { GET_CORE_INSTANCE_REVISION: 'get_core_instance_revision', RUNTIME_DNS_READY: 'runtime_dns_ready', SPEED_TEST_READY_GENERATION: 'speed_test_ready_generation' } }));
vi.mock('./state.js', () => ({ appStore: { getState: vi.fn(() => ({})), setState: vi.fn() } }));
vi.mock('./cache.js', () => ({ invalidateSettingsCache: vi.fn(), invalidateProxiesCache: vi.fn(), invalidateCoreCaches: vi.fn(), invalidateConfigCache: vi.fn() }));
vi.mock('./run-config-cache.js', () => ({ invalidateRunConfigCache: vi.fn() }));
vi.mock('../utils/logger.js', () => ({ apiLogger: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() } }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('../i18n.js', () => ({ t: (_k, fb) => fb }));
vi.mock('./prism.js', () => prism);
vi.mock('./proxy-memory.js', () => memory);
vi.mock('./active-profile.js', () => ({ activeProfile: (s, fb = '') => s?.last_config || fb, noteActiveProfile: vi.fn() }));
vi.mock('./proxies.js', () => proxies);
vi.mock('./events.js', () => ({ Bus: { emit: vi.fn() }, Events: { CONFIG_UPDATED: 'config-updated' }, currentRulesVersion: vi.fn(() => ({ revision: 1 })) }));

const { postRestartRecovery, retryPendingAutoTestAfterDnsRecovery } = await import('./lifecycle.js');
const { invoke, coreReplacements } = await import('../api.js');
const { currentRulesVersion } = await import('./events.js');

describe('postRestartRecovery result', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        coreReplacements.mockReturnValue(0);
        currentRulesVersion.mockReturnValue({ revision: 1 });
        invoke.mockImplementation(async (command) => command === 'get_core_instance_revision' ? 7 : command === 'speed_test_ready_generation' ? 11 : false);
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

    it('does not announce an older recovery after a newer recovery finishes selection restoration', async () => {
        const { Bus } = await import('./events.js');
        let finish;
        memory.restoreProxySelectionResult.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const older = postRestartRecovery('old.yaml');
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            await postRestartRecovery('new.yaml');
            Bus.emit.mockClear();
            finish('restored');
            await older;
            expect(Bus.emit).not.toHaveBeenCalled();
        } finally { finish?.('restored'); await older; }
    });

    it('notices DNS that recovered before the pending candidate was published', async () => {
        const { Bus } = await import('./events.js');
        let finish;
        Bus.emit.mockImplementationOnce((_event, data) => {
            data.waitFor(Promise.resolve(false));
            data.waitFor(new Promise((resolve) => { finish = resolve; }));
        });
        const recovering = postRestartRecovery('a.yaml');
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            invoke.mockImplementation(async (command) => command === 'get_core_instance_revision' ? 7 : command === 'speed_test_ready_generation' ? 11 : true);
            await retryPendingAutoTestAfterDnsRecovery();
            expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
            finish(true);
            await recovering;
            expect(proxies.startSmartAutoTest).toHaveBeenCalledExactlyOnceWith({ confirmedRuntime: true });
            await retryPendingAutoTestAfterDnsRecovery();
            expect(proxies.startSmartAutoTest).toHaveBeenCalledOnce();
        } finally { finish?.(true); await recovering; Bus.emit.mockReset(); }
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
        let registered;
        const registration = new Promise((resolve) => { registered = resolve; });
        Bus.emit.mockImplementation((_event, data) => {
            if (!data?.waitFor) return;
            data.waitFor(restoring);
            registered();
        });
        let done = false;
        const p = postRestartRecovery('a.yaml').then(() => { done = true; });
        try {
            await registration;
            expect(done).toBe(false);
            expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
            finish();
            await p;
            expect(done).toBe(true);
            expect(proxies.startSmartAutoTest).toHaveBeenCalledWith({ confirmedRuntime: true });
        } finally { finish(); await p; Bus.emit.mockReset(); }
    });

    it.each(['current', 'replacement', 'rules', 'generation', 'unconfirmed'])('resumes a failed DNS restoration only with its confirmed core proof: %s', async (change) => {
        const { Bus } = await import('./events.js');
        Bus.emit.mockImplementation((_event, data) => data?.waitFor?.(Promise.resolve(false)));
        try {
            if (change === 'unconfirmed') prism.rebuild.mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: true });
            await postRestartRecovery('a.yaml');
            expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
            if (change === 'current') invoke.mockImplementation(async (command) => command === 'get_core_instance_revision' ? 7 : command === 'speed_test_ready_generation' ? 11 : true);
            if (change === 'replacement') invoke.mockImplementation(async (command) => command === 'get_core_instance_revision' ? 8 : command === 'speed_test_ready_generation' ? 11 : true);
            if (change === 'rules') currentRulesVersion.mockReturnValue({ revision: 2 });
            if (change === 'generation') {
                let generation = 11;
                invoke.mockImplementation(async (command) => command === 'get_core_instance_revision' ? 7 : command === 'speed_test_ready_generation' ? generation++ : true);
            }
            await retryPendingAutoTestAfterDnsRecovery();
            if (change === 'current') expect(proxies.startSmartAutoTest).toHaveBeenCalledExactlyOnceWith({ confirmedRuntime: true });
            else expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
        } finally { Bus.emit.mockReset(); }
    });

    it.each([true, false])('a superseded restoration cannot change the newer recovery scheduler (success=%s)', async (success) => {
        const { Bus } = await import('./events.js');
        let finish;
        let registered;
        const restoring = new Promise((resolve) => { finish = resolve; });
        const registration = new Promise((resolve) => { registered = resolve; });
        Bus.emit.mockImplementationOnce((_event, data) => {
            data.waitFor(restoring);
            registered();
        });
        const older = postRestartRecovery('old.yaml');
        try {
            await registration;
            await postRestartRecovery('new.yaml');
            expect(proxies.startSmartAutoTest).toHaveBeenCalledExactlyOnceWith({ confirmedRuntime: true });
            proxies.startSmartAutoTest.mockClear();
            proxies.stopSmartAutoTest.mockClear();
            finish(success);
            await older;
            expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
            expect(proxies.stopSmartAutoTest).not.toHaveBeenCalled();
        } finally { finish?.(success); await older; Bus.emit.mockReset(); }
    });

    it.each(['renderer', 'rules', 'native', 'unknown-initial', 'unknown-final'])('does not publish scheduler state after restoration loses its core proof: %s', async (change) => {
        const { Bus } = await import('./events.js');
        if (change === 'unknown-initial') invoke.mockResolvedValue(null);
        Bus.emit.mockImplementationOnce((_event, data) => {
            data.waitFor(Promise.resolve().then(() => {
                if (change === 'renderer') coreReplacements.mockReturnValue(1);
                if (change === 'rules') currentRulesVersion.mockReturnValue({ revision: 2 });
                if (change === 'native') invoke.mockResolvedValue(8);
                if (change === 'unknown-final') invoke.mockResolvedValue(null);
                return true;
            }));
        });
        try {
            await postRestartRecovery('a.yaml');
            expect(proxies.startSmartAutoTest).not.toHaveBeenCalled();
            expect(proxies.stopSmartAutoTest).not.toHaveBeenCalled();
        } finally { Bus.emit.mockReset(); }
    });

    it('does not miss a successful DNS retry during the final recovery identity read', async () => {
        const { Bus } = await import('./events.js');
        let finalRead;
        let finish;
        let tokenReads = 0;
        const reading = new Promise((resolve) => { finalRead = resolve; });
        invoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') {
                if (++tokenReads === 3) {
                    finalRead();
                    return new Promise((resolve) => { finish = resolve; });
                }
                return 7;
            }
            return command === 'speed_test_ready_generation' ? 11 : true;
        });
        Bus.emit.mockImplementationOnce((_event, data) => data.waitFor(Promise.resolve(false)));
        const recovering = postRestartRecovery('a.yaml');
        try {
            await reading;
            await retryPendingAutoTestAfterDnsRecovery();
            expect(proxies.startSmartAutoTest).toHaveBeenCalledExactlyOnceWith({ confirmedRuntime: true });
            finish(7);
            await recovering;
            expect(proxies.stopSmartAutoTest).not.toHaveBeenCalled();
            expect(proxies.startSmartAutoTest).toHaveBeenCalledOnce();
        } finally { finish?.(7); await recovering; Bus.emit.mockReset(); }
    });
});
