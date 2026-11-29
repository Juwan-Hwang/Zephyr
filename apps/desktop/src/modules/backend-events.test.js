import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const { listen, clearProviderCache, emit, runtimeDnsReady, speedTestReadyGeneration } = vi.hoisted(() => ({
    listen: vi.fn(), clearProviderCache: vi.fn(), emit: vi.fn(), runtimeDnsReady: vi.fn(), speedTestReadyGeneration: vi.fn(),
}));
vi.mock('../api.js', () => ({ listen, clearProviderCache, runtimeDnsReady, speedTestReadyGeneration, isIpcAvailable: () => true }));
vi.mock('../ui/events.js', () => ({ Bus: { emit }, Events: { DIAGNOSTICS_INVALIDATED: 'diagnostics-invalidated', CONFIG_UPDATED: 'config-updated', DNS_RECONCILE: 'dns-reconcile' } }));
vi.mock('../ui/notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('../utils/logger.js', () => ({ createLogger: () => ({ info: vi.fn(), warn: vi.fn(), error: vi.fn(), debug: vi.fn() }) }));

const flush = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };

describe('diagnostics listener registration', () => {
    beforeEach(() => { vi.resetModules(); vi.clearAllMocks(); runtimeDnsReady.mockResolvedValue(null); speedTestReadyGeneration.mockResolvedValue(null); vi.useFakeTimers(); });
    afterEach(() => { vi.clearAllTimers(); vi.useRealTimers(); });

    it.each([9, 10])('preserves only generation changes covered by received DNS events (%s)', async (after) => {
        let finishRegistration;
        let dispatch;
        speedTestReadyGeneration.mockResolvedValueOnce(7).mockResolvedValue(after);
        runtimeDnsReady.mockResolvedValue(true);
        listen.mockImplementation((event, handler) => {
            if (event !== 'diagnostics-invalidated') return Promise.resolve(async () => {});
            dispatch = handler;
            return new Promise((resolve) => { finishRegistration = () => resolve(async () => {}); });
        });
        const events = await import('./backend-events.js');
        try {
            const initialized = events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(0);
            dispatch({ payload: { selectionsPreserved: true, rulesChanged: false, previousGeneration: 7, generation: 9 } });
            clearProviderCache.mockClear();
            finishRegistration();
            await initialized;
            await vi.advanceTimersByTimeAsync(0);
            if (after === 9) expect(clearProviderCache).toHaveBeenCalledWith({ selectionsPreserved: true });
            else expect(clearProviderCache).toHaveBeenCalledWith();
        } finally { finishRegistration?.(); events.cleanupBackendEventListeners(); }
    });

    it.each([8, 9])('keeps rule attribution only across the exact diagnostic-selection interval (%s)', async (after) => {
        let finishRegistration;
        let dispatch;
        speedTestReadyGeneration.mockResolvedValueOnce(7).mockResolvedValue(after);
        runtimeDnsReady.mockResolvedValue(true);
        listen.mockImplementation((event, handler) => {
            if (event !== 'diagnostics-invalidated') return Promise.resolve(async () => {});
            dispatch = handler;
            return new Promise((resolve) => { finishRegistration = () => resolve(async () => {}); });
        });
        const events = await import('./backend-events.js');
        try {
            const initialized = events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(0);
            dispatch({ payload: { selectionsPreserved: true, rulesChanged: false, previousGeneration: 7, generation: 8 } });
            emit.mockClear();
            finishRegistration();
            await initialized;
            await vi.advanceTimersByTimeAsync(0);
            if (after === 8) {
                expect(emit).toHaveBeenCalledWith('diagnostics-invalidated', { rulesChanged: false, selectionsPreserved: true });
                expect(emit).not.toHaveBeenCalledWith('diagnostics-invalidated');
            } else {
                expect(emit).toHaveBeenCalledWith('diagnostics-invalidated');
            }
        } finally { finishRegistration?.(); events.cleanupBackendEventListeners(); }
    });

    it('stops the preserved-transition walk at the sampled generation', async () => {
        let finishRegistration;
        let dispatch;
        speedTestReadyGeneration.mockResolvedValueOnce(7).mockResolvedValue(8);
        runtimeDnsReady.mockResolvedValue(true);
        listen.mockImplementation((event, handler) => {
            if (event !== 'diagnostics-invalidated') return Promise.resolve(async () => {});
            dispatch = handler;
            return new Promise((resolve) => { finishRegistration = () => resolve(async () => {}); });
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(0);
            dispatch({ payload: { selectionsPreserved: true, previousGeneration: 7, generation: 8 } });
            dispatch({ payload: { selectionsPreserved: true, previousGeneration: 8, generation: 9 } });
            clearProviderCache.mockClear();
            finishRegistration();
            await vi.advanceTimersByTimeAsync(0);
            expect(clearProviderCache).toHaveBeenCalledExactlyOnceWith({ selectionsPreserved: true });
        } finally { finishRegistration?.(); events.cleanupBackendEventListeners(); }
    });

    it('preserves accepted selections when registration spans no native transition', async () => {
        speedTestReadyGeneration.mockResolvedValue(7);
        runtimeDnsReady.mockResolvedValue(true);
        listen.mockResolvedValue(async () => {});
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(0);
            expect(clearProviderCache).not.toHaveBeenCalled();
            expect(emit.mock.calls.some(([event]) => event === 'diagnostics-invalidated')).toBe(false);
            expect(emit).toHaveBeenCalledWith('dns-reconcile', { ready: true });
        } finally { events.cleanupBackendEventListeners(); }
    });

    it('invalidates selections after a replacement during the failed-registration gap', async () => {
        speedTestReadyGeneration.mockResolvedValue(7);
        runtimeDnsReady.mockResolvedValue(true);
        let attempts = 0;
        listen.mockImplementation(async (event) => {
            if (event === 'diagnostics-invalidated' && attempts++ === 0) throw new Error('registration unavailable');
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(0);
            speedTestReadyGeneration.mockResolvedValue(8);
            await vi.advanceTimersByTimeAsync(3000);
            expect(clearProviderCache).toHaveBeenCalledWith();
            expect(clearProviderCache).not.toHaveBeenCalledWith({ selectionsPreserved: true });
            expect(emit).toHaveBeenCalledWith('diagnostics-invalidated');
        } finally { events.cleanupBackendEventListeners(); }
    });

    it.each([true, false])('reconciles runtime DNS after registration catches up (confirmed=%s)', async (confirmed) => {
        runtimeDnsReady.mockResolvedValue(confirmed);
        listen.mockResolvedValue(async () => {});
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await flush();
            expect(emit).toHaveBeenCalledWith('dns-reconcile', { ready: confirmed });
            expect(emit.mock.calls.some(([name]) => name === 'config-updated')).toBe(false);
        } finally { events.cleanupBackendEventListeners(); }
    });

    it('does not publish an older readiness read after a new reload event', async () => {
        let finish = (/** @type {boolean} */ _ready) => {};
        let dispatch = (/** @type {any} */ _event) => {};
        runtimeDnsReady.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; })).mockResolvedValue(true);
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await flush();
            dispatch({ payload: { reloadUnconfirmed: true } });
            finish(true);
            await flush();
            expect(emit).toHaveBeenCalledWith('config-updated', { reloaded: false, restoreRuntime: true });
            expect(emit).not.toHaveBeenCalledWith('dns-reconcile', expect.anything());
        } finally { finish(true); events.cleanupBackendEventListeners(); }
    });

    it('keeps registration catch-up after a diagnostic-only event', async () => {
        let finish = (/** @type {boolean} */ _ready) => {};
        let dispatch = (/** @type {any} */ _event) => {};
        runtimeDnsReady.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; })).mockResolvedValue(true);
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await flush();
            dispatch({ payload: { rulesChanged: false } });
            finish(true);
            await flush();
            expect(emit).toHaveBeenCalledWith('dns-reconcile', { ready: true });
            expect(runtimeDnsReady).toHaveBeenCalledTimes(2);
        } finally { finish(true); events.cleanupBackendEventListeners(); }
    });

    it('re-reads a formerly ready value after a payload-less invalidation', async () => {
        let finish;
        let dispatch;
        runtimeDnsReady.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; })).mockResolvedValue(false);
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await flush();
            dispatch({ payload: null });
            finish(true);
            await flush();
            expect(runtimeDnsReady).toHaveBeenCalledTimes(2);
            expect(emit).toHaveBeenCalledWith('dns-reconcile', { ready: false });
            expect(emit).not.toHaveBeenCalledWith('dns-reconcile', { ready: true });
        } finally { finish?.(true); events.cleanupBackendEventListeners(); }
    });

    it('retries a readiness read invalidated by diagnostic cancellation', async () => {
        let finish = (/** @type {any} */ _error) => {};
        let dispatch = (/** @type {any} */ _event) => {};
        runtimeDnsReady.mockImplementationOnce(() => new Promise((_resolve, reject) => { finish = reject; })).mockResolvedValue(true);
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await flush();
            dispatch({ payload: { rulesChanged: false } });
            finish(new Error('generation changed'));
            await flush();
            expect(runtimeDnsReady).toHaveBeenCalledTimes(2);
            expect(emit).toHaveBeenCalledWith('dns-reconcile', { ready: true });
        } finally { finish(new Error('cleanup')); events.cleanupBackendEventListeners(); }
    });

    it.each([false, true])('retries a rejected catch-up unless a restoration event supersedes it: %s', async (superseded) => {
        let dispatch = (/** @type {any} */ _event) => {};
        runtimeDnsReady.mockRejectedValueOnce(new Error('generation changed')).mockResolvedValue(true);
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await flush();
            expect(runtimeDnsReady).toHaveBeenCalledOnce();
            if (superseded) dispatch({ payload: { reloadUnconfirmed: true } });
            await vi.advanceTimersByTimeAsync(250);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(superseded ? 1 : 2);
            expect(emit.mock.calls.some(([name, data]) => name === 'dns-reconcile' && data.ready === true)).toBe(!superseded);
        } finally { events.cleanupBackendEventListeners(); }
    });

    it('keeps a single slow readiness retry after the initial catch-up exhausts', async () => {
        listen.mockResolvedValue(async () => {});
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(1500);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(4);
            const cacheClears = clearProviderCache.mock.calls.length;
            runtimeDnsReady.mockResolvedValue(true);
            await vi.advanceTimersByTimeAsync(3000);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(5);
            expect(emit).toHaveBeenCalledWith('dns-reconcile', { ready: true });
            await vi.advanceTimersByTimeAsync(9000);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(5);
            expect(listen.mock.calls.filter(([name]) => name === 'diagnostics-invalidated')).toHaveLength(1);
            expect(clearProviderCache).toHaveBeenCalledTimes(cacheClears);
        } finally { events.cleanupBackendEventListeners(); }
    });

    it('keeps slow readiness recovery through an unknown result and a superseding notification', async () => {
        let dispatch;
        let finishRead;
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(4500);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(5);
            expect(emit).not.toHaveBeenCalledWith('dns-reconcile', expect.anything());
            runtimeDnsReady.mockImplementationOnce(() => new Promise((resolve) => { finishRead = resolve; }))
                .mockResolvedValue(true);
            await vi.advanceTimersByTimeAsync(3000);
            expect(finishRead).toBeTypeOf('function');
            dispatch({ payload: { rulesChanged: false } });
            finishRead(true);
            await vi.advanceTimersByTimeAsync(0);
            expect(emit).not.toHaveBeenCalledWith('dns-reconcile', expect.anything());
            await vi.advanceTimersByTimeAsync(3000);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(7);
            expect(emit.mock.calls.filter(([name]) => name === 'dns-reconcile')).toEqual([['dns-reconcile', { ready: true }]]);
            await vi.advanceTimersByTimeAsync(9000);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(7);
            expect(listen.mock.calls.filter(([name]) => name === 'diagnostics-invalidated')).toHaveLength(1);
        } finally { finishRead?.(true); events.cleanupBackendEventListeners(); }
    });

    it.each(['cleanup', 'reload'])('retires the pending readiness retry after %s', async (retiredBy) => {
        let dispatch;
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(1500);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(4);
            if (retiredBy === 'cleanup') events.cleanupBackendEventListeners();
            else dispatch({ payload: { restoreRuntime: true } });
            runtimeDnsReady.mockResolvedValue(true);
            await vi.advanceTimersByTimeAsync(9000);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(4);
            expect(emit).not.toHaveBeenCalledWith('dns-reconcile', expect.anything());
        } finally { events.cleanupBackendEventListeners(); }
    });

    it('uses another retry when a notification supersedes a successful retry reply', async () => {
        let dispatch;
        let finishRetry;
        runtimeDnsReady.mockRejectedValueOnce(new Error('busy'))
            .mockImplementationOnce(() => new Promise((resolve) => { finishRetry = resolve; }))
            .mockResolvedValue(true);
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(250);
            expect(finishRetry).toBeTypeOf('function');
            dispatch({ payload: null });
            finishRetry(true);
            await vi.advanceTimersByTimeAsync(500);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(3);
            expect(emit).toHaveBeenCalledWith('dns-reconcile', { ready: true });
        } finally { finishRetry?.(true); events.cleanupBackendEventListeners(); }
    });

    it('restores runtime DNS only for a confirmed background replacement', async () => {
        let dispatch = (/** @type {any} */ _event) => {};
        listen.mockImplementation(async (event, handler) => {
            if (event === 'diagnostics-invalidated') dispatch = handler;
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await flush();
            emit.mockClear();
            dispatch({ payload: null });
            expect(emit.mock.calls.some(([name]) => name === 'config-updated')).toBe(false);
            dispatch({ payload: { restoreRuntime: true } });
            expect(emit).toHaveBeenCalledWith('config-updated', { reloaded: true });
            dispatch({ payload: { reloadUnconfirmed: true } });
            expect(emit).toHaveBeenCalledWith('config-updated', { reloaded: false, restoreRuntime: true });
            emit.mockClear();
            dispatch({ payload: { rulesChanged: false } });
            expect(emit).toHaveBeenCalledWith('diagnostics-invalidated', { rulesChanged: false });
            expect(emit.mock.calls.some(([name]) => name === 'config-updated')).toBe(false);
            clearProviderCache.mockClear();
            emit.mockClear();
            dispatch({ payload: { selectionsPreserved: true } });
            expect(clearProviderCache).toHaveBeenCalledWith({ selectionsPreserved: true });
            expect(emit.mock.calls.some(([name]) => name === 'config-updated')).toBe(false);
            clearProviderCache.mockClear();
            dispatch({ payload: { selectionsPreserved: true, reloadUnconfirmed: true } });
            expect(clearProviderCache).toHaveBeenCalledWith();
        } finally { events.cleanupBackendEventListeners(); }
    });

    it('bounds pending callbacks and invalidates caches after a late successful first registration', async () => {
        /** @type {(value: () => Promise<void>) => void} */
        let registered = () => {};
        listen.mockImplementation(async (event) => event === 'diagnostics-invalidated'
            ? new Promise((resolve) => { registered = resolve; }) : async () => {});
        const events = await import('./backend-events.js');
        await events.initBackendEventListeners();
        await vi.advanceTimersByTimeAsync(60_000);
        await events.initBackendEventListeners();
        expect(listen.mock.calls.filter(([event]) => event === 'diagnostics-invalidated')).toHaveLength(1);
        registered(async () => {});
        await flush();
        expect(clearProviderCache).toHaveBeenCalledTimes(2);
        expect(emit).toHaveBeenCalledWith('diagnostics-invalidated');
        events.cleanupBackendEventListeners();
    });

    it('recovers while one registration is unresolved without repeating stable-ready DNS writes', async () => {
        let registered;
        let generation = 7;
        speedTestReadyGeneration.mockImplementation(async () => generation);
        runtimeDnsReady.mockResolvedValue(true);
        listen.mockImplementation(async (event) => event === 'diagnostics-invalidated'
            ? new Promise((resolve) => { registered = resolve; }) : async () => {});
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(5000);
            expect(clearProviderCache).not.toHaveBeenCalled();
            expect(emit.mock.calls.filter(([name]) => name === 'dns-reconcile')).toHaveLength(1);
            generation = 9;
            await vi.advanceTimersByTimeAsync(3000);
            expect(clearProviderCache).toHaveBeenCalledOnce();
            expect(emit.mock.calls.filter(([name]) => name === 'dns-reconcile')).toHaveLength(1);
            runtimeDnsReady.mockResolvedValue(null);
            await vi.advanceTimersByTimeAsync(3000);
            runtimeDnsReady.mockResolvedValue(true);
            await vi.advanceTimersByTimeAsync(3000);
            expect(emit.mock.calls.filter(([name]) => name === 'dns-reconcile')).toHaveLength(2);
            expect(listen.mock.calls.filter(([name]) => name === 'diagnostics-invalidated')).toHaveLength(1);
            registered(async () => {});
            await vi.advanceTimersByTimeAsync(0);
            const reads = runtimeDnsReady.mock.calls.length;
            await vi.advanceTimersByTimeAsync(9000);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(reads);
        } finally { registered?.(async () => {}); events.cleanupBackendEventListeners(); }
    });

    it('detects a transition before the fallback first poll using the registration baseline', async () => {
        speedTestReadyGeneration.mockResolvedValueOnce(7).mockResolvedValue(9);
        runtimeDnsReady.mockResolvedValue(true);
        listen.mockImplementation(async (event) => event === 'diagnostics-invalidated'
            ? new Promise(() => {}) : async () => {});
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(5000);
            expect(clearProviderCache).toHaveBeenCalledOnce();
            expect(emit).toHaveBeenCalledWith('diagnostics-invalidated');
        } finally { events.cleanupBackendEventListeners(); }
    });

    it('keeps one fallback across rejected registrations and stops it after success', async () => {
        let generation = 7;
        let rejectRegistration = true;
        speedTestReadyGeneration.mockImplementation(async () => generation);
        runtimeDnsReady.mockResolvedValue(true);
        listen.mockImplementation(async (event) => {
            if (event === 'diagnostics-invalidated' && rejectRegistration) throw new Error('bridge unavailable');
            return async () => {};
        });
        const events = await import('./backend-events.js');
        try {
            await events.initBackendEventListeners();
            await vi.advanceTimersByTimeAsync(0);
            expect(emit).toHaveBeenCalledWith('dns-reconcile', { ready: true });
            clearProviderCache.mockClear();
            emit.mockClear();
            generation = 9;
            await vi.advanceTimersByTimeAsync(6000);
            expect(listen.mock.calls.filter(([name]) => name === 'diagnostics-invalidated')).toHaveLength(3);
            expect(clearProviderCache).toHaveBeenCalledOnce();
            expect(emit).not.toHaveBeenCalledWith('dns-reconcile', expect.anything());
            rejectRegistration = false;
            await vi.advanceTimersByTimeAsync(3000);
            const reads = runtimeDnsReady.mock.calls.length;
            await vi.advanceTimersByTimeAsync(9000);
            expect(runtimeDnsReady).toHaveBeenCalledTimes(reads);
        } finally { events.cleanupBackendEventListeners(); }
    });

    it('drops an unresolved registration fallback read after cleanup', async () => {
        let finishReady;
        speedTestReadyGeneration.mockResolvedValue(7);
        runtimeDnsReady.mockImplementation(() => new Promise((resolve) => { finishReady = resolve; }));
        listen.mockImplementation(async (event) => event === 'diagnostics-invalidated'
            ? new Promise(() => {}) : async () => {});
        const events = await import('./backend-events.js');
        await events.initBackendEventListeners();
        await vi.advanceTimersByTimeAsync(5000);
        expect(finishReady).toBeTypeOf('function');
        events.cleanupBackendEventListeners();
        const reads = speedTestReadyGeneration.mock.calls.length;
        finishReady(true);
        await vi.advanceTimersByTimeAsync(9000);
        expect(speedTestReadyGeneration).toHaveBeenCalledTimes(reads);
        expect(emit).not.toHaveBeenCalled();
    });

    it('removes a registration that completes after cleanup instead of installing it', async () => {
        /** @type {(value: () => Promise<void>) => void} */
        let registered = () => {};
        const unlisten = vi.fn(async () => {});
        listen.mockImplementation(async (event) => event === 'diagnostics-invalidated'
            ? new Promise((resolve) => { registered = resolve; }) : async () => {});
        const events = await import('./backend-events.js');
        await events.initBackendEventListeners();
        events.cleanupBackendEventListeners();
        registered(unlisten);
        await flush();
        expect(unlisten).toHaveBeenCalledOnce();
        expect(clearProviderCache).not.toHaveBeenCalled();
        expect(emit).not.toHaveBeenCalled();
    });
});
