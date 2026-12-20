import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { COMMANDS } from '@zephyr/shared';

const mocks = vi.hoisted(() => ({
    invoke: vi.fn(),
    clearProviderCache: vi.fn(),
    invalidateProxiesCache: vi.fn(), invalidateCoreCaches: vi.fn(),
    invalidateConfigCache: vi.fn(),
    invalidateRunConfigCache: vi.fn(),
    emit: vi.fn(),
}));
vi.mock('../api.js', () => ({ invoke: mocks.invoke, clearProviderCache: mocks.clearProviderCache }));
vi.mock('./cache.js', () => ({ invalidateProxiesCache: mocks.invalidateProxiesCache, invalidateConfigCache: mocks.invalidateConfigCache }));
vi.mock('./run-config-cache.js', () => ({ invalidateRunConfigCache: mocks.invalidateRunConfigCache }));
vi.mock('./events.js', () => ({ Bus: { emit: mocks.emit }, Events: { CONFIG_UPDATED: 'config-updated' } }));
vi.mock('../i18n.js', () => ({ t: (key) => key }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));

import { apply, rebuild, rebuildWithOverrides, getLastTrace, overrideSetContent, overrideRefreshRemote, scriptExecute } from './prism.js';

describe('restoring settings after a config reload', () => {
    beforeEach(() => {
        vi.useFakeTimers();
        Object.values(mocks).forEach((mock) => mock.mockReset());
    });
    afterEach(() => vi.useRealTimers());

    it('runs the script sandbox without writing or announcing a reload', async () => {
        const result = { success: true, error: null, duration_us: 25, logs: [] };
        mocks.invoke.mockResolvedValueOnce(result);
        await expect(scriptExecute('console.log("hello")', 'preview')).resolves.toEqual(result);
        expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(COMMANDS.SCRIPT.EXECUTE, { script: 'console.log("hello")', scriptName: 'preview' });
        expect(mocks.emit).not.toHaveBeenCalled();
        expect(mocks.clearProviderCache).not.toHaveBeenCalled();
    });

    it('waits for registered restores and clears every config cache', async () => {
        mocks.invoke.mockResolvedValue({ status: { hot_reload_success: true } });
        let restore;
        let restoreSecond;
        mocks.emit.mockImplementation((_event, data) => {
            data.waitFor(new Promise((resolve) => { restore = resolve; }));
            data.waitFor(new Promise((resolve) => { restoreSecond = resolve; }));
        });
        const pending = apply();
        let settled = false;
        void pending.then(() => { settled = true; });
        await vi.advanceTimersByTimeAsync(0);
        expect(settled).toBe(false);
        expect(mocks.clearProviderCache).toHaveBeenCalledOnce();
        expect(mocks.invalidateProxiesCache).toHaveBeenCalledOnce();
        expect(mocks.invalidateConfigCache).toHaveBeenCalledOnce();
        expect(mocks.invalidateRunConfigCache).toHaveBeenCalledOnce();
        expect(mocks.emit).toHaveBeenCalledWith('config-updated', expect.objectContaining({ reloaded: true }));
        restore(true);
        await vi.advanceTimersByTimeAsync(0);
        expect(settled).toBe(false);
        restoreSecond(true);
        await expect(pending).resolves.toEqual({ status: { hot_reload_success: true } });
        expect(vi.getTimerCount()).toBe(0);
    });

    it('reads a confirmed backend trace when this webview has no trace', async () => {
        mocks.invoke.mockResolvedValueOnce({ status: { hot_reload_success: true }, trace: [] });
        await apply();
        mocks.invoke.mockClear();
        const trace = [{ source_file: 'background.prism.yaml', patch_id: 'background' }];
        mocks.invoke.mockResolvedValueOnce(trace);
        await expect(getLastTrace()).resolves.toEqual(trace);
        expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(COMMANDS.PRISM.GET_LAST_TRACE);
    });

    it.each([apply, rebuild, rebuildWithOverrides])('uses the backend trace response after a reload is rejected', async (run) => {
        const trace = [`accepted-${run.name}`];
        mocks.invoke.mockResolvedValueOnce({ hot_reload_success: true, trace });
        await run();
        mocks.invoke.mockResolvedValueOnce(trace);
        await expect(getLastTrace()).resolves.toEqual(trace);
        mocks.invoke.mockResolvedValueOnce({ hot_reload_success: false, trace: ['rejected'] });
        await run();
        mocks.invoke.mockResolvedValueOnce([]);
        await expect(getLastTrace()).resolves.toEqual([]);
    });

    it('keeps an accepted apply trace even when DNS restoration fails', async () => {
        mocks.invoke.mockResolvedValue({ status: { hot_reload_success: true }, trace: ['accepted-apply'] });
        mocks.emit.mockImplementation((_event, data) => data.waitFor(Promise.resolve(false)));
        await expect(apply()).resolves.toMatchObject({ core_reload_confirmed: true, runtime_restore_success: false });
        mocks.invoke.mockResolvedValueOnce(['accepted-apply']);
        await expect(getLastTrace()).resolves.toEqual(['accepted-apply']);
        mocks.invoke.mockResolvedValue({ status: { hot_reload_success: false, hot_reload_uncertain: true }, trace: ['uncertain-apply'] });
        await apply();
        mocks.invoke.mockResolvedValueOnce([]);
        await expect(getLastTrace()).resolves.toEqual([]);
    });

    it('refreshes an existing trace from the current confirmed backend build', async () => {
        mocks.invoke.mockResolvedValueOnce(['first']).mockResolvedValueOnce(['background']).mockResolvedValueOnce([]);
        await expect(getLastTrace()).resolves.toEqual(['first']);
        await expect(getLastTrace()).resolves.toEqual(['background']);
        await expect(getLastTrace()).resolves.toEqual([]);
        expect(mocks.invoke.mock.calls.every(([command]) => command === COMMANDS.PRISM.GET_LAST_TRACE)).toBe(true);
    });

    it.each([rebuild, rebuildWithOverrides])('reports removal bookkeeping once while preserving a confirmed reload through %s', async (run) => {
        const { showNotification } = await import('./notifications.js');
        vi.mocked(showNotification).mockClear();
        mocks.invoke.mockResolvedValueOnce({ hot_reload_success: true, removal_bookkeeping_error: 'Metadata write failed' });
        await expect(run()).resolves.toMatchObject({ hot_reload_success: true });
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledExactlyOnceWith('Metadata write failed', 'warning'));
        if (run === rebuildWithOverrides) expect(mocks.emit).toHaveBeenCalledWith('config-updated', expect.objectContaining({ reloaded: true }));
    });

    it('reports an apply as not fully running when a restore never replies', async () => {
        mocks.invoke.mockResolvedValue({ status: { hot_reload_success: true }, trace: [] });
        mocks.emit.mockImplementation((_event, data) => data.waitFor(new Promise(() => {})));
        const pending = apply();
        await vi.advanceTimersByTimeAsync(70_000);
        await expect(pending).resolves.toMatchObject({ hot_reload_success: false, status: { hot_reload_success: false }, core_reload_confirmed: true, runtime_restore_success: false });
        expect(vi.getTimerCount()).toBe(0);
    });

    it('waits for restoration through the DNS contention and save window', async () => {
        mocks.invoke.mockResolvedValue({ status: { hot_reload_success: true }, trace: [] });
        mocks.emit.mockImplementation((_event, data) => data.waitFor(new Promise((resolve) => setTimeout(() => resolve(true), 65_000))));
        const pending = apply();
        let complete = false;
        void pending.then(() => { complete = true; });
        await vi.advanceTimersByTimeAsync(30_000);
        expect(complete).toBe(false);
        await vi.advanceTimersByTimeAsync(35_000);
        await expect(pending).resolves.toMatchObject({ status: { hot_reload_success: true } });
        expect(vi.getTimerCount()).toBe(0);
    });

    it('reports a rebuild as not fully running when a restore fails', async () => {
        mocks.invoke.mockImplementation(async (command) => command === COMMANDS.PRISM.REBUILD
            ? { hot_reload_success: true }
            : [{ success: true }]);
        mocks.emit.mockImplementation((_event, data) => data.waitFor(Promise.reject(new Error('restore failed'))));
        await expect(rebuildWithOverrides()).resolves.toMatchObject({ hot_reload_success: false, core_reload_confirmed: true, runtime_restore_success: false });
        expect(vi.getTimerCount()).toBe(0);
    });

    it('does not announce a reload the core rejected', async () => {
        mocks.invoke.mockResolvedValue({ status: { hot_reload_success: false } });
        await expect(apply()).resolves.toEqual({ status: { hot_reload_success: false } });
        expect(mocks.emit).not.toHaveBeenCalled();
    });

    it('builds rules and overrides in one command and only restores accepted reloads', async () => {
        mocks.invoke.mockResolvedValue({ hot_reload_success: false });
        await expect(rebuildWithOverrides()).resolves.toMatchObject({ hot_reload_success: false });
        expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith(COMMANDS.PRISM.REBUILD, { options: null, withOverrides: true });
        expect(mocks.emit).not.toHaveBeenCalled();
    });

    it('restores runtime settings after an uncertain reload without reporting acceptance', async () => {
        mocks.invoke.mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: true });
        mocks.emit.mockImplementation((_event, data) => data.waitFor(Promise.resolve(true)));
        await expect(rebuildWithOverrides()).resolves.toMatchObject({ hot_reload_success: false, hot_reload_uncertain: true });
        expect(mocks.emit).toHaveBeenCalledWith('config-updated', expect.objectContaining({ reloaded: false, restoreRuntime: true }));
    });

    it.each([
        { status: { hot_reload_success: false }, hot_reload_uncertain: true },
        { status: { hot_reload_success: false, hot_reload_uncertain: true } },
    ])('waits for plain apply uncertainty recovery while preserving its failed result: %j', async (result) => {
        mocks.invoke.mockResolvedValue(result);
        let finish;
        mocks.emit.mockImplementation((_event, data) => data.waitFor(new Promise((resolve) => { finish = resolve; })));
        const pending = apply();
        let settled = false;
        void pending.then(() => { settled = true; });
        await vi.advanceTimersByTimeAsync(0);
        expect(settled).toBe(false);
        expect(mocks.emit).toHaveBeenCalledWith('config-updated', expect.objectContaining({ reloaded: false, restoreRuntime: true }));
        finish(true);
        await expect(pending).resolves.toEqual(result);
        expect(vi.getTimerCount()).toBe(0);
    });

    it('also restores runtime settings for an uncertain single override while preserving its failed result', async () => {
        const result = { success: false, configModified: true, reloaded: false, reloadUncertain: true };
        mocks.invoke.mockResolvedValue(result);
        await expect(overrideSetContent('script', 'content')).resolves.toEqual(result);
        expect(mocks.emit).toHaveBeenCalledWith('config-updated', expect.objectContaining({ reloaded: false, restoreRuntime: true }));
    });

    it('invalidates node diagnostics after a live single override or remote refresh', async () => {
        const result = { success: true, configModified: true };
        mocks.invoke.mockResolvedValue(result);
        await expect(overrideSetContent('script', 'function main(config) { return config; }')).resolves.toEqual(result);
        await expect(overrideRefreshRemote('script')).resolves.toEqual(result);
        expect(mocks.emit).toHaveBeenCalledTimes(2);
        expect(mocks.clearProviderCache).toHaveBeenCalledTimes(2);
    });

    it.each([
        { dryRun: true, saveOnly: false, success: true, configModified: true },
        { dryRun: false, saveOnly: true, success: true, configModified: true },
        { dryRun: false, saveOnly: false, success: false, configModified: true },
        { dryRun: false, saveOnly: false, success: true, configModified: false },
    ])('does not restore when the command did not reload: %j', async ({ dryRun, saveOnly, success, configModified }) => {
        const result = { success, configModified };
        mocks.invoke.mockResolvedValue(result);
        await expect(overrideSetContent('script', 'content', dryRun, saveOnly)).resolves.toEqual(result);
        expect(mocks.emit).not.toHaveBeenCalled();
    });

    it('reports a single override as incomplete if running settings cannot be restored', async () => {
        mocks.invoke.mockResolvedValue({ success: true, configModified: true });
        mocks.emit.mockImplementation((_event, data) => data.waitFor(Promise.resolve(false)));
        await expect(overrideSetContent('script', 'content')).resolves.toMatchObject({
            success: false, configModified: true, error: 'requireRestart',
        });
    });

    it('does not restore running settings for an override saved with the core stopped', async () => {
        const result = { success: true, configModified: true, reloaded: false };
        mocks.invoke.mockResolvedValue(result);
        await expect(overrideSetContent('script', 'content')).resolves.toEqual(result);
        expect(mocks.emit).not.toHaveBeenCalled();
    });
});
