import { describe, it, expect, vi } from 'vitest';

vi.mock('../api.js', () => ({
    getConnections: vi.fn(),
    isCoreReachable: vi.fn(() => true),
    SPECIAL_PROXY_NAMES: Object.freeze(new Set(['DIRECT', 'REJECT', 'REJECT-DROP', 'COMPATIBLE', 'PASS', 'PASS-RULE'])),
}));
vi.mock('./cache.js', () => ({ getProxiesCached: vi.fn(), invalidateProxiesCache: vi.fn(), invalidateCoreCaches: vi.fn() }));

const { computeObservedGroup } = await import('./observed-group.js');

const proxies = {
    'HK 01': { type: 'Shadowsocks' },
    Manual: { type: 'Selector', now: 'HK 01', all: ['HK 01'] },
    Apple: { type: 'Selector', now: 'DirectGroup', all: ['DirectGroup', 'Manual'] },
    DirectGroup: { type: 'Selector', now: 'DIRECT', all: ['DIRECT'] },
};

describe('computeObservedGroup', () => {
    it('requires uninterrupted qualifying polls after a rejected proxy read', async () => {
        vi.useFakeTimers();
        const { getConnections } = await import('../api.js');
        const { getProxiesCached } = await import('./cache.js');
        const { appStore } = await import('./state.js');
        const { startObservedGroupWatcher, stopObservedGroupWatcher, resetObservedGroup } = await import('./observed-group.js');
        const map = { Proxy: { type: 'Selector', all: ['A'], now: 'A' } };
        vi.mocked(getConnections).mockResolvedValue({ connections: Array.from({ length: 4 }, () => ({ chains: ['A', 'Proxy'] })) });
        vi.mocked(getProxiesCached).mockReset().mockResolvedValue({ proxies: map })
            .mockResolvedValueOnce({ proxies: map }).mockRejectedValueOnce(new Error('temporary'))
            .mockResolvedValueOnce({ proxies: map }).mockRejectedValueOnce(new Error('temporary'));
        resetObservedGroup();
        startObservedGroupWatcher();
        try {
            await vi.advanceTimersByTimeAsync(10_000);
            expect(appStore.get('observedGroupName')).toBeNull();
            await vi.advanceTimersByTimeAsync(4000);
            expect(appStore.get('observedGroupName')).toBe('Proxy');
        } finally { stopObservedGroupWatcher(); resetObservedGroup(); vi.clearAllTimers(); vi.useRealTimers(); }
    });
    it('does not re-observe old flows after a selector chooses DIRECT or another node', () => {
        const connections = Array.from({ length: 6 }, () => ({ chains: ['HK 01', 'Manual'] }));
        const map = { ...proxies, JP: { type: 'Shadowsocks' }, DIRECT: { type: 'Direct' },
            Manual: { type: 'Selector', all: ['HK 01', 'JP', 'DIRECT'], now: 'HK 01' } };
        expect(computeObservedGroup(connections, map).node).toBe('HK 01');
        map.Manual.now = 'DIRECT';
        expect(computeObservedGroup(connections, map).name).toBeNull();
        map.Manual.now = 'JP';
        expect(computeObservedGroup(connections, map).name).toBeNull();
    });

    it('retains a selected provider leaf whose details are absent from /proxies', () => {
        const map = { Proxy: { type: 'Selector', all: ['provider-node'], now: 'provider-node' } };
        const connections = Array.from({ length: 4 }, () => ({ chains: ['provider-node', 'Proxy'] }));
        expect(computeObservedGroup(connections, map).node).toBe('provider-node');
    });
    it('never credits a group with connections that leave DIRECT or are rejected', () => {
        const conns = [
            ...Array.from({ length: 6 }, () => ({ chains: ['DIRECT', 'DirectGroup', 'Apple'] })),
            ...Array.from({ length: 2 }, () => ({ chains: ['REJECT', 'Apple'] })),
            ...Array.from({ length: 3 }, () => ({ chains: ['HK 01', 'Manual'] })),
        ];
        const r = computeObservedGroup(conns, proxies);
        expect(r.name).toBe('Manual');
        expect(r.freq).toBe(3);
        // Apple offers Manual too, so what it sent direct still dilutes the share.
        expect(r.total).toBe(11);
    });

    it('leaves rule-level and direct-only-group traffic out of the share', () => {
        const conns = [
            ...Array.from({ length: 5 }, () => ({ chains: ['DIRECT'] })),
            ...Array.from({ length: 4 }, () => ({ chains: ['DIRECT', 'DirectGroup'] })),
            ...Array.from({ length: 3 }, () => ({ chains: ['HK 01', 'Manual'] })),
        ];
        const r = computeObservedGroup(conns, proxies);
        expect(r.name).toBe('Manual');
        expect(r.total).toBe(3);
        expect(r.ratio).toBe(1);
    });

    it('does not let a small group look dominant when the user picked DIRECT in their own group', () => {
        const map = {
            'HK 01': { type: 'Shadowsocks' },
            'US 01': { type: 'Shadowsocks' },
            Proxy: { type: 'Selector', now: 'DIRECT', all: ['DIRECT', 'HK 01'] },
            Netflix: { type: 'Selector', now: 'US 01', all: ['US 01'] },
        };
        const conns = [
            ...Array.from({ length: 10 }, () => ({ chains: ['DIRECT', 'Proxy'] })),
            ...Array.from({ length: 3 }, () => ({ chains: ['US 01', 'Netflix'] })),
        ];
        const r = computeObservedGroup(conns, map);
        expect(r.name).toBe('Netflix');
        expect(r.total).toBe(13);
        expect(r.ratio).toBeLessThan(0.3);
    });

    it('counts direct traffic an outer selector chose through a direct-only group of any name', () => {
        const map = {
            ...proxies,
            Domestic: { type: 'Selector', now: 'DIRECT', all: ['DIRECT'] },
            Media: { type: 'Selector', now: 'Domestic', all: ['Domestic', 'Manual'] },
        };
        const conns = [
            ...Array.from({ length: 6 }, () => ({ chains: ['DIRECT', 'Domestic', 'Media'] })),
            ...Array.from({ length: 4 }, () => ({ chains: ['DIRECT', 'Domestic'] })),
            ...Array.from({ length: 3 }, () => ({ chains: ['HK 01', 'Manual'] })),
        ];
        const r = computeObservedGroup(conns, map);
        expect(r.name).toBe('Manual');
        // Media offers Manual, so its six count; Domestic alone offers only DIRECT.
        expect(r.total).toBe(9);
        expect(r.ratio).toBeLessThan(0.34);
    });

    it('also ignores custom-named direct and reject outbounds', () => {
        const map = {
            ...proxies,
            Local: { type: 'Direct' },
            Block: { type: 'Reject' },
            LocalOnly: { type: 'Selector', now: 'Local', all: ['Local', 'Block'] },
        };
        const conns = [
            ...Array.from({ length: 5 }, () => ({ chains: ['Local', 'LocalOnly'] })),
            ...Array.from({ length: 2 }, () => ({ chains: ['Block', 'LocalOnly'] })),
            ...Array.from({ length: 2 }, () => ({ chains: ['HK 01', 'Manual'] })),
        ];
        const r = computeObservedGroup(conns, map);
        expect(r.name).toBe('Manual');
        expect(r.total).toBe(2);
    });

    it('ignores reject-drop and dns outbounds by their core adapter type', () => {
        const map = {
            ...proxies,
            Drop: { type: 'RejectDrop' },
            Resolver: { type: 'Dns' },
            Sink: { type: 'Selector', now: 'Drop', all: ['Drop', 'Resolver'] },
        };
        const conns = [
            ...Array.from({ length: 4 }, () => ({ chains: ['Drop', 'Sink'] })),
            ...Array.from({ length: 4 }, () => ({ chains: ['Resolver', 'Sink'] })),
            ...Array.from({ length: 2 }, () => ({ chains: ['HK 01', 'Manual'] })),
        ];
        const r = computeObservedGroup(conns, map);
        expect(r.name).toBe('Manual');
        expect(r.total).toBe(2);
    });
});
