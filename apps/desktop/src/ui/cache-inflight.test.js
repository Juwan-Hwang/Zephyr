import { describe, it, expect, vi } from 'vitest';

/** @type {Array<(value: unknown) => void>} */
const pendingProxies = [];
vi.mock('../api.js', () => ({
    getConfig: vi.fn(async () => ({})),
    getProxies: vi.fn(() => new Promise((resolve) => { pendingProxies.push(resolve); })),
    invoke: vi.fn(async () => []),
}));

const { getProxiesCached, invalidateConfigsCache } = await import('./cache.js');
const { getProxies } = await import('../api.js');

describe('cache invalidation and reads in flight', () => {
    it('keeps sharing an unrelated read in flight', async () => {
        const first = getProxiesCached();
        // A saved subscription drops the profile list, not the proxies.
        invalidateConfigsCache();
        const second = getProxiesCached();
        expect(getProxies).toHaveBeenCalledTimes(1);

        pendingProxies[0]({ proxies: { now: 'new' } });
        expect(await first).toEqual({ proxies: { now: 'new' } });
        expect(await second).toEqual({ proxies: { now: 'new' } });
    });
});

describe('core change and reads in flight', () => {
    it('does not share a config read sent to the previous core', async () => {
        const { getConfigCached, invalidateCoreCaches } = await import('./cache.js');
        const { getConfig } = await import('../api.js');
        vi.mocked(getConfig).mockClear();
        let resolveOld = (/** @type {unknown} */ _v) => {};
        vi.mocked(getConfig).mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }));
        const old = getConfigCached();
        // The core restarted.
        invalidateCoreCaches();
        const fresh = getConfigCached();
        expect(getConfig).toHaveBeenCalledTimes(2);
        resolveOld({ mode: 'old' });
        await old;
        await fresh;
        // The old core's answer does not overwrite the new one in the cache.
        expect(await getConfigCached()).toEqual(await fresh);
        expect(await getConfigCached()).not.toEqual({ mode: 'old' });
    });

    it('does not share a profile list read sent before a restart', async () => {
        const { getConfigsCached, invalidateCoreCaches } = await import('./cache.js');
        const { invoke } = await import('../api.js');
        invalidateCoreCaches();
        vi.mocked(invoke).mockClear();
        let resolveOld = (/** @type {unknown} */ _v) => {};
        vi.mocked(invoke).mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }));
        const old = getConfigsCached();
        // The core restarted (e.g. on another profile).
        invalidateCoreCaches();
        vi.mocked(invoke).mockResolvedValueOnce([{ name: 'new' }]);
        expect(await getConfigsCached()).toEqual([{ name: 'new' }]);
        expect(invoke).toHaveBeenCalledTimes(2);
        resolveOld([{ name: 'old' }]);
        await old;
        // The pre-restart list does not overwrite the fresh one in the cache.
        expect(await getConfigsCached()).toEqual([{ name: 'new' }]);
        expect(invoke).toHaveBeenCalledTimes(2);
    });

    it('reads the settings and profile list again after a restart', async () => {
        const { getSettingsCached, getConfigsCached, invalidateCoreCaches } = await import('./cache.js');
        const { invoke } = await import('../api.js');
        let stored = 'old.yaml';
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd) => (
            String(cmd).includes('settings') ? { last_config: stored } : [{ name: stored }]));
        invalidateCoreCaches();
        expect(await getSettingsCached()).toEqual({ last_config: 'old.yaml' });
        expect(await getConfigsCached()).toEqual([{ name: 'old.yaml' }]);
        // The restart kept a fallback profile: both stored answers changed.
        stored = 'config.yaml';
        invalidateCoreCaches();
        expect(await getSettingsCached()).toEqual({ last_config: 'config.yaml' });
        expect(await getConfigsCached()).toEqual([{ name: 'config.yaml' }]);
        vi.mocked(invoke).mockReset().mockImplementation(async () => []);
    });

    it('keeps the config cache across a proxy-only change', async () => {
        const { getConfigCached, invalidateProxiesCache } = await import('./cache.js');
        const { getConfig } = await import('../api.js');
        await getConfigCached();
        vi.mocked(getConfig).mockClear();
        // A latency test or a node switch changes the proxies, not /configs.
        invalidateProxiesCache();
        await getConfigCached();
        expect(getConfig).not.toHaveBeenCalled();
    });
});

describe('settings write and reads in flight', () => {
    it('does not share a config read sent before a mode switch', async () => {
        const { getConfigCached, invalidateSettingsCache, invalidateCoreCaches } = await import('./cache.js');
        const { getConfig } = await import('../api.js');
        invalidateCoreCaches();
        vi.mocked(getConfig).mockClear();
        let resolveOld = (/** @type {unknown} */ _v) => {};
        vi.mocked(getConfig).mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }));
        const old = getConfigCached();
        // The mode switch wrote settings.json and the core's mode.
        invalidateSettingsCache();
        vi.mocked(getConfig).mockResolvedValueOnce({ mode: 'direct' });
        expect(await getConfigCached()).toEqual({ mode: 'direct' });
        expect(getConfig).toHaveBeenCalledTimes(2);
        resolveOld({ mode: 'rule' });
        await old;
        // The pre-switch answer does not overwrite the fresh one in the cache.
        expect(await getConfigCached()).toEqual({ mode: 'direct' });
        expect(getConfig).toHaveBeenCalledTimes(2);
    });
});

describe('reads after a failed background refresh', () => {
    it('does not let a pre-switch answer win when the entry was dropped', async () => {
        const { getConfigCached, invalidateSettingsCache, invalidateCoreCaches } = await import('./cache.js');
        const { getConfig } = await import('../api.js');
        invalidateCoreCaches();
        const realNow = Date.now();
        const clock = vi.spyOn(Date, 'now').mockReturnValue(realNow);
        try {
            vi.mocked(getConfig).mockResolvedValueOnce({ mode: 'rule' });
            await getConfigCached();
            // Stale: served while a background refresh runs, which fails and
            // drops the entry.
            clock.mockReturnValue(realNow + 3000);
            vi.mocked(getConfig).mockRejectedValueOnce(new Error('busy'));
            await getConfigCached();
            await new Promise((resolve) => setTimeout(resolve, 0));
            let resolveOld = (/** @type {unknown} */ _v) => {};
            let resolveNew = (/** @type {unknown} */ _v) => {};
            vi.mocked(getConfig)
                .mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }))
                .mockImplementationOnce(() => new Promise((resolve) => { resolveNew = resolve; }));
            const old = getConfigCached();
            // A mode switch while that read is in flight.
            invalidateSettingsCache();
            const fresh = getConfigCached();
            resolveOld({ mode: 'rule' });
            await old;
            resolveNew({ mode: 'direct' });
            await fresh;
            vi.mocked(getConfig).mockClear();
            expect(await getConfigCached()).toEqual({ mode: 'direct' });
            expect(getConfig).not.toHaveBeenCalled();
        } finally {
            clock.mockRestore();
        }
    });
});

describe('background refresh dropped by an invalidation', () => {
    it('starts a new background refresh instead of serving the old answer until the dropped one settles', async () => {
        const { getSettingsCached, invalidateConfigCache, invalidateCoreCaches } = await import('./cache.js');
        const { invoke } = await import('../api.js');
        invalidateCoreCaches();
        const realNow = Date.now();
        const clock = vi.spyOn(Date, 'now').mockReturnValue(realNow);
        try {
            vi.mocked(invoke).mockResolvedValueOnce({ theme: 'old' });
            await getSettingsCached();
            // Stale: served while a background refresh runs.
            clock.mockReturnValue(realNow + 3000);
            let resolveDropped = (/** @type {unknown} */ _v) => {};
            vi.mocked(invoke).mockImplementationOnce(() => new Promise((resolve) => { resolveDropped = resolve; }));
            expect(await getSettingsCached()).toEqual({ theme: 'old' });
            // A write drops every read in flight, that refresh among them.
            invalidateConfigCache();
            vi.mocked(invoke).mockClear();
            vi.mocked(invoke).mockResolvedValueOnce({ theme: 'new' });
            await getSettingsCached();
            expect(invoke).toHaveBeenCalledTimes(1);
            await new Promise((resolve) => setTimeout(resolve, 0));
            resolveDropped({ theme: 'old' });
            await new Promise((resolve) => setTimeout(resolve, 0));
            clock.mockReturnValue(realNow + 3100);
            expect(await getSettingsCached()).toEqual({ theme: 'new' });
        } finally {
            clock.mockRestore();
        }
    });
});

describe('one key invalidated during its background refresh', () => {
    it('starts a new background refresh of that key', async () => {
        const { getProxiesCached, invalidateProxiesCache, invalidateCoreCaches } = await import('./cache.js');
        invalidateCoreCaches();
        const realNow = Date.now();
        const clock = vi.spyOn(Date, 'now').mockReturnValue(realNow);
        try {
            vi.mocked(getProxies).mockResolvedValueOnce({ proxies: { now: 'old' } });
            await getProxiesCached();
            clock.mockReturnValue(realNow + 3000);
            vi.mocked(getProxies).mockImplementationOnce(() => new Promise(() => {}));
            expect(await getProxiesCached()).toEqual({ proxies: { now: 'old' } });
            // A node switch drops the proxies, and the refresh running for them.
            invalidateProxiesCache();
            vi.mocked(getProxies).mockClear();
            vi.mocked(getProxies).mockResolvedValueOnce({ proxies: { now: 'new' } });
            expect(await getProxiesCached()).toEqual({ proxies: { now: 'new' } });
            // Stale again while the dropped refresh never settles: a new one runs.
            clock.mockReturnValue(realNow + 6000);
            vi.mocked(getProxies).mockResolvedValueOnce({ proxies: { now: 'newer' } });
            await getProxiesCached();
            expect(getProxies).toHaveBeenCalledTimes(2);
        } finally {
            clock.mockRestore();
        }
    });
});

describe('a reload in place and reads in flight', () => {
    it('keeps sharing a settings read in flight when only /configs changed', async () => {
        const { getSettingsCached, invalidateConfigCacheOnly, invalidateCoreCaches } = await import('./cache.js');
        const { invoke } = await import('../api.js');
        invalidateCoreCaches();
        vi.mocked(invoke).mockClear();
        /** @type {(value: unknown) => void} */
        let resolveSettings = () => {};
        vi.mocked(invoke).mockImplementationOnce(() => new Promise((resolve) => { resolveSettings = resolve; }));
        const first = getSettingsCached();
        invalidateConfigCacheOnly();
        const second = getSettingsCached();
        expect(invoke).toHaveBeenCalledTimes(1);
        resolveSettings({ theme: 'dark' });
        expect(await first).toEqual({ theme: 'dark' });
        expect(await second).toEqual({ theme: 'dark' });
    });
});
