// @ts-check
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { trayTestApi as api, trayTestCache } from './tray-mocks.js';

const { updateTrayMenu } = await import('./tray.js');
const { trayMenuCache } = await import('./cache.js');
const { appStore } = await import('./state.js');

function deferred() {
    /** @type {(value: any) => void} */
    let resolve = () => {};
    const promise = new Promise((done) => { resolve = done; });
    return { promise, resolve };
}

const flush = async () => { for (let i = 0; i < 12; i++) await Promise.resolve(); };

describe('tray session ownership', () => {
    const run = { session: 'host', instance: 2, apply: 1 };
    const routed = { kind: 'xray', native: false, caps: { control: 'LocalRpc' }, run };
    const bundled = { kind: 'mihomo', native: false, caps: { control: 'ClashMihomo' }, run: { ...run, instance: 1 } };
    beforeEach(() => {
        vi.clearAllMocks();
        trayTestCache.ttl = 5000;
        api.invoke.mockImplementation(async cmd => cmd === 'list_configs' ? [{ name: 'old.yaml' }] : null);
        api.getConfig.mockResolvedValue({ mode: 'global' });
        api.getProxies.mockResolvedValue({ proxies: { old: { type: 'selector', all: ['node'] } } });
    });
    afterEach(() => {
        appStore.set('kernelInfo', null);
        trayTestCache.ttl = 0;
        vi.useRealTimers();
    });

    it.each(['cold', 'expired', 'fresh', 'pending'])('publishes only host actions on Xray (%s)', async scenario => {
        const old = deferred();
        let pending;
        if (scenario !== 'cold') {
            appStore.set('kernelInfo', bundled);
            await updateTrayMenu(true);
            expect(trayMenuCache.proxyGroups).toHaveLength(1);
            if (scenario === 'expired') trayMenuCache.lastUpdate = 0;
            if (scenario === 'pending') {
                api.getProxies.mockReturnValueOnce(old.promise);
                pending = updateTrayMenu(true);
            }
        }
        vi.clearAllMocks();
        appStore.set('kernelInfo', routed);
        await updateTrayMenu();
        old.resolve({ proxies: {} });
        await pending;
        expect(api.getConfig).not.toHaveBeenCalled();
        expect(api.getProxies).not.toHaveBeenCalled();
        expect(api.invoke.mock.calls).toEqual([['update_tray_full_menu', { params: expect.objectContaining({
            expectedRun: run, configs: [], proxyGroups: [], currentMode: '',
        }) }]]);
        expect(trayMenuCache).toMatchObject({ lastUpdate: 0, config: null, configs: null, proxyGroups: null });
    });

    it('retires a failed read retry and refreshes on same-process reapply', async () => {
        vi.useFakeTimers();
        appStore.set('kernelInfo', bundled);
        await updateTrayMenu(true);
        appStore.set('kernelInfo', { ...bundled, run: { ...bundled.run, apply: 2 } });
        api.getProxies.mockRejectedValueOnce(new Error('replacing'));
        await expect(updateTrayMenu()).rejects.toThrow('replacing');
        appStore.set('kernelInfo', routed);
        await updateTrayMenu();
        await vi.advanceTimersByTimeAsync(1500);
        expect(api.getProxies).toHaveBeenCalledTimes(2);
        expect(api.invoke.mock.calls.filter(([cmd]) => cmd === 'update_tray_full_menu')).toHaveLength(2);
    });
});

describe('tray menu refresh ordering', () => {
    it('keeps the actual-read retry when a later call only uses an older cached result', async () => {
        vi.useFakeTimers();
        trayTestCache.ttl = 5000;
        trayMenuCache.lastUpdate = 0;
        const old = deferred();
        api.invoke.mockImplementation(async (cmd) => cmd === 'list_configs' ? [{ name: 'profile.yaml' }]
            : cmd === 'get_settings' ? { last_config: 'profile.yaml' } : null);
        api.getProxies.mockReturnValueOnce(old.promise).mockRejectedValueOnce(new Error('new read failed'));
        const first = updateTrayMenu();
        try {
            await expect(updateTrayMenu()).rejects.toThrow('new read failed');
            old.resolve({ proxies: {} });
            await first;
            await updateTrayMenu();
            expect(api.getProxies).toHaveBeenCalledTimes(2);
            await vi.advanceTimersByTimeAsync(1500);
            expect(api.getProxies).toHaveBeenCalledTimes(3);
        } finally {
            old.resolve({ proxies: {} }); await first;
            trayTestCache.ttl = 0; vi.clearAllTimers(); vi.useRealTimers();
        }
    });
    it.each([false, true])('retries a failed menu read only before a newer refresh (newer=%s)', async (newer) => {
        vi.useFakeTimers();
        api.invoke.mockImplementation(async (cmd) => cmd === 'list_configs' ? [{ name: 'current.yaml' }]
            : cmd === 'get_settings' ? { last_config: 'current.yaml' } : null);
        api.getProxies.mockRejectedValueOnce(new Error('Core configuration is changing'));
        try {
            await expect(updateTrayMenu(true)).rejects.toThrow('Core configuration is changing');
            if (newer) await updateTrayMenu(true);
            await vi.advanceTimersByTimeAsync(1500);
            expect(api.invoke.mock.calls.filter(([cmd]) => cmd === 'update_tray_full_menu')).toHaveLength(1);
            expect(api.getProxies).toHaveBeenCalledTimes(2);
        } finally { vi.useRealTimers(); }
    });

    beforeEach(() => {
        vi.clearAllMocks();
        api.getConfig.mockResolvedValue({ mode: 'rule' });
        api.getProxies.mockResolvedValue({ proxies: {} });
    });

    it('drops a queued cached menu after a forced refresh invalidates it and fails', async () => {
        trayTestCache.ttl = 5000;
        const oldWrite = deferred();
        const started = deferred();
        let held = true;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'list_configs') return [{ name: 'old.yaml' }];
            if (cmd === 'get_settings') return { last_config: 'old.yaml' };
            if (cmd === 'update_tray_full_menu' && held) {
                held = false;
                started.resolve(null);
                return oldWrite.promise;
            }
            return null;
        });
        const first = updateTrayMenu(true);
        await started.promise;
        const cached = updateTrayMenu();
        api.getProxies.mockRejectedValueOnce(new Error('refresh unavailable'));
        try {
            await expect(updateTrayMenu(true, false)).rejects.toThrow('refresh unavailable');
        } finally {
            oldWrite.resolve(null);
            await Promise.all([first, cached]);
            trayTestCache.ttl = 0;
        }
        expect(api.getProxies).toHaveBeenCalledTimes(2);
        expect(api.invoke.mock.calls.filter(([cmd]) => cmd === 'update_tray_full_menu')).toHaveLength(1);
    });

    it('ignores an older read after a newer refresh updated the menu', async () => {
        const oldSettings = deferred();
        let reads = 0;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'list_configs') return [{ name: 'old.yaml' }, { name: 'new.yaml' }];
            if (cmd === 'get_settings') return reads++ === 0 ? oldSettings.promise : { last_config: 'new.yaml' };
            return null;
        });
        const first = updateTrayMenu(true);
        await updateTrayMenu(true);
        oldSettings.resolve({ last_config: 'old.yaml' });
        await first;
        const writes = api.invoke.mock.calls.filter(([cmd]) => cmd === 'update_tray_full_menu');
        expect(writes).toHaveLength(1);
        expect(writes[0][1].params.configs.find((/** @type {any} */ c) => c.is_active)?.name).toBe('new.yaml');
        expect(trayMenuCache.configs.find((/** @type {any} */ c) => c.is_active)?.name).toBe('new.yaml');
    });

    it('waits for an already dispatched native write before dispatching the newer one', async () => {
        const oldWrite = deferred();
        const writeStarted = deferred();
        let profile = 'old.yaml';
        api.invoke.mockImplementation(async (cmd, args) => {
            if (cmd === 'list_configs') return [{ name: 'old.yaml' }, { name: 'new.yaml' }];
            if (cmd === 'get_settings') return { last_config: profile };
            if (cmd === 'update_tray_full_menu' && args.params.configs[0].is_active) {
                writeStarted.resolve(null);
                return oldWrite.promise;
            }
            return null;
        });
        const first = updateTrayMenu(true);
        await writeStarted.promise;
        profile = 'new.yaml';
        const second = updateTrayMenu(true);
        await flush();
        try {
            expect(api.invoke.mock.calls.filter(([cmd]) => cmd === 'update_tray_full_menu')).toHaveLength(1);
        } finally {
            oldWrite.resolve(null);
            await Promise.all([first, second]);
        }
        const writes = api.invoke.mock.calls.filter(([cmd]) => cmd === 'update_tray_full_menu');
        expect(writes).toHaveLength(2);
        expect(writes[1][1].params.configs[1].is_active).toBe(true);
    });

    it('uses the earlier successful snapshot when the newer refresh cannot read settings', async () => {
        appStore.set('isSysProxyEnabled', false);
        appStore.set('isTunEnabled', false);
        const settings = deferred();
        let reads = 0;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'list_configs') return [{ name: 'selected.yaml' }];
            if (cmd === 'get_settings') {
                if (reads++ === 0) return settings.promise;
                throw new Error('settings unavailable');
            }
            return null;
        });
        const first = updateTrayMenu(true);
        appStore.set('isSysProxyEnabled', true);
        appStore.set('isTunEnabled', true);
        await expect(updateTrayMenu(true)).rejects.toThrow('settings unavailable');
        settings.resolve({ last_config: 'selected.yaml' });
        await first;
        const writes = api.invoke.mock.calls.filter(([cmd]) => cmd === 'update_tray_full_menu');
        expect(writes).toHaveLength(1);
        expect(writes[0][1].params.configs[0].is_active).toBe(true);
        expect(writes[0][1].params.sysProxyEnabled).toBe(true);
        expect(writes[0][1].params.tunEnabled).toBe(true);
        appStore.set('isSysProxyEnabled', false);
        appStore.set('isTunEnabled', false);
    });

    it('keeps an older read uncached while a forced refresh is pending', async () => {
        const old = deferred();
        const fresh = deferred();
        let reads = 0;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'list_configs') return [{ name: 'old.yaml' }, { name: 'new.yaml' }];
            if (cmd === 'get_settings') return reads++ === 0 ? old.promise : fresh.promise;
            return null;
        });
        const first = updateTrayMenu();
        const forced = updateTrayMenu(true);
        old.resolve({ last_config: 'old.yaml' });
        await first;
        expect(trayMenuCache.lastUpdate).toBe(0);
        fresh.resolve({ last_config: 'new.yaml' });
        await forced;
        expect(trayMenuCache.lastUpdate).toBeGreaterThan(0);
        expect(trayMenuCache.configs.find((/** @type {any} */ c) => c.is_active)?.name).toBe('new.yaml');
    });
});
