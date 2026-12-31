import { describe, it, expect, vi, beforeEach } from 'vitest';

const api = {
    abortLatencyTests: vi.fn(),
    closeAllConnections: vi.fn(async () => {}),
    restartCore: vi.fn(),
    invoke: vi.fn(),
    proxySwitchMark: vi.fn(() => 0), settleProxySwitches: vi.fn(async () => true), coreReplacements: vi.fn(() => 0),
    proxySwitchedSince: vi.fn(() => false),
};
vi.mock('../api.js', () => api);
const notify = vi.fn();
vi.mock('./notifications.js', () => ({ showNotification: notify }));
vi.mock('./prism.js', () => ({ rebuild: vi.fn(async () => ({ hot_reload_success: true })), overrideApplyAll: vi.fn(async () => []) }));
vi.mock('./proxy-memory.js', () => ({
    restoreProxySelection: vi.fn(async () => {}),
    restoreProxySelectionResult: vi.fn(async () => 'restored'),
    saveProxySelection: vi.fn(async () => {}),
    waitForMihomoReady: vi.fn(async () => true),
}));
vi.mock('./proxy-groups.js', () => ({ fetchProxyGroups: vi.fn(async () => ({})) }));
vi.mock('./proxies.js', () => ({ startSmartAutoTest: vi.fn(), stopSmartAutoTest: vi.fn(), syncCoreConfig: vi.fn(async () => {}) }));

const { switchToConfig } = await import('./lifecycle.js');
const prism = await import('./prism.js');
const memory = await import('./proxy-memory.js');

describe('switchToConfig', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        api.restartCore.mockResolvedValue({ run: { session: 'current', instance: 2, apply: 1 }, active_config: 'b.yaml' });
    });

    it('keeps traffic and profile ownership intact when preflight refuses the switch', async () => {
        api.restartCore.mockRejectedValueOnce(new Error('candidate rejected'));
        await expect(switchToConfig('b.yaml')).rejects.toThrow('candidate rejected');
        expect(api.abortLatencyTests).toHaveBeenCalledOnce();
        expect(api.closeAllConnections).not.toHaveBeenCalled();
        expect(api.invoke).not.toHaveBeenCalledWith('update_last_config', expect.anything());
        expect(prism.rebuild).not.toHaveBeenCalled();
        expect(memory.restoreProxySelectionResult).not.toHaveBeenCalled();
    });

    it('treats a failed save of the active profile as a warning, not a failed switch', async () => {
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_last_config') throw new Error('disk full');
            return null;
        });
        const result = await switchToConfig('b.yaml');
        expect(result.actualConfig).toBe('b.yaml');
        expect(notify).toHaveBeenCalledWith(expect.any(String), 'warning');
        // The recovery still runs for the profile the core switched to.
        expect(prism.rebuild).toHaveBeenCalledWith(undefined, { withOverrides: true });
        expect(prism.overrideApplyAll).not.toHaveBeenCalled();
        expect(memory.restoreProxySelectionResult).toHaveBeenCalledWith('b.yaml');
    });

    it('saves the next selection under the running profile when its save failed', async () => {
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_last_config') throw new Error('disk full');
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            return null;
        });
        await switchToConfig('b.yaml');
        const { fetchProxyGroups } = await import('./proxy-groups.js');
        fetchProxyGroups.mockResolvedValueOnce({ current: 'HK', uiGroupName: 'Main' });
        api.restartCore.mockResolvedValue({ run: { session: 'current', instance: 2, apply: 1 }, active_config: 'c.yaml' });
        await switchToConfig('c.yaml');
        expect(memory.saveProxySelection).toHaveBeenCalledWith('b.yaml', { node: 'HK', group: 'Main' });
    });

    it('restores no saved selection onto the minimal config when the profile fails to load', async () => {
        api.invoke.mockResolvedValue(null);
        api.restartCore.mockResolvedValue({ run: { session: 'current', instance: 2, apply: 1 }, active_config: null });
        const result = await switchToConfig('b.yaml');
        expect(result.fallbackOccurred).toBe(true);
        expect(memory.restoreProxySelectionResult).toHaveBeenCalledWith('');
        expect(memory.restoreProxySelectionResult).not.toHaveBeenCalledWith('b.yaml');
    });

    it('warns when the switch worked but recovery did not fully restore', async () => {
        api.invoke.mockResolvedValue(null);
        memory.restoreProxySelectionResult.mockResolvedValueOnce('failed');
        const result = await switchToConfig('b.yaml');
        expect(result.actualConfig).toBe('b.yaml');
        expect(notify).toHaveBeenCalledTimes(1);
        expect(notify).toHaveBeenCalledWith(expect.stringMatching(/restor/i), 'warning');
    });

    it('shows no warning when the save works', async () => {
        api.invoke.mockResolvedValue(null);
        await switchToConfig('b.yaml');
        expect(notify).not.toHaveBeenCalled();
        expect(api.closeAllConnections).not.toHaveBeenCalled();
    });
});
