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
