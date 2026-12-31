import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import {
    ApiError,
    stripSpeedTestGroup,
    SPEED_TEST_GROUP,
    setBaseUrl,
    setSecret,
    isCoreReachable,
    setCoreReachable,
    getProxies,
    getProxiesMerged,
    clearProviderCache,
    SPECIAL_PROXY_NAMES,
    switchProxy,
    getConfig,
    closeAllConnections,
    getConnections,
    closeConnection,
    abortLatencyTests,
    resetLatencyTestController,
    testProxy,
    enableAutoStart,
    disableAutoStart,
    isAutoStartEnabled,
    openConfigFolder,
    restartCore,
    readCoreLog,
    invoke,
    listen,
    openUrl,
    getCurrentWindow,
} from './api.js';

// ═══════════════════════════════════════════════════════════════════════════════
//  ApiError
// ═══════════════════════════════════════════════════════════════════════════════


/**
 * Stubs fetch so each request waits until the test answers it.
 * @returns {Array<{ body: string, answer: (v: any) => void }>} the requests, in the order sent
 */
function holdFetches() {
    /** @type {Array<{ body: string, answer: (v: any) => void }>} */
    const sent = [];
    vi.stubGlobal('fetch', vi.fn((url, init) => new Promise((resolve) => {
        sent.push({ body: `${url} ${init.body}`, answer: resolve });
    })));
    return sent;
}

describe('ApiError', () => {
    it('is an Error instance', () => {
        const err = new ApiError('test');
        expect(err).toBeInstanceOf(Error);
        expect(err).toBeInstanceOf(ApiError);
    });

    it('has name ApiError', () => {
        expect(new ApiError('test').name).toBe('ApiError');
    });

    it('stores message', () => {
        expect(new ApiError('something failed').message).toBe('something failed');
    });

    it('defaults status/endpoint/cause to null', () => {
        const err = new ApiError('test');
        expect(err.status).toBeNull();
        expect(err.endpoint).toBeNull();
        expect(err.cause).toBeNull();
    });

    it('accepts status', () => {
        expect(new ApiError('test', { status: 404 }).status).toBe(404);
    });

    it('accepts endpoint', () => {
        expect(new ApiError('test', { endpoint: '/proxies' }).endpoint).toBe('/proxies');
    });

    it('accepts cause', () => {
        const cause = new Error('original');
        expect(new ApiError('test', { cause }).cause).toBe(cause);
    });

    it('accepts all options', () => {
        const cause = new TypeError('network');
        const err = new ApiError('HTTP 500: Internal Server Error', {
            status: 500,
            endpoint: '/configs',
            cause,
        });
        expect(err.message).toBe('HTTP 500: Internal Server Error');
        expect(err.status).toBe(500);
        expect(err.endpoint).toBe('/configs');
        expect(err.cause).toBe(cause);
    });

    it('ignores extra properties in options', () => {
        // @ts-expect-error -- intentionally passing unknown property to test it is ignored
        const err = new ApiError('test', { status: 200, extra: 'ignored' });
        expect(err.status).toBe(200);
        expect(err).not.toHaveProperty('extra');
    });

    it('defaults to empty options object when omitted', () => {
        const err = new ApiError('no opts');
        expect(err.status).toBeNull();
        expect(err.endpoint).toBeNull();
        expect(err.cause).toBeNull();
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  setBaseUrl
// ═══════════════════════════════════════════════════════════════════════════════

describe('setBaseUrl', () => {
    it('changes the base URL without error', () => {
        expect(() => setBaseUrl('http://localhost:8080')).not.toThrow();
    });

    it('accepts various URL formats', () => {
        expect(() => setBaseUrl('http://127.0.0.1:9090')).not.toThrow();
        expect(() => setBaseUrl('https://example.com:8080')).not.toThrow();
        expect(() => setBaseUrl('http://192.168.1.1:7890')).not.toThrow();
    });

    it('is a function', () => {
        expect(typeof setBaseUrl).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  setSecret
// ═══════════════════════════════════════════════════════════════════════════════

describe('setSecret', () => {
    it('sets secret without error', () => {
        expect(() => setSecret('my-secret')).not.toThrow();
    });

    it('handles empty string', () => {
        expect(() => setSecret('')).not.toThrow();
    });

    it('handles falsy values', () => {
        expect(() => setSecret(/** @type {any} */ (null))).not.toThrow();
        expect(() => setSecret(/** @type {any} */ (undefined))).not.toThrow();
    });

    it('is a function', () => {
        expect(typeof setSecret).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  isCoreReachable / setCoreReachable
// ═══════════════════════════════════════════════════════════════════════════════

describe('isCoreReachable', () => {
    afterEach(() => {
        setCoreReachable(true);
    });

    it('returns true by default', () => {
        expect(isCoreReachable()).toBe(true);
    });

    it('returns false after setCoreReachable(false)', () => {
        setCoreReachable(false);
        expect(isCoreReachable()).toBe(false);
    });

    it('returns true after setCoreReachable(true)', () => {
        setCoreReachable(false);
        setCoreReachable(true);
        expect(isCoreReachable()).toBe(true);
    });

    it('is a function', () => {
        expect(typeof isCoreReachable).toBe('function');
    });
});

describe('setCoreReachable', () => {
    afterEach(() => {
        setCoreReachable(true);
    });

    it('does not throw', () => {
        expect(() => setCoreReachable(true)).not.toThrow();
        expect(() => setCoreReachable(false)).not.toThrow();
    });

    it('is a function', () => {
        expect(typeof setCoreReachable).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  API functions — existence & type checks
// ═══════════════════════════════════════════════════════════════════════════════

describe('API exports', () => {
    it('exports getProxies as async function', () => {
        expect(typeof getProxies).toBe('function');
    });

    it('exports switchProxy as async function', () => {
        expect(typeof switchProxy).toBe('function');
    });

    it('exports getConfig as async function', () => {
        expect(typeof getConfig).toBe('function');
    });

    it('keeps config patches behind host authorization', async () => {
        expect(await import('./api.js')).not.toHaveProperty('patchConfig');
        expect(await import('./kernel-client.js')).not.toHaveProperty('patchConfig');
    });

    it('keeps file reloads behind host preflight', async () => {
        expect(await import('./api.js')).not.toHaveProperty('reloadConfig');
        expect(await import('./kernel-client.js')).not.toHaveProperty('reloadConfig');
    });

    it('exports closeAllConnections as async function', () => {
        expect(typeof closeAllConnections).toBe('function');
    });

    it('exports getConnections as async function', () => {
        expect(typeof getConnections).toBe('function');
    });

    it('exports closeConnection as async function', () => {
        expect(typeof closeConnection).toBe('function');
    });

    it('exports abortLatencyTests as function', () => {
        expect(typeof abortLatencyTests).toBe('function');
    });

    it('exports testProxy as async function', () => {
        expect(typeof testProxy).toBe('function');
    });

    it('exports enableAutoStart as async function', () => {
        expect(typeof enableAutoStart).toBe('function');
    });

    it('exports disableAutoStart as async function', () => {
        expect(typeof disableAutoStart).toBe('function');
    });

    it('exports isAutoStartEnabled as async function', () => {
        expect(typeof isAutoStartEnabled).toBe('function');
    });

    it('exports openConfigFolder as async function', () => {
        expect(typeof openConfigFolder).toBe('function');
    });

    it('exports restartCore as async function', () => {
        expect(typeof restartCore).toBe('function');
    });

    it('exports readCoreLog as async function', () => {
        expect(typeof readCoreLog).toBe('function');
    });

    it('exports invoke as function', () => {
        expect(typeof invoke).toBe('function');
    });

    it('exports listen as async function', () => {
        expect(typeof listen).toBe('function');
    });

    it('exports openUrl as async function', () => {
        expect(typeof openUrl).toBe('function');
    });

    it('exports getCurrentWindow as function', () => {
        expect(typeof getCurrentWindow).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  API functions — behavior via mocked fetch
// ═══════════════════════════════════════════════════════════════════════════════

describe('getProxies', () => {
    it('retries a failed HTTP snapshot when desktop readiness was lost', async () => {
        let reads = 0;
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: vi.fn(async () => {
            if (++reads === 2) throw new Error('reload active');
            return 7;
        }), transformCallback: vi.fn() });
        const request = vi.fn().mockResolvedValueOnce(new Response('', { status: 503 }))
            .mockResolvedValue(new Response('{"proxies":{}}'));
        vi.stubGlobal('fetch', request);
        vi.resetModules();
        try {
            const api = await import('./api.js');
            await expect(api.getProxies()).resolves.toEqual({ proxies: {} });
            expect(request).toHaveBeenCalledTimes(2);
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });
    it('rejects a snapshot while native readiness remains in transition', async () => {
        const invokeSpy = vi.fn(async () => { throw new Error('Core configuration is changing'); });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        const request = vi.fn(async () => new Response('{"proxies":{"Proxy":{"now":"old"}}}'));
        vi.stubGlobal('fetch', request);
        vi.resetModules();
        try {
            const api = await import('./api.js');
            api._proxyReadSettle.budgetMs = 300;
            api._proxyReadSettle.stepMs = 50;
            await expect(api.getProxies()).rejects.toMatchObject({ name: 'ProxyConfigurationPending' });
            expect(request).not.toHaveBeenCalled();
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it('waits for a transition to settle instead of failing the read', async () => {
        let reads = 0;
        // Readiness is refused for the first few checks (a reload running),
        // then settles on one generation.
        const invokeSpy = vi.fn(async (command) => {
            if (command === 'speed_test_group_owned') return false;
            reads += 1;
            if (reads <= 4) throw new Error('Core configuration is changing');
            return 9;
        });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        const request = vi.fn(async () => new Response('{"proxies":{}}'));
        vi.stubGlobal('fetch', request);
        vi.resetModules();
        try {
            const api = await import('./api.js');
            api._proxyReadSettle.budgetMs = 2000;
            api._proxyReadSettle.stepMs = 20;
            await expect(api.getProxies()).resolves.toEqual({ proxies: {} });
            expect(request).toHaveBeenCalledTimes(1);
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it.each([true, false])('retries after an unconfirmed native readiness read (before=%s)', async (before) => {
        let reads = 0;
        const invokeSpy = vi.fn(async (command) => {
            if (command === 'speed_test_group_owned') return false;
            reads += 1;
            if (reads === (before ? 1 : 2)) throw new Error('IPC unavailable');
            return 7;
        });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        const request = vi.fn(async () => ({ ok: true, json: async () => ({ proxies: {
            Proxy: { now: 'node' },
            'ZEPHYR-SPEED-TEST': { type: 'Selector', all: ['node'] },
        } }) }));
        vi.stubGlobal('fetch', request);
        vi.resetModules();
        try {
            const api = await import('./api.js');
            expect(await api.getProxies()).toEqual({ proxies: {
                Proxy: { now: 'node' }, 'ZEPHYR-SPEED-TEST': { type: 'Selector', all: ['node'] },
            } });
            expect(request).toHaveBeenCalledTimes(before ? 1 : 2);
            expect(invokeSpy.mock.calls.some(([command]) => command === 'speed_test_ready_generation')).toBe(true);
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });
    it.each([false, true])('retries a failed read only across a reload (changed=%s)', async (changed) => {
        const api = await import('./api.js');
        const request = vi.fn().mockImplementationOnce(async () => {
            if (changed) api.clearProviderCache();
            return new Response('busy', { status: 503 });
        }).mockResolvedValue(new Response('{"proxies":{}}'));
        vi.stubGlobal('fetch', request);
        try {
            if (changed) await expect(api.getProxies()).resolves.toEqual({ proxies: {} });
            else await expect(api.getProxies()).rejects.toMatchObject({ status: 503 });
            expect(request).toHaveBeenCalledTimes(changed ? 2 : 1);
        } finally { vi.unstubAllGlobals(); }
    });
    it('retries a native generation change when the reserved group is absent', async () => {
        let nativeGeneration = 1;
        let reads = 0;
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: vi.fn(async () => nativeGeneration),
            transformCallback: vi.fn(),
        });
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => {
            reads += 1;
            if (reads === 1) nativeGeneration += 1;
            return { proxies: { Proxy: { now: reads === 1 ? 'old' : 'current' } } };
        } })));
        vi.resetModules();
        try {
            const api = await import('./api.js');
            expect(await api.getProxies()).toEqual({ proxies: { Proxy: { now: 'current' } } });
            expect(reads).toBe(2);
        } finally {
            vi.unstubAllGlobals();
            vi.resetModules();
        }
    });
    it('retries a response invalidated by a configuration reload', async () => {
        let reads = 0;
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => {
            reads += 1;
            if (reads === 1) clearProviderCache();
            return { proxies: { Proxy: { now: reads === 1 ? 'old' : 'current' } } };
        } })));
        try {
            expect(await getProxies()).toEqual({ proxies: { Proxy: { now: 'current' } } });
            expect(reads).toBe(2);
        } finally {
            resetLatencyTestController();
            vi.unstubAllGlobals();
        }
    });
    it('returns parsed JSON on success', async () => {
        const mockData = { proxies: { 'GLOBAL': { name: 'GLOBAL', type: 'Selector' } } };
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: true,
            json: () => Promise.resolve(mockData),
        }));

        const result = await getProxies();
        expect(result).toEqual(mockData);
        vi.unstubAllGlobals();
    });

    it('throws ApiError on non-ok response', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: false,
            status: 503,
            statusText: 'Service Unavailable',
        }));

        await expect(getProxies()).rejects.toThrow('HTTP 503');
        vi.unstubAllGlobals();
    });
});

describe('switchProxy', () => {
    // Cleanup runs even when an assertion fails, so a stubbed Tauri bridge or
    // fetch never leaks into later tests.
    afterEach(() => {
        vi.unstubAllGlobals();
        vi.resetModules();
    });

    it('never falls back to a direct HTTP PUT for GLOBAL switches', async () => {
        // Without IPC the GLOBAL path fails closed. Re-import api.js after
        // stubbing, since the bridge is captured at module load.
        const fetchSpy = vi.fn();
        vi.stubGlobal('fetch', fetchSpy);
        vi.stubGlobal('__TAURI_INTERNALS__', undefined);
        vi.resetModules();
        const api = await import('./api.js');

        const result = await api.switchProxy('GLOBAL', 'Auto');
        expect(result).toBe(false);
        expect(fetchSpy).not.toHaveBeenCalled();
    });

    it('invokes switch_global_node when IPC is available', async () => {
        // Provide IPC before importing api.js (the bridge is captured at module
        // load), then verify the command name and arguments.
        const invokeSpy = vi.fn(async (command) => command === 'speed_test_ready_generation' ? 7 : undefined);
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: invokeSpy,
            transformCallback: vi.fn(),
        });
        vi.resetModules();
        const api = await import('./api.js');
        await attachForSelection(api);

        const result = await api.switchProxy('GLOBAL', 'Auto');
        expect(result).toBe(true);
        expect(invokeSpy).toHaveBeenCalledWith('switch_global_node', { run, name: 'Auto' });

        // A user-defined group named "Global" uses the ordinary native lock.
        const fetchSpy = vi.fn().mockResolvedValue({ ok: true });
        vi.stubGlobal('fetch', fetchSpy);
        const otherResult = await api.switchProxy('Global', 'Node1');
        expect(otherResult).toBe(true);
        expect(fetchSpy).not.toHaveBeenCalled();
        expect(invokeSpy).toHaveBeenCalledWith('switch_proxy_node', { run, group: 'Global', name: 'Node1', generation: 7 });
        expect(invokeSpy).toHaveBeenCalledTimes(3);

    });

    it('readAutoStartEnabled throws when the state cannot be read, unlike isAutoStartEnabled', async () => {
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: vi.fn().mockRejectedValue(new Error('registry unavailable')),
            transformCallback: vi.fn(),
        });
        vi.resetModules();
        const api = await import('./api.js');
        await expect(api.readAutoStartEnabled()).rejects.toThrow('registry unavailable');
        await expect(api.isAutoStartEnabled()).resolves.toBe(false);
    });

    it('disableAutoStart sends the disable without reading the state first', async () => {
        // A read first would let a slow check hold this disable back behind
        // an enable clicked after it.
        const invokeSpy = vi.fn(() => Promise.resolve(null));
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.resetModules();
        const api = await import('./api.js');
        await expect(api.disableAutoStart()).resolves.toBe(true);
        expect(invokeSpy.mock.calls.map(([cmd]) => cmd)).toEqual(['autostart_disable']);
    });

    it('disableAutoStart surfaces a not-found error from the disable', async () => {
        // e.g. schtasks.exe could not be started: the task may still be there.
        const invokeSpy = vi.fn((cmd) => (cmd === 'autostart_disable'
            ? Promise.reject(new Error('program not found (os error 2)'))
            : Promise.resolve(true)));
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.resetModules();
        const api = await import('./api.js');
        await expect(api.disableAutoStart()).rejects.toThrow('os error 2');
    });

    it('sends autostart changes in call order, each after the previous one settles', async () => {
        // The backend runs each as its own blocking job; two in flight could
        // take the registration lock in either order.
        /** @type {Array<() => void>} */
        const pending = [];
        const invokeSpy = vi.fn(() => new Promise((resolve, reject) => {
            pending.push(() => (invokeSpy.mock.calls.length === 1 ? reject(new Error('busy')) : resolve(null)));
        }));
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.resetModules();
        const api = await import('./api.js');
        const off = api.disableAutoStart();
        const on = api.enableAutoStart();
        await Promise.resolve();
        await Promise.resolve();
        expect(invokeSpy.mock.calls.map(([cmd]) => cmd)).toEqual(['autostart_disable']);
        pending[0]?.();
        await expect(off).rejects.toThrow('busy');
        await vi.waitFor(() => expect(pending).toHaveLength(2));
        expect(invokeSpy.mock.calls.map(([cmd]) => cmd)).toEqual(['autostart_disable', 'autostart_enable']);
        pending[1]?.();
        await expect(on).resolves.toBe(true);
    });

    it('reports a rejected backend GLOBAL switch as false', async () => {
        // The backend rejects with a plain Error carrying the real reason (e.g.
        // "Subscription update in progress", "GLOBAL proxy group no longer
        // contains node '<name>'"). `switchProxy` is boolean-returning, so the
        // contract callers rely on is `false` plus no HTTP fallback.
        const invokeSpy = vi.fn().mockRejectedValue(new Error('GLOBAL proxy group no longer contains node \'Auto\''));
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: invokeSpy,
            transformCallback: vi.fn(),
        });
        vi.resetModules();
        const api = await import('./api.js');
        await attachForSelection(api);

        const fetchSpy = vi.fn();
        vi.stubGlobal('fetch', fetchSpy);

        const result = await api.switchProxy('GLOBAL', 'Auto');
        expect(result).toBe(false);
        expect(invokeSpy).toHaveBeenCalledWith('switch_global_node', { run, name: 'Auto' });
        // Never retried as a direct PUT: that would bypass the restore lock.
        expect(fetchSpy).not.toHaveBeenCalled();

    });

    it.each([false, true])('keeps native ordinary switch uncertainty explicit (unconfirmed=%s)', async (unconfirmed) => {
        const reason = unconfirmed ? 'Proxy switch outcome is unconfirmed: timed out' : 'Group has no such node';
        const invokeSpy = vi.fn(async (command) => {
            if (command === 'speed_test_ready_generation') return 7;
            throw new Error(reason);
        });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.stubGlobal('fetch', vi.fn());
        vi.resetModules();
        try {
            const api = await import('./api.js');
            await attachForSelection(api);
            expect(await api.switchProxyResult('Proxy', 'node')).toMatchObject({ ok: false, maybeApplied: unconfirmed });
            expect(invokeSpy).toHaveBeenCalledWith('switch_proxy_node', { run, group: 'Proxy', name: 'node', generation: 7 });
            expect(fetch).not.toHaveBeenCalled();
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it('preserves ordinary native HTTP refusal as ApiError', async () => {
        const bridge = vi.fn(async (command) => {
            if (command === 'speed_test_ready_generation') return 7;
            throw new Error('Core rejected proxy switch with HTTP 400 Bad Request');
        });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: bridge, transformCallback: vi.fn() });
        vi.resetModules();
        try {
            const api = await import('./api.js');
            await attachForSelection(api);
            await expect(api.switchProxy('Proxy', 'node')).rejects.toMatchObject({ name: 'ApiError', status: 400 });
            expect(bridge).toHaveBeenCalledWith('switch_proxy_node', { run, group: 'Proxy', name: 'node', generation: 7 });
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it('returns true on success', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: true,
        }));

        const result = await switchProxy('Proxy', 'Auto');
        expect(result).toBe(true);
        vi.unstubAllGlobals();
    });

    it('throws ApiError on failure', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: false,
            status: 404,
            statusText: 'Not Found',
        }));

        await expect(switchProxy('Proxy', 'Bad')).rejects.toThrow();
        vi.unstubAllGlobals();
    });

    it('skips only when the queued group read already selects the requested node', async () => {
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async (_url, init) => init.method === 'PUT'
            ? { ok: true }
            : { ok: true, json: async () => ({ proxies: { Proxy: { now: 'node-a.example' } } }) }));
        const first = await api.switchProxyResult('Proxy', 'node-a.example');
        const beforeSend = vi.fn();
        const result = await api.switchProxyResult('Proxy', 'node-a.example', { skipIfCurrent: true, beforeSend });
        expect(result).toMatchObject({ ok: true, unchanged: true });
        expect(beforeSend).not.toHaveBeenCalled();
        expect(vi.mocked(fetch).mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(1);
        expect(api.isLatestSwitch('Proxy', first.seq)).toBe(true);
    });

    it('sends the requested selection when the queued group read reports another node', async () => {
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async (_url, init) => init.method === 'PUT'
            ? { ok: true }
            : { ok: true, json: async () => ({ proxies: { Proxy: { now: 'node-b.example' } } }) }));
        const beforeSend = vi.fn();
        const result = await api.switchProxyResult('Proxy', 'node-a.example', { skipIfCurrent: true, beforeSend });
        expect(result.ok).toBe(true);
        expect(beforeSend).toHaveBeenCalledOnce();
        expect(result.unchanged).not.toBe(true);
        expect(vi.mocked(fetch).mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(1);
    });

    it('still sends a switch if the optional current-selection read fails', async () => {
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async (_url, init) => {
            if (init.method === 'PUT') return { ok: true };
            throw new Error('temporary read failure');
        }));
        await expect(api.switchProxyResult('Proxy', 'node-a.example', { skipIfCurrent: true })).resolves.toMatchObject({ ok: true });
        expect(vi.mocked(fetch).mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(1);
    });

    it('counts a switch as started and in flight until it is answered', async () => {
        const api = await import('./api.js');
        /** @type {(v: any) => void} */
        let answer = () => {};
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answer = resolve; })));
        const mark = api.proxySwitchMark();
        expect(api.proxySwitchedSince(mark)).toBe(false);
        const pending = api.switchProxyResult('Proxy', 'node-a.example');
        expect(api.proxySwitchedSince(mark)).toBe(true);
        await vi.waitFor(() => expect(fetch).toHaveBeenCalledTimes(1));
        answer({ ok: true });
        expect(await pending).toMatchObject({ ok: true, reason: null });
        // Answered: only the newer start counts now.
        expect(api.proxySwitchedSince(mark)).toBe(true);
        expect(api.proxySwitchedSince(api.proxySwitchMark())).toBe(false);
        // Not when it was the caller's own (answered) switch.
        expect(api.proxySwitchedSince(mark, 1)).toBe(false);
        vi.unstubAllGlobals();
    });

    it('a refused switch does not count when only landed ones matter', async () => {
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: false, status: 400, text: async () => 'no' })));
        const mark = api.proxySwitchMark();
        expect((await api.switchProxyResult('Proxy', 'gone.example')).ok).toBe(false);
        expect(api.proxySwitchedSince(mark)).toBe(true);
        expect(api.proxySwitchedSince(mark, 0, { landedOnly: true })).toBe(false);
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true })));
        expect((await api.switchProxyResult('Proxy', 'node.example')).ok).toBe(true);
        expect(api.proxySwitchedSince(mark, 0, { landedOnly: true })).toBe(true);
        vi.unstubAllGlobals();
    });

    it('reports a direct switch that timed out as possibly applied, not as an error', async () => {
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async () => { throw new DOMException('Aborted', 'AbortError'); }));
        const result = await api.switchProxyResult('Proxy', 'node.example');
        expect(result.ok).toBe(false);
        expect(result.maybeApplied).toBe(true);
        expect(result.error).toBeUndefined();
        // A connection that failed outright still rejects: nothing went out.
        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('Failed to fetch'); }));
        await expect(api.switchProxyResult('Proxy', 'node.example')).rejects.toBeTruthy();
        vi.unstubAllGlobals();
    });

    it('counts a sent switch that got no answer as possibly landed', async () => {
        const api = await import('./api.js');
        // The core may have applied it before the connection dropped.
        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('network down'); }));
        const mark = api.proxySwitchMark();
        await expect(api.switchProxyResult('Proxy', 'node.example')).rejects.toBeTruthy();
        expect(api.proxySwitchedSince(mark, 0, { landedOnly: true })).toBe(true);
        // One whose prepare threw never went out: it changed nothing.
        const mark2 = api.proxySwitchMark();
        await expect(api.switchProxyResult('Proxy', 'node.example', {
            prepare: async () => { throw new Error('no profile'); },
        })).rejects.toBeTruthy();
        expect(api.proxySwitchedSince(mark2, 0, { landedOnly: true })).toBe(false);
        vi.unstubAllGlobals();
    });

    it('sends switches of one group in the order they were made', async () => {
        const api = await import('./api.js');
        const sent = holdFetches();
        const first = api.switchProxyResult('Proxy', 'node-a.example');
        const second = api.switchProxyResult('Proxy', 'node-b.example');
        const other = api.switchProxyResult('Other', 'node-c.example');
        await vi.waitFor(() => expect(sent).toHaveLength(2));
        // The second switch of Proxy waits for the first; Other does not.
        expect(sent.map((s) => s.body)).toEqual([
            expect.stringContaining('/proxies/Proxy {"name":"node-a.example"}'),
            expect.stringContaining('/proxies/Other {"name":"node-c.example"}'),
        ]);
        sent[0].answer({ ok: false, status: 500, statusText: 'Error', text: async () => '' });
        await vi.waitFor(() => expect(sent).toHaveLength(3));
        expect(sent[2].body).toContain('/proxies/Proxy {"name":"node-b.example"}');
        sent[1].answer({ ok: true });
        sent[2].answer({ ok: true });
        expect((await first).ok).toBe(false);
        expect((await second).ok).toBe(true);
        expect((await other).ok).toBe(true);
    });

    const run = { session: 'local', instance: 2, apply: 1 };
    const session = {
        info: { kind: 'mihomo', native: false, runtimeUnconfirmed: false, run,
            caps: { kind: 'mihomo', control: 'ClashMihomo' }, evidence: { level: 'applied' } },
        facts: {}, activeConfig: 'b.yaml', controller: { port: 9091, secret: 's' },
    };

    async function attachForSelection(api) {
        const bridge = globalThis.__TAURI_INTERNALS__.invoke;
        bridge.mockResolvedValueOnce(session);
        await api.refreshKernelSession();
        bridge.mockClear();
    }

    it('rejects desktop selection before an authorized session has been published', async () => {
        const invoke = vi.fn();
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const api = await import('./api.js');
        for (const group of ['Proxy', 'GLOBAL']) {
            await expect(api.switchProxyResult(group, 'node')).resolves.toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
        }
        expect(invoke).not.toHaveBeenCalled();
    });

    it.each([true, false])('rechecks a failed start before releasing writes (survived=%s)', async (survived) => {
        const invoke = vi.fn();
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const api = await import('./api.js');
        await attachForSelection(api);
        const stopped = {
            info: { ...session.info, run: null, evidence: { level: 'stopped' } },
            facts: {}, controller: null,
        };
        let reply;
        invoke.mockRejectedValueOnce(new Error('start failed'))
            .mockImplementationOnce(() => new Promise(resolve => { reply = resolve; }));
        const pending = api.restartCore('c.yaml');
        await vi.waitFor(() => expect(reply).toBeTypeOf('function'));
        expect(invoke.mock.calls.map(([cmd]) => cmd)).toEqual(['start_core', 'get_kernel_session']);
        expect(api.bundledWriteRun()).toBeNull();
        reply(survived ? session : stopped);
        await expect(pending).rejects.toThrow('start failed');
        expect(api.bundledWriteRun()).toEqual(survived ? run : null);
        expect(api.currentKernelSession()?.activeConfig).toBe(survived ? 'b.yaml' : null);
    });

    it('leaves a newer receipt read in charge when an older start fails late', async () => {
        const invoke = vi.fn();
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const api = await import('./api.js');
        await attachForSelection(api);
        let rejectOld, finish;
        const next = { ...run, instance: 3 };
        invoke.mockImplementationOnce(() => new Promise((_, reject) => { rejectOld = reject; }))
            .mockResolvedValueOnce({ run: next })
            .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
        const old = api.restartCore('a.yaml');
        const recent = api.restartCore('c.yaml');
        await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
        rejectOld(new Error('superseded'));
        await expect(old).rejects.toThrow('superseded');
        finish({ ...session, activeConfig: 'c.yaml', info: { ...session.info, run: next } });
        await expect(recent).resolves.toMatchObject({ active_config: 'c.yaml' });
        expect(api.bundledWriteRun()).toEqual(next);
        expect(invoke).toHaveBeenCalledTimes(3);
    });

    it('drops a switch still waiting when the core restarts', async () => {
        let finishSwitch = () => {};
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: vi.fn(async (command) => command === 'switch_proxy_node'
                ? new Promise((resolve) => { finishSwitch = () => resolve(undefined); })
                : command === 'speed_test_ready_generation' ? 7 : command === 'get_kernel_session' ? session : { run }),
            transformCallback: vi.fn(),
        });
        vi.resetModules();
        const api = await import('./api.js');
        await attachForSelection(api);
        const bridge = globalThis.__TAURI_INTERNALS__.invoke;
        const first = api.switchProxyResult('Proxy', 'node-a.example');
        const waiting = api.switchProxyResult('Proxy', 'node-b.example');
        await vi.waitFor(() => expect(bridge).toHaveBeenCalledWith('switch_proxy_node', { run, group: 'Proxy', name: 'node-a.example', generation: 7 }));
        await api.restartCore('b.yaml');
        finishSwitch();
        expect(await first).toMatchObject({ ok: false, maybeApplied: true, reason: api.SWITCH_BUSY });
        expect(await waiting).toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
        expect(bridge.mock.calls.filter(([command]) => command === 'switch_proxy_node')).toHaveLength(1);
        vi.unstubAllGlobals();
    });

    it('drops a switch whose turn comes while the core restarts', async () => {
        /** @type {(v: any) => void} */
        let finishStart = () => {};
        let finishSwitch = () => {};
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: vi.fn((command) => command === 'speed_test_ready_generation' ? Promise.resolve(7) : new Promise((resolve) => {
                if (command === 'switch_proxy_node') finishSwitch = () => resolve(undefined);
                else if (command === 'get_kernel_session') resolve(session);
                else finishStart = resolve;
            })),
            transformCallback: vi.fn(),
        });
        vi.resetModules();
        const api = await import('./api.js');
        await attachForSelection(api);
        const bridge = globalThis.__TAURI_INTERNALS__.invoke;
        const first = api.switchProxyResult('Proxy', 'node-a.example');
        const waiting = api.switchProxyResult('Proxy', 'node-b.example');
        await vi.waitFor(() => expect(bridge).toHaveBeenCalledWith('switch_proxy_node', { run, group: 'Proxy', name: 'node-a.example', generation: 7 }));
        const restart = api.restartCore('b.yaml');
        // Its turn comes before the restart has finished.
        finishSwitch();
        expect(await first).toMatchObject({ ok: false, maybeApplied: true, reason: api.SWITCH_BUSY });
        expect(await waiting).toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
        expect(bridge.mock.calls.filter(([command]) => command === 'switch_proxy_node')).toHaveLength(1);
        finishStart({ run });
        await restart;
        vi.unstubAllGlobals();
    });

    it('prepares each switch in its turn and drops one the caller no longer lets go out', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        /** @type {Array<(v: any) => void>} */
        const answers = [];
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answers.push(resolve); })));
        /** @type {string[]} */
        const order = [];
        /** @type {(v: string) => void} */
        let finishRead = () => {};
        // The first click's read is slow: the second click still goes out after it.
        const prepareFirst = vi.fn(() => new Promise((resolve) => { finishRead = (v) => { order.push('read a'); resolve(v); }; }));
        const first = api.switchProxyResult('Proxy', 'node-a.example', {
            prepare: prepareFirst,
        });
        let busy = false;
        const second = api.switchProxyResult('Proxy', 'node-b.example', {
            prepare: async () => { order.push('read b'); return 'b.yaml'; },
            canSend: () => !busy,
        });
        await vi.waitFor(() => expect(prepareFirst).toHaveBeenCalledOnce());
        expect(fetch).not.toHaveBeenCalled();
        finishRead('a.yaml');
        await vi.waitFor(() => expect(answers).toHaveLength(1));
        busy = true;
        answers[0]({ ok: true });
        expect(await first).toMatchObject({ ok: true, reason: null, prepared: 'a.yaml' });
        expect(await second).toMatchObject({ ok: false, reason: api.SWITCH_BUSY, prepared: 'b.yaml' });
        expect(order).toEqual(['read a', 'read b']);
        expect(fetch).toHaveBeenCalledTimes(1);
        vi.unstubAllGlobals();
    });

    it('lets a canSend check leave out the switch it is made for, but not another one', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true })));
        const mark = api.proxySwitchMark();
        // Its own switch alone is running: not superseded.
        const own = await api.switchProxyResult('Proxy', 'node-a.example', {
            canSend: () => !api.proxySwitchedSince(mark, 1, { ownInFlight: 1 }),
        });
        expect(own).toMatchObject({ ok: true });
        // Without ownInFlight its own running switch counts as a newer one.
        const mark2 = api.proxySwitchMark();
        const blind = await api.switchProxyResult('Proxy', 'node-a.example', {
            canSend: () => !api.proxySwitchedSince(mark2, 1),
        });
        expect(blind).toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
        // Another switch started meanwhile still counts.
        const mark3 = api.proxySwitchMark();
        const other = api.switchProxyResult('Other', 'node-x.example');
        const late = await api.switchProxyResult('Proxy', 'node-b.example', {
            canSend: () => !api.proxySwitchedSince(mark3, 1, { ownInFlight: 1 }),
        });
        await other;
        expect(late).toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
        vi.unstubAllGlobals();
    });

    it('counts a switch unanswered when the mark was taken as one made after it', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        /** @type {Array<(v: any) => void>} */
        const answers = [];
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answers.push(resolve); })));
        const pending = api.switchProxyResult('Proxy', 'node-a.example');
        await vi.waitFor(() => expect(answers).toHaveLength(1));
        const mark = api.proxySwitchMark();
        answers[0]({ ok: true });
        await pending;
        // Answered after the mark: its caller may not have recorded its node yet.
        expect(api.proxySwitchedSince(mark, 0, { landedOnly: true })).toBe(true);
        expect(api.proxySwitchedSince(api.proxySwitchMark())).toBe(false);
        vi.unstubAllGlobals();
    });

    it('drops a switch whose turn comes while restartCore runs', async () => {
        /** @type {(v: any) => void} */
        let finishStart = () => {};
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: vi.fn((command) => command === 'speed_test_ready_generation'
                ? Promise.resolve(7) : command === 'get_kernel_session' ? Promise.resolve(session)
                    : new Promise((resolve) => { finishStart = resolve; })),
            transformCallback: vi.fn(),
        });
        vi.resetModules();
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true })));
        const restart = api.restartCore('b.yaml');
        // Made while the restart runs, with no switch ahead of it.
        expect(await api.switchProxyResult('Proxy', 'node-a.example')).toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
        expect(fetch).not.toHaveBeenCalled();
        finishStart({ run });
        await restart;
        vi.unstubAllGlobals();
    });

    it('waits for running switches before a profile switch reads the node', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        /** @type {Array<(v: any) => void>} */
        const answers = [];
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answers.push(resolve); })));
        expect(await api.settleProxySwitches(10)).toBe(true);
        const first = api.switchProxyResult('Proxy', 'node-a.example');
        const second = api.switchProxyResult('Proxy', 'node-b.example');
        await vi.waitFor(() => expect(answers).toHaveLength(1));
        // Still running at the timeout.
        expect(await api.settleProxySwitches(10)).toBe(false);
        const settled = api.settleProxySwitches(5000);
        answers[0]({ ok: true });
        await vi.waitFor(() => expect(answers).toHaveLength(2));
        answers[1]({ ok: true });
        expect(await settled).toBe(true);
        await Promise.all([first, second]);
        // Nothing in flight once settled.
        expect(api.proxySwitchedSince(api.proxySwitchMark())).toBe(false);
        vi.unstubAllGlobals();
    });

    it('keeps an accepted switch the newest when a later one waiting for its answer fails', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        /** @type {Array<(v: any) => void>} */
        const answers = [];
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answers.push(resolve); })));
        const first = api.switchProxyResult('Proxy', 'node-a.example');
        const second = api.switchProxyResult('Proxy', 'node-b.example');
        await vi.waitFor(() => expect(answers).toHaveLength(1));
        answers[0]({ ok: true });
        const a = await first;
        // The later one is still waiting: the accepted one stands for now.
        expect(api.isLatestSwitch('Proxy', a.seq)).toBe(true);
        await vi.waitFor(() => expect(answers).toHaveLength(2));
        answers[1]({ ok: false, status: 400, text: async () => 'no' });
        const b = await second;
        expect(b.ok).toBe(false);
        expect(api.isLatestSwitch('Proxy', a.seq)).toBe(true);
        // Once the core is replaced, it runs its own selection.
        api.noteCoreReplaced();
        expect(api.isLatestSwitch('Proxy', a.seq)).toBe(false);
        vi.unstubAllGlobals();
    });

    it('an accepted switch is no longer the newest once a later one went out and got no answer', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true })));
        const a = await api.switchProxyResult('Proxy', 'node-a.example');
        // B reaches the core, but the connection drops before its answer:
        // the core may run it.
        vi.stubGlobal('fetch', vi.fn(async () => { throw new TypeError('connection reset'); }));
        await expect(api.switchProxyResult('Proxy', 'node-b.example')).rejects.toBeTruthy();
        expect(api.isLatestSwitch('Proxy', a.seq)).toBe(false);
        vi.unstubAllGlobals();
    });

    it('a GLOBAL switch the core did not confirm counts as possibly landed, a refused one does not', async () => {
        const invokeSpy = vi.fn(async () => undefined);
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.resetModules();
        const api = await import('./api.js');
        await attachForSelection(api);
        const a = await api.switchProxyResult('GLOBAL', 'node-a.example');
        expect(a.ok).toBe(true);
        // Refused by the backend: the core did not switch.
        invokeSpy.mockRejectedValueOnce("GLOBAL proxy group no longer contains node 'node-b.example'");
        const b = await api.switchProxyResult('GLOBAL', 'node-b.example');
        expect(b.ok).toBe(false);
        expect(api.isLatestSwitch('GLOBAL', a.seq)).toBe(true);
        // Sent but not confirmed (a timeout): the core may run it.
        // Not sent (no core, or an error answer): it changed nothing.
        invokeSpy.mockRejectedValueOnce('The core did not switch the GLOBAL proxy group');
        const n = await api.switchProxyResult('GLOBAL', 'node-n.example');
        expect(n.ok).toBe(false);
        expect(api.isLatestSwitch('GLOBAL', a.seq)).toBe(true);
        invokeSpy.mockRejectedValueOnce('Failed to switch GLOBAL proxy group (no answer from the core)');
        const c = await api.switchProxyResult('GLOBAL', 'node-c.example');
        expect(c.ok).toBe(false);
        expect(api.isLatestSwitch('GLOBAL', a.seq)).toBe(false);
        vi.unstubAllGlobals();
    });

    it.each([true, false])('records GLOBAL selection intent and reports the locked prior selection (%s)', async (alreadyCurrent) => {
        const invokeSpy = vi.fn(async () => alreadyCurrent);
        const request = vi.fn(async () => ({ ok: true, json: async () => ({ proxies: { GLOBAL: { now: 'selected-node' } } }) }));
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.stubGlobal('fetch', request);
        vi.resetModules();
        const api = await import('./api.js');
        await attachForSelection(api);
        try {
            const result = await api.switchProxyResult('GLOBAL', 'selected-node', { skipIfCurrent: true });
            expect(result).toMatchObject({ ok: true, selectionUnchanged: alreadyCurrent });
            expect(result.unchanged).not.toBe(true);
            expect(invokeSpy).toHaveBeenCalledWith('switch_global_node', { run, name: 'selected-node' });
            expect(request).not.toHaveBeenCalled();
        } finally { vi.unstubAllGlobals(); }
    });

    it('reports a native pre-dispatch generation rejection as busy', async () => {
        const invokeSpy = vi.fn(async (command) => {
            if (command === 'switch_proxy_node') throw new Error('Core configuration changed before the proxy switch');
            return 7;
        });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.resetModules();
        try {
            const api = await import('./api.js');
            await attachForSelection(api);
            await expect(api.switchProxyResult('Proxy', 'node')).resolves.toMatchObject({ ok: false, reason: api.SWITCH_BUSY, maybeApplied: false });
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it.each([true, false])('confirms native readiness before reporting an unchanged selection (busy=%s)', async (busy) => {
        let readinessReads = 0;
        const invokeSpy = vi.fn(async (command) => {
            // Click admission, both sides of getProxies, then the final
            // unchanged-selection confirmation targeted by this fixture.
            if (command === 'speed_test_ready_generation' && ++readinessReads === 4 && busy) throw new Error('reload active');
            return 7;
        });
        const request = vi.fn(async () => ({ ok: true, json: async () => ({ proxies: { Proxy: { now: 'selected-node' } } }) }));
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.stubGlobal('fetch', request);
        vi.resetModules();
        try {
            const api = await import('./api.js');
            await attachForSelection(api);
            const result = await api.switchProxyResult('Proxy', 'selected-node', { skipIfCurrent: true });
            expect(result.ok).toBe(!busy);
            if (busy) expect(result.reason).toBe(api.SWITCH_BUSY);
            else expect(result.unchanged).toBe(true);
            expect(request).toHaveBeenCalledOnce();
            expect(readinessReads).toBe(4);
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it.each([true, false])('checks the native generation before an optional switch precheck (changed=%s)', async (changed) => {
        let generation = 7;
        const invokeSpy = vi.fn(async () => generation);
        const request = vi.fn(async (_url, options) => {
            if (options?.method === 'PUT') return { ok: true };
            if (changed) generation = 8;
            return { ok: true, json: async () => ({ proxies: { Proxy: { now: 'old-node' } } }) };
        });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.stubGlobal('fetch', request);
        vi.resetModules();
        try {
            const api = await import('./api.js');
            await attachForSelection(api);
            const result = await api.switchProxyResult('Proxy', 'selected-node', { skipIfCurrent: true });
            expect(result.ok).toBe(!changed);
            if (changed) expect(result.reason).toBe(api.SWITCH_BUSY);
            expect(request.mock.calls.filter(([, options]) => options?.method === 'PUT')).toHaveLength(0);
            expect(invokeSpy.mock.calls.filter(([command]) => command === 'switch_proxy_node')).toHaveLength(changed ? 0 : 1);
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it('refuses a queued stale generation before the Home cleanup hook', async () => {
        let generation = 7;
        const invokeSpy = vi.fn(async () => generation);
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => ({ proxies: { Proxy: { now: 'old-node' } } }) })));
        vi.resetModules();
        try {
            const api = await import('./api.js');
            await attachForSelection(api);
            const beforeSend = vi.fn();
            const result = await api.switchProxyResult('Proxy', 'selected-node', {
                skipIfCurrent: true, prepare: async () => { generation = 9; }, beforeSend,
            });
            expect(result).toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
            expect(beforeSend).not.toHaveBeenCalled();
            expect(invokeSpy.mock.calls.some(([command]) => command === 'switch_proxy_node')).toBe(false);
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it('uses native generation and ownership admission for diagnostic selection', async () => {
        const invokeSpy = vi.fn(async () => undefined);
        const fetchSpy = vi.fn();
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.stubGlobal('fetch', fetchSpy);
        vi.resetModules();
        const api = await import('./api.js');
        try {
            await api.selectSpeedTestNode('node-a', 17, 'run-a');
            expect(invokeSpy).toHaveBeenCalledWith('speed_test_select_node', { name: 'node-a', generation: 17, run: 'run-a', unlockGeneration: null });
            await api.selectSpeedTestNode('node-a', 17, null, 5);
            expect(invokeSpy).toHaveBeenCalledWith('speed_test_select_node', { name: 'node-a', generation: 17, run: null, unlockGeneration: 5 });
            await api.lookupExitIp(51000, 'node-a', 17);
            expect(invokeSpy).toHaveBeenCalledWith('lookup_exit_ip', { port: 51000, leaf: 'node-a', generation: 17 });
            expect(fetchSpy).not.toHaveBeenCalled();
        } finally { vi.unstubAllGlobals(); }
    });

    it('calls the unlock commands by their names and argument keys', async () => {
        const invokeSpy = vi.fn(async () => []);
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: invokeSpy, transformCallback: vi.fn() });
        vi.resetModules();
        const api = await import('./api.js');
        try {
            await api.unlockCheck(51000, 'node-a', 17, ['chatgpt'], 4);
            expect(invokeSpy).toHaveBeenCalledWith('unlock_check', { port: 51000, leaf: 'node-a', generation: 17, only: ['chatgpt'], unlockGeneration: 4 });
            await api.unlockCheck(51000, 'node-a', 17, null, 5);
            expect(invokeSpy).toHaveBeenCalledWith('unlock_check', { port: 51000, leaf: 'node-a', generation: 17, only: null, unlockGeneration: 5 });
            // The backend refuses a call without the unlock generation, so
            // the wrapper does too, before any IPC.
            const calls = invokeSpy.mock.calls.length;
            await expect(api.unlockCheck(51000, 'node-a', 17, null, /** @type {any} */ (undefined))).rejects.toThrow();
            expect(invokeSpy.mock.calls.length).toBe(calls);
            // The wrapper hands back the generation the command returns.
            invokeSpy.mockResolvedValueOnce(7);
            await expect(api.unlockCheckGeneration()).resolves.toBe(7);
            expect(invokeSpy.mock.calls.some((c) => /** @type {unknown[]} */ (c)[0] === 'unlock_check_generation')).toBe(true);
            await api.cancelUnlockChecks();
            expect(invokeSpy.mock.calls.some((c) => /** @type {unknown[]} */ (c)[0] === 'unlock_check_cancel')).toBe(true);
            // Nothing running is a normal answer of the command; an IPC
            // failure is not, and reaches the caller.
            invokeSpy.mockResolvedValueOnce(undefined);
            await expect(api.cancelUnlockChecks()).resolves.toBeUndefined();
            invokeSpy.mockRejectedValueOnce(new Error('ipc down'));
            await expect(api.cancelUnlockChecks()).rejects.toThrow('ipc down');
        } finally { vi.unstubAllGlobals(); }
    });

    it('an older accepted switch stays outdated after many refused switches of the group', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true })));
        const a = await api.switchProxyResult('Proxy', 'node-a.example');
        const b = await api.switchProxyResult('Proxy', 'node-b.example');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: false, status: 400, text: async () => 'no' })));
        for (let i = 0; i < 300; i += 1) await api.switchProxyResult('Proxy', `node-${i}.example`);
        expect(api.isLatestSwitch('Proxy', a.seq)).toBe(false);
        expect(api.isLatestSwitch('Proxy', b.seq)).toBe(true);
        vi.unstubAllGlobals();
    });

    it('a later accepted switch stands over an earlier one', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true })));
        const a = await api.switchProxyResult('Proxy', 'node-a.example');
        const b = await api.switchProxyResult('Proxy', 'node-b.example');
        expect(api.isLatestSwitch('Proxy', a.seq)).toBe(false);
        expect(api.isLatestSwitch('Proxy', b.seq)).toBe(true);
        vi.unstubAllGlobals();
    });

    it('a later accepted switch in another group stands over an earlier one (one saved selection per profile)', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        /** @type {Array<(v: any) => void>} */
        const answers = [];
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answers.push(resolve); })));
        const tokyo = api.switchProxyResult('Proxy', 'node-tokyo.example');
        const osaka = api.switchProxyResult('Auto', 'node-osaka.example');
        await vi.waitFor(() => expect(answers).toHaveLength(2));
        // The later click (another group) is answered first.
        answers[1]({ ok: true });
        const b = await osaka;
        answers[0]({ ok: true });
        const a = await tokyo;
        expect(api.isLatestSwitch('Proxy', a.seq)).toBe(false);
        expect(api.isLatestSwitch('Auto', b.seq)).toBe(true);
        // Accepted by a core since replaced: it no longer stands over anything.
        api.noteCoreReplaced();
        const c = await (async () => {
            const next = api.switchProxyResult('Proxy', 'node-kyoto.example');
            await vi.waitFor(() => expect(answers).toHaveLength(3));
            answers[2]({ ok: true });
            return next;
        })();
        expect(api.isLatestSwitch('Proxy', c.seq)).toBe(true);
        vi.unstubAllGlobals();
    });

    it.each(['restart', 'reload'])('drops a waiting switch after a backend %s', async (change) => {
        vi.resetModules();
        const api = await import('./api.js');
        /** @type {Array<(v: any) => void>} */
        const answers = [];
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answers.push(resolve); })));
        const first = api.switchProxyResult('Proxy', 'node-a.example');
        const waiting = api.switchProxyResult('Proxy', 'node-b.example');
        await vi.waitFor(() => expect(answers).toHaveLength(1));
        if (change === 'restart') api.noteCoreReplaced();
        else api.clearProviderCache();
        answers[0]({ ok: true });
        expect((await first).ok).toBe(true);
        expect(await waiting).toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
        expect(fetch).toHaveBeenCalledTimes(1);
        vi.unstubAllGlobals();
    });

    it.each(['before-reply', 'after-reply'])('keeps a confirmed selection after a DNS reload preserves it (%s)', async (when) => {
        vi.resetModules();
        const api = await import('./api.js');
        let answer = (/** @type {any} */ _value) => {};
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answer = resolve; })));
        try {
            const pending = api.switchProxyResult('Proxy', 'selected-node');
            await vi.waitFor(() => expect(fetch).toHaveBeenCalledOnce());
            const generation = api.providerGeneration();
            if (when === 'before-reply') api.clearProviderCache({ selectionsPreserved: true });
            answer({ ok: true });
            const result = await pending;
            if (when === 'after-reply') api.clearProviderCache({ selectionsPreserved: true });
            expect(api.providerGeneration()).toBeGreaterThan(generation);
            expect(api.isLatestSwitch('Proxy', result.seq)).toBe(true);
            api.clearProviderCache();
            expect(api.isLatestSwitch('Proxy', result.seq)).toBe(false);
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it.each(['before-reply', 'after-reply'])('does not persist a switch invalidated by a hot reload (%s)', async (when) => {
        vi.resetModules();
        const api = await import('./api.js');
        let answer = (/** @type {any} */ _value) => {};
        vi.stubGlobal('fetch', vi.fn(() => new Promise((resolve) => { answer = resolve; })));
        try {
            const pending = api.switchProxyResult('Proxy', 'old-node');
            await vi.waitFor(() => expect(fetch).toHaveBeenCalledOnce());
            if (when === 'before-reply') api.clearProviderCache();
            answer({ ok: true });
            const result = await pending;
            if (when === 'after-reply') api.clearProviderCache();
            expect(result.ok).toBe(true);
            expect(api.isLatestSwitch('Proxy', result.seq)).toBe(false);
        } finally { vi.unstubAllGlobals(); }
    });
});

describe('getConfig', () => {
    it('returns parsed JSON on success', async () => {
        const mockConfig = { port: 9090, 'socks-port': 7891 };
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: true,
            json: () => Promise.resolve(mockConfig),
        }));

        const result = await getConfig();
        expect(result).toEqual(mockConfig);
        vi.unstubAllGlobals();
    });
});

describe('closeAllConnections', () => {
    it('does not throw on success', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true }));

        await expect(closeAllConnections()).resolves.toBeUndefined();
        vi.unstubAllGlobals();
    });

    it('throws on failure', async () => {
        vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('fail')));

        await expect(closeAllConnections()).rejects.toThrow('fail');
        vi.unstubAllGlobals();
    });
});

describe('getConnections', () => {
    it('returns parsed JSON on success', async () => {
        const mockData = { connections: [], downloadTotal: 0, uploadTotal: 0 };
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: true,
            json: () => Promise.resolve(mockData),
        }));

        const result = await getConnections();
        expect(result).toEqual(mockData);
        vi.unstubAllGlobals();
    });

    it('gives up on a body that never arrives and aborts its request', async () => {
        vi.useFakeTimers();
        try {
            /** @type {AbortSignal|undefined} */
            let signal;
            vi.stubGlobal('fetch', vi.fn((_url, init) => {
                signal = init.signal;
                // A real streaming body that stalls mid-JSON: res.json() locks it.
                // Aborting the request errors the body, as fetch does.
                const stream = new ReadableStream({
                    start(c) {
                        c.enqueue(new TextEncoder().encode('{"connections":['));
                        signal?.addEventListener('abort', () => c.error(new DOMException('Aborted', 'AbortError')));
                    },
                });
                return Promise.resolve(new Response(stream, { status: 200 }));
            }));
            const pending = getConnections();
            const failed = expect(pending).rejects.toBeInstanceOf(ApiError);
            await vi.advanceTimersByTimeAsync(10_000);
            await failed;
            expect(signal?.aborted).toBe(true);
        } finally {
            vi.useRealTimers();
            vi.unstubAllGlobals();
        }
    });

    it('leaves a request whose body arrived alone', async () => {
        /** @type {AbortSignal|undefined} */
        let signal;
        vi.stubGlobal('fetch', vi.fn((_url, init) => {
            signal = init.signal;
            return Promise.resolve(new Response('{"connections":[]}', { status: 200 }));
        }));
        await expect(getConnections()).resolves.toEqual({ connections: [] });
        expect(signal?.aborted).toBe(false);
        vi.unstubAllGlobals();
    });
});

describe('closeConnection', () => {
    it('does not throw on success', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({ ok: true }));

        await expect(closeConnection('conn-id')).resolves.toBeUndefined();
        vi.unstubAllGlobals();
    });

    it('throws on failure', async () => {
        vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('fail')));

        await expect(closeConnection('conn-id')).rejects.toThrow('fail');
        vi.unstubAllGlobals();
    });

    it('accepts array of IDs', async () => {
        const fetchMock = vi.fn().mockResolvedValue({ ok: true });
        vi.stubGlobal('fetch', fetchMock);

        await expect(closeConnection(['id1', 'id2'])).resolves.toBeUndefined();
        // One DELETE /connections/:id each; never the bare close-all endpoint
        const urls = fetchMock.mock.calls.map((c) => String(c[0]));
        expect(urls.some((u) => u.endsWith('/connections/id1'))).toBe(true);
        expect(urls.some((u) => u.endsWith('/connections/id2'))).toBe(true);
        vi.unstubAllGlobals();
    });
});

describe('abortLatencyTests', () => {
    it('does not throw', () => {
        expect(() => abortLatencyTests()).not.toThrow();
    });

    it('can be called multiple times', () => {
        expect(() => {
            abortLatencyTests();
            abortLatencyTests();
            abortLatencyTests();
        }).not.toThrow();
    });
});

describe('testProxy', () => {
    it('discards a body whose completion is followed by Stop', async () => {
        const api = await import('./api.js');
        api.resetLatencyTestController();
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => {
            api.abortLatencyTests();
            return { delay: 45 };
        } })));
        try { expect(await api.testProxy('node')).toBe(-1); }
        finally { api.resetLatencyTestController(); vi.unstubAllGlobals(); }
    });
    it('does not discover providers after Stop aborts a missing-proxy response', async () => {
        const api = await import('./api.js');
        api.resetLatencyTestController();
        const request = vi.fn(async () => ({
            ok: false, status: 404, statusText: 'Not Found',
            text: async () => { api.abortLatencyTests(); return ''; },
        }));
        vi.stubGlobal('fetch', request);
        try {
            expect(await api.testProxy('node')).toBe(-1);
            expect(request).toHaveBeenCalledOnce();
        } finally { api.resetLatencyTestController(); vi.unstubAllGlobals(); }
    });
    it('aborts the shared pass when a configuration reload invalidates its probe', async () => {
        const api = await import('./api.js');
        api.resetLatencyTestController();
        const signal = api.getLatencyTestSignal();
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => {
            api.clearProviderCache();
            return { delay: 45 };
        } })));
        try {
            expect(await api.testProxy('node')).toBe(-1);
            expect(signal.aborted).toBe(true);
        } finally {
            api.resetLatencyTestController();
            vi.unstubAllGlobals();
        }
    });
    it('returns delay on success', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: true,
            json: () => Promise.resolve({ delay: 120 }),
        }));

        const result = await testProxy('Auto');
        expect(result).toBe(120);
        vi.unstubAllGlobals();
    });

    it('returns -1 on HTTP error', async () => {
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: false,
            status: 404,
            statusText: 'Not Found',
        }));

        const result = await testProxy('BadProxy');
        expect(result).toBe(-1);
        vi.unstubAllGlobals();
    });

    it('returns -1 on network error', async () => {
        vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('Connection refused')));

        const result = await testProxy('BadProxy');
        expect(result).toBe(-1);
        vi.unstubAllGlobals();
    });

    /** A delay answer whose body stalls mid-JSON until its request is aborted. */
    function stallingDelayBody() {
        /** @type {{ signal?: AbortSignal }} */
        const seen = {};
        vi.stubGlobal('fetch', vi.fn((_url, init) => {
            seen.signal = init.signal;
            const stream = new ReadableStream({
                start(c) {
                    c.enqueue(new TextEncoder().encode('{"delay":'));
                    init.signal?.addEventListener('abort', () => c.error(new DOMException('Aborted', 'AbortError')));
                },
            });
            return Promise.resolve(new Response(stream, { status: 200 }));
        }));
        return seen;
    }

    it('ends a test whose body stalls when its timeout passes', async () => {
        vi.useFakeTimers();
        try {
            const seen = stallingDelayBody();
            const pending = testProxy('Stalled', 1000);
            await vi.advanceTimersByTimeAsync(2_000);
            await expect(pending).resolves.toBe(-1);
            expect(seen.signal?.aborted).toBe(true);
        } finally {
            vi.useRealTimers();
            vi.unstubAllGlobals();
        }
    });

    it('ends a test whose body stalls when the tests are stopped', async () => {
        const seen = stallingDelayBody();
        resetLatencyTestController();
        const pending = testProxy('Stalled', 60_000);
        await vi.waitFor(() => expect(seen.signal).toBeDefined());
        await new Promise((r) => setTimeout(r, 0));
        abortLatencyTests();
        await expect(pending).resolves.toBe(-1);
        expect(seen.signal?.aborted).toBe(true);
        vi.unstubAllGlobals();
    });
});

// Provider access requires the same current capability receipt as production.
// Keep the test's native generation replies separate from the session read.
async function providerApi() {
    const invoke = window.__TAURI_INTERNALS__?.invoke ?? vi.fn(async () => 7);
    const session = {
        info: {
            kind: 'mihomo', native: false, runtimeUnconfirmed: false,
            run: { session: 'fixtures', instance: 1, apply: 1 },
            caps: { kind: 'mihomo', control: 'ClashMihomo', proxyProvidersApi: true,
                providerHealthcheck: true, delayAcceptsHttpUrl: true },
            evidence: { level: 'applied' },
        },
        facts: {}, controller: { port: 9090, secret: 'fixture' },
    };
    vi.stubGlobal('__TAURI_INTERNALS__', {
        invoke: (command, ...args) => command === 'get_kernel_session' ? Promise.resolve(session) : invoke(command, ...args),
        transformCallback: vi.fn(),
    });
    vi.resetModules();
    const api = await import('./api.js');
    expect(await api.refreshKernelSession()).not.toBeNull();
    return api;
}

describe('proxy reads used by serialized actions', () => {
    afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); });

    it.each([1, 2])('cancels a node record while native readiness wait %s is stalled', async (stalledRead) => {
        let calls = 0;
        let finish;
        const native = vi.fn(() => {
            calls += 1;
            return calls === stalledRead ? new Promise((resolve) => { finish = resolve; }) : Promise.resolve(7);
        });
        const fetched = vi.fn(async () => new Response('{"name":"node","type":"Shadowsocks"}'));
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: native, transformCallback: vi.fn() });
        vi.stubGlobal('fetch', fetched);
        vi.resetModules();
        const api = await import('./api.js');
        const controller = new AbortController();
        const pending = api.getProxyRecord('node', controller.signal);
        const rejected = expect(pending).rejects.toMatchObject({ name: 'AbortError' });
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            controller.abort();
            await rejected;
            expect(fetched).toHaveBeenCalledTimes(stalledRead === 1 ? 0 : 1);
        } finally {
            controller.abort();
            finish?.(7);
            await pending.catch(() => {});
            vi.resetModules();
        }
    });

    it.each([false, true])('drops a node record across a native transition including provider reads (%s)', async (provider) => {
        let generation = 7;
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: vi.fn(async () => generation), transformCallback: vi.fn() });
        vi.stubGlobal('fetch', vi.fn(async (url) => {
            const path = new URL(String(url)).pathname;
            if (provider && path === '/proxies/node') return new Response('', { status: 404 });
            if (path === '/providers/proxies') return new Response('{"providers":{"remote":{"proxies":[{"name":"node"}]}}}');
            generation = 9;
            return new Response('{"name":"node","type":"Shadowsocks"}');
        }));
        vi.resetModules();
        try {
            const api = await providerApi();
            await expect(api.getProxyRecord('node')).rejects.toMatchObject({ name: 'ProxyConfigurationPending' });
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it.each(['stable', 'changed', 'unavailable', 'aborted'])('checks readiness after a missing node read (%s)', async (state) => {
        let generation = 7;
        const controller = new AbortController();
        const native = vi.fn(async () => generation);
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke: native, transformCallback: vi.fn() });
        vi.stubGlobal('fetch', vi.fn(async (url) => {
            if (new URL(String(url)).pathname === '/proxies/node') return new Response('', { status: 404 });
            if (state === 'changed') generation = 9;
            if (state === 'unavailable') native.mockRejectedValue(new Error('transition pending'));
            if (state === 'aborted') controller.abort();
            return new Response('{"providers":{}}');
        }));
        vi.resetModules();
        try {
            const api = await providerApi();
            const expected = state === 'stable' ? { status: 404 }
                : { name: state === 'aborted' ? 'AbortError' : 'ProxyConfigurationPending' };
            await expect(api.getProxyRecord('node', controller.signal)).rejects.toMatchObject(expected);
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });

    it.each(['.', '..', '%2E', 'node%2Fpart'])('reads the exact collection key for path-sensitive node %s', async (name) => {
        vi.resetModules();
        const api = await import('./api.js');
        api.clearProviderCache();
        const record = { name, type: 'Shadowsocks' };
        expect(api.canProbeProxyName(name)).toBe(false);
        expect(api.canProbeProxyName('Paris West')).toBe(true);
        const request = vi.fn(async (url) => new URL(String(url)).pathname === '/proxies'
            ? new Response(JSON.stringify({ proxies: { [name]: record } })) : new Response('', { status: 404 }));
        vi.stubGlobal('fetch', request);
        expect(await api.getProxyRecord(name)).toEqual(record);
        expect(request).toHaveBeenCalledOnce();
        expect(new URL(String(request.mock.calls[0][0])).pathname).toBe('/proxies');
        request.mockClear();
        expect(await api.switchProxyResult(name, 'target')).toMatchObject({ ok: false });
        expect(request).not.toHaveBeenCalled();
    });

    it.each([false, true])('reads path-sensitive provider names exactly and rejects duplicates: %s', async (duplicate) => {
        const api = await providerApi();
        api.clearProviderCache();
        const record = { name: '.', type: 'Shadowsocks' };
        const providers = { first: { proxies: [record] }, ...(duplicate ? { second: { proxies: [record] } } : {}) };
        const request = vi.fn(async (url) => new URL(String(url)).pathname === '/proxies'
            ? new Response('{"proxies":{}}') : new Response(JSON.stringify({ providers })));
        vi.stubGlobal('fetch', request);
        if (duplicate) await expect(api.getProxyRecord('.')).rejects.toMatchObject({ status: 404 });
        else expect(await api.getProxyRecord('.')).toEqual(record);
        expect(request.mock.calls.map(([url]) => new URL(String(url)).pathname)).toEqual(['/proxies', '/providers/proxies']);
    });

    it('shares a miss cooldown across different latency targets', async () => {
        const api = await providerApi();
        api.clearProviderCache();
        const request = vi.fn(async (url) => new URL(String(url)).pathname === '/providers/proxies'
            ? new Response('{"providers":{}}') : new Response('', { status: 404 }));
        vi.stubGlobal('fetch', request);
        for (const name of ['missing-a', 'missing-b', 'missing-c']) expect(await api.testProxy(name)).toBe(-1);
        expect(request.mock.calls.filter(([url]) => new URL(String(url)).pathname === '/providers/proxies')).toHaveLength(1);
    });

    it.each([false, true])('backs off provider discovery failures with an expired cache: %s', async (warm) => {
        const api = await providerApi();
        api.clearProviderCache();
        let now = 0;
        let unavailable = !warm;
        const time = vi.spyOn(performance, 'now').mockImplementation(() => now);
        const request = vi.fn(async (url) => new URL(String(url)).pathname === '/providers/proxies'
            ? unavailable ? new Response('', { status: 503 }) : new Response('{"providers":{}}')
            : new Response('', { status: 404 }));
        vi.stubGlobal('fetch', request);
        try {
            if (warm) {
                expect(await api.testProxy('warmup')).toBe(-1);
                now = 30_001;
                unavailable = true;
                request.mockClear();
            }
            for (const name of ['missing-a', 'missing-b', 'missing-c']) expect(await api.testProxy(name)).toBe(-1);
            expect(request.mock.calls.filter(([url]) => new URL(String(url)).pathname === '/providers/proxies')).toHaveLength(1);
            now += 2001;
            expect(await api.testProxy('missing-d')).toBe(-1);
            expect(request.mock.calls.filter(([url]) => new URL(String(url)).pathname === '/providers/proxies')).toHaveLength(2);
        } finally { time.mockRestore(); api.clearProviderCache(); }
    });

    it('does not measure an unverified cached provider while failed discovery backs off', async () => {
        const api = await providerApi();
        api.clearProviderCache();
        let now = 0;
        let unavailable = false;
        const time = vi.spyOn(performance, 'now').mockImplementation(() => now);
        const request = vi.fn(async (url) => {
            const path = new URL(String(url)).pathname;
            if (path === '/providers/proxies') return unavailable ? new Response('', { status: 503 })
                : new Response('{"providers":{"remote":{"proxies":[{"name":"A"}]}}}');
            return path === '/providers/proxies/remote/A/healthcheck' ? new Response('{"delay":12}') : new Response('', { status: 404 });
        });
        vi.stubGlobal('fetch', request);
        try {
            expect(await api.testProxy('A')).toBe(12);
            now = 10_000;
            unavailable = true;
            expect(await api.testProxy('B')).toBe(-1);
            expect(await api.testProxy('A')).toBe(-1);
            expect(request.mock.calls.filter(([url]) => new URL(String(url)).pathname === '/providers/proxies')).toHaveLength(2);
        } finally { time.mockRestore(); api.clearProviderCache(); }
    });

    it.each([false, true])('revalidates provider identity before a selected node read or measurement (latency=%s)', async (latency) => {
        const api = await providerApi();
        api.clearProviderCache();
        let duplicate = false;
        const request = vi.fn(async (url) => {
            const path = new URL(String(url)).pathname;
            if (path.startsWith('/proxies/node')) return new Response('', { status: 404 });
            if (path === '/providers/proxies') return new Response(JSON.stringify({ providers: {
                first: { proxies: [{ name: 'node' }] },
                ...(duplicate ? { second: { proxies: [{ name: 'node' }] } } : {}),
            } }));
            return new Response(latency ? '{"delay":12}' : '{"name":"node","type":"Shadowsocks"}');
        });
        vi.stubGlobal('fetch', request);
        const read = () => latency ? api.testProxy('node') : api.getProxyRecord('node');
        if (latency) expect(await read()).toBe(12);
        else await expect(read()).resolves.toMatchObject({ name: 'node', type: 'Shadowsocks' });
        duplicate = true;
        request.mockClear();
        if (latency) expect(await read()).toBe(-1);
        else await expect(read()).rejects.toMatchObject({ status: 404 });
        expect(request.mock.calls.some(([url]) => new URL(String(url)).pathname.startsWith('/providers/proxies/first/node'))).toBe(false);
    });

    it('does not retry a vanished provider route when forced discovery fails', async () => {
        const api = await providerApi();
        api.clearProviderCache();
        let vanished = false;
        let rediscovered = false;
        const request = vi.fn(async (url) => {
            const path = new URL(String(url)).pathname;
            if (path === '/providers/proxies') {
                if (vanished && rediscovered) return new Response('', { status: 503 });
                if (vanished) rediscovered = true;
                return new Response(JSON.stringify({ providers: { first: { proxies: [{ name: 'node' }] } } }));
            }
            if (!vanished && path === '/providers/proxies/first/node') return new Response('{"name":"node"}');
            return new Response('', { status: 404 });
        });
        vi.stubGlobal('fetch', request);
        await api.getProxyRecord('node');
        vanished = true;
        request.mockClear();
        await expect(api.getProxyRecord('node')).rejects.toMatchObject({ status: 404 });
        expect(request.mock.calls.filter(([url]) => new URL(String(url)).pathname === '/providers/proxies/first/node')).toHaveLength(1);
    });

    it.each([false, true])('does not choose a provider by response order for duplicate names (reverse=%s)', async (reverse) => {
        const api = await providerApi();
        api.clearProviderCache();
        const entries = [['one', { proxies: [{ name: 'node' }] }], ['two', { proxies: [{ name: 'node' }] }]];
        if (reverse) entries.reverse();
        const request = vi.fn(async (url) => new URL(String(url)).pathname === '/providers/proxies'
            ? new Response(JSON.stringify({ providers: Object.fromEntries(entries) })) : new Response('', { status: 404 }));
        vi.stubGlobal('fetch', request);
        await expect(api.getProxyRecord('node')).rejects.toMatchObject({ status: 404 });
        expect(request.mock.calls.some(([url]) => new URL(String(url)).pathname.startsWith('/providers/proxies/'))).toBe(false);
    });

    it.each(['body', 'discovery', 'provider'])('cancels a node record during %s without later fallback requests', async (stage) => {
        const api = await providerApi();
        api.clearProviderCache();
        vi.useFakeTimers();
        const controller = new AbortController();
        let release = (/** @type {any} */ _value) => {};
        const request = vi.fn(async (url, init) => {
            const path = new URL(String(url)).pathname;
            if (stage !== 'body' && path === '/proxies/node') return new Response('', { status: 404 });
            if (path === '/providers/proxies') {
                if (stage === 'discovery') return { ok: true, json: () => new Promise((resolve) => { release = resolve; }) };
                return new Response(JSON.stringify({ providers: { remote: { proxies: [{ name: 'node' }] } } }));
            }
            return stalledBody(init.signal);
        });
        vi.stubGlobal('fetch', request);
        const pending = api.getProxyRecord('node', controller.signal);
        const cancelled = expect(pending).rejects.toMatchObject({ name: 'AbortError' });
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(request).toHaveBeenCalledTimes(stage === 'body' ? 1 : stage === 'discovery' ? 2 : 3);
            controller.abort();
            await cancelled;
            const calls = request.mock.calls.length;
            release({ providers: { remote: { proxies: [{ name: 'node' }] } } });
            await vi.advanceTimersByTimeAsync(0);
            expect(request).toHaveBeenCalledTimes(calls);
        } finally { release({ providers: {} }); }
    });

    /** @param {AbortSignal} signal */
    function stalledBody(signal) {
        return new Response(new ReadableStream({
            start(controller) {
                controller.enqueue(new TextEncoder().encode('{'));
                signal.addEventListener('abort', () => controller.error(new DOMException('Aborted', 'AbortError')));
            },
        }));
    }

    it('aborts a stalled configuration body so startup can continue', async () => {
        vi.useFakeTimers();
        let bodySignal;
        vi.stubGlobal('fetch', vi.fn(async (_url, init) => {
            bodySignal = init.signal;
            return stalledBody(init.signal);
        }));
        const failed = expect(getConfig()).rejects.toMatchObject({ name: 'ApiError', endpoint: '/configs' });
        await vi.advanceTimersByTimeAsync(10_001);
        await failed;
        expect(bodySignal?.aborted).toBe(true);
    });

    it.each([false, true])('refreshes a cached provider route after a node moves (latency=%s)', async (latency) => {
        const api = await providerApi();
        api.clearProviderCache();
        let owner = 'first';
        let providerReads = 0;
        let moved = false;
        const routes = [];
        vi.stubGlobal('fetch', vi.fn(async (url) => {
            const path = new URL(String(url)).pathname;
            if (path === '/providers/proxies') {
                providerReads++;
                return new Response(JSON.stringify({ providers: { [owner]: { proxies: [{ name: 'node' }] } } }));
            }
            if (path === `/providers/proxies/${owner}/node${latency ? '/healthcheck' : ''}`) {
                routes.push(owner);
                if (moved && owner === 'first') {
                    owner = 'second';
                    return new Response('', { status: 404 });
                }
                return new Response(JSON.stringify(latency ? { delay: 42 } : { name: 'node', owner }));
            }
            return new Response('', { status: 404 });
        }));
        const read = () => latency ? api.testProxy('node') : api.getProxyRecord('node');
        await read();
        moved = true;
        routes.length = 0;
        const result = await read();
        if (latency) expect(result).toBe(42);
        else expect(result).toMatchObject({ owner: 'second' });
        expect(providerReads).toBe(3);
        expect(routes).toEqual(['first', 'second']);
    });

    it('releases the switch queue when the optional proxy body stalls', async () => {
        vi.resetModules();
        const api = await import('./api.js');
        vi.useFakeTimers();
        vi.stubGlobal('fetch', vi.fn(async (_url, init) => init.method === 'PUT'
            ? new Response(null, { status: 204 }) : stalledBody(init.signal)));
        const pending = api.switchProxyResult('Proxy', 'new-node', { skipIfCurrent: true });
        await vi.advanceTimersByTimeAsync(10_001);
        await expect(pending).resolves.toMatchObject({ ok: true });
        expect(vi.mocked(fetch).mock.calls.some(([, init]) => init?.method === 'PUT')).toBe(true);
    });

    it.each([false, true])('aborts a stalled node-record body (provider=%s)', async (provider) => {
        const api = await providerApi();
        api.clearProviderCache();
        vi.useFakeTimers();
        let bodySignal;
        vi.stubGlobal('fetch', vi.fn(async (url, init) => {
            const path = new URL(String(url)).pathname;
            if (provider && path === '/proxies/node') return new Response('', { status: 404 });
            if (path === '/providers/proxies') return new Response(JSON.stringify({ providers: { remote: { proxies: [{ name: 'node' }] } } }));
            bodySignal = init.signal;
            return stalledBody(init.signal);
        }));
        const pending = api.getProxyRecord('node');
        const failed = expect(pending).rejects.toMatchObject({ name: 'ApiError' });
        await vi.advanceTimersByTimeAsync(10_001);
        await failed;
        expect(bodySignal?.aborted).toBe(true);
    });
});

describe('getCurrentWindow', () => {
    it('returns an object with expected methods', () => {
        const win = getCurrentWindow();
        expect(win).toHaveProperty('label');
        expect(typeof win.hide).toBe('function');
        expect(typeof win.show).toBe('function');
        expect(typeof win.close).toBe('function');
        expect(typeof win.minimize).toBe('function');
        expect(typeof win.maximize).toBe('function');
        expect(typeof win.setTitle).toBe('function');
        expect(typeof win.isVisible).toBe('function');
        expect(typeof win.setFocus).toBe('function');
        expect(typeof win.startResizeDragging).toBe('function');
    });

    it('has default label "main" when no Tauri internals', () => {
        const win = getCurrentWindow();
        expect(win.label).toBe('main');
    });

    it('startResizeDragging sends the direction to the window plugin', async () => {
        const invokeSpy = vi.fn(async () => undefined);
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: invokeSpy,
            transformCallback: vi.fn(),
            metadata: { currentWindow: { label: 'main' } },
        });
        vi.resetModules();
        try {
            const api = await import('./api.js');
            await api.getCurrentWindow().startResizeDragging('SouthEast');
            expect(invokeSpy).toHaveBeenCalledWith('plugin:window|start_resize_dragging', { label: 'main', value: 'SouthEast' });
        } finally { vi.unstubAllGlobals(); vi.resetModules(); }
    });
});

describe('invoke', () => {
    it('throws when Tauri IPC is not available', () => {
        expect(() => invoke('test_cmd')).toThrow('[API] Tauri IPC not available');
    });
});

describe('listen', () => {
    it('throws when Tauri IPC is not available', async () => {
        await expect(listen('event', () => {})).rejects.toThrow('[API] Tauri IPC not available');
    });
});

describe('openUrl', () => {
    it('throws when Tauri IPC is not available for valid URLs', async () => {
        await expect(openUrl('https://example.com')).rejects.toThrow('[API] Tauri IPC not available');
    });

    it('rejects non-http and non-https URL schemes', async () => {
        await expect(openUrl('file:///C:/Windows/System32/calc.exe')).rejects.toThrow('openUrl only supports http and https URLs');
        // eslint-disable-next-line no-script-url
        await expect(openUrl('javascript:alert(1)')).rejects.toThrow('openUrl only supports http and https URLs');
        await expect(openUrl('data:text/html,hello')).rejects.toThrow('openUrl only supports http and https URLs');
        await expect(openUrl('powershell:Start-Process calc')).rejects.toThrow('openUrl only supports http and https URLs');
        await expect(openUrl('vbscript:msgbox(1)')).rejects.toThrow('openUrl only supports http and https URLs');
        await expect(openUrl('http:///missing-hostname')).rejects.toThrow('openUrl only supports http and https URLs');
        await expect(openUrl(' \u0001 javascript:alert(1) \u0001 ')).rejects.toThrow('openUrl only supports http and https URLs');
        await expect(openUrl(/** @type {any} */ (null))).rejects.toThrow('openUrl only supports http and https URLs');
    });

    it('invokes opener plugin for valid http and https URLs', async () => {
        const invokeSpy = vi.fn().mockResolvedValue(undefined);
        vi.stubGlobal('__TAURI_INTERNALS__', {
            invoke: invokeSpy,
            transformCallback: vi.fn(),
        });
        vi.resetModules();
        const api = await import('./api.js');

        await api.openUrl('  https://example.com/test  ');
        expect(invokeSpy).toHaveBeenCalledWith('plugin:opener|open_url', { url: 'https://example.com/test' });

        // A bare host normalizes to a trailing slash: the opener receives
        // exactly the URL that passed validation, not the raw input.
        await api.openUrl('http://127.0.0.1:8080');
        expect(invokeSpy).toHaveBeenCalledWith('plugin:opener|open_url', { url: 'http://127.0.0.1:8080/' });

        // Embedded tab/CR/LF are stripped by the URL parser and must not
        // reach the OS handler inside the forwarded string.
        await api.openUrl('http://exa\tmple.com');
        expect(invokeSpy).toHaveBeenCalledWith('plugin:opener|open_url', { url: 'http://example.com/' });

        vi.unstubAllGlobals();
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  getProxiesMerged / SPECIAL_PROXY_NAMES / clearProviderCache
// ═══════════════════════════════════════════════════════════════════════════════

describe('SPECIAL_PROXY_NAMES', () => {
    it('contains expected built-in proxy names', () => {
        expect(SPECIAL_PROXY_NAMES.has('DIRECT')).toBe(true);
        expect(SPECIAL_PROXY_NAMES.has('REJECT')).toBe(true);
        expect(SPECIAL_PROXY_NAMES.has('REJECT-DROP')).toBe(true);
        expect(SPECIAL_PROXY_NAMES.has('PASS')).toBe(true);
        expect(SPECIAL_PROXY_NAMES.has('PASS-RULE')).toBe(true);
        expect(SPECIAL_PROXY_NAMES.has('COMPATIBLE')).toBe(true);
    });

    it('does not contain GLOBAL (GLOBAL is a real group)', () => {
        expect(SPECIAL_PROXY_NAMES.has('GLOBAL')).toBe(false);
    });
});

describe('getProxiesMerged', () => {
    beforeEach(() => {
        clearProviderCache();
        vi.restoreAllMocks();
    });

    afterEach(() => {
        vi.unstubAllGlobals();
    });

    it('returns data as-is when no proxies are missing', async () => {
        const data = {
            proxies: {
                'GLOBAL': { name: 'GLOBAL', all: ['node1', 'node2'] },
                'node1': { name: 'node1', type: 'Shadowsocks' },
                'node2': { name: 'node2', type: 'Vmess' },
            },
        };
        const result = await getProxiesMerged(data);
        expect(result).toEqual(data); // No merge needed — same data returned
    });

    it('returns data as-is when only special names are missing', async () => {
        const data = {
            proxies: {
                'GLOBAL': { name: 'GLOBAL', all: ['DIRECT', 'REJECT'] },
            },
        };
        const result = await getProxiesMerged(data);
        expect(result).toEqual(data);
    });

    it('returns data unchanged when data.proxies is missing', async () => {
        const data = { mode: 'rule' };
        const result = await getProxiesMerged(data);
        expect(result).toEqual(data);
    });

    it('merges provider-backed nodes missing from /proxies', async () => {
        const api = await providerApi();
        const data = {
            proxies: {
                'GLOBAL': { name: 'GLOBAL', all: ['provider-node'] },
            },
        };
        const providerNode = { name: 'provider-node', type: 'Shadowsocks' };
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: true,
            json: async () => ({ providers: { 'p1': { proxies: [providerNode] } } }),
        }));

        const result = await api.getProxiesMerged(data);

        expect(result.proxies['provider-node']).toEqual(providerNode);
        // Original data must not be mutated.
        expect(data.proxies['provider-node']).toBeUndefined();
    });

    it('returns original data when provider fetch fails', async () => {
        const api = await providerApi();
        const data = {
            proxies: {
                'GLOBAL': { name: 'GLOBAL', all: ['missing-node'] },
            },
        };
        vi.stubGlobal('fetch', vi.fn().mockRejectedValue(new Error('Network error')));

        const result = await api.getProxiesMerged(data);

        // Should return data with the original proxies (no crash).
        expect(result.proxies['GLOBAL']).toBeDefined();
        expect(result.proxies['missing-node']).toBeUndefined();
    });
});

describe('freshProxyRecords', () => {
    let api;
    beforeEach(async () => { api = await providerApi(); });
    afterEach(() => vi.unstubAllGlobals());

    it('leaves out provider nodes a merge served from the cache', async () => {
        const raw = () => ({ proxies: { GLOBAL: { name: 'GLOBAL', all: ['p'] } } });
        vi.stubGlobal('fetch', vi.fn().mockResolvedValue({
            ok: true, json: async () => ({ providers: { p1: { proxies: [{ name: 'p', id: 'A' }] } } }),
        }));
        const fetched = await api.getProxiesMerged(raw());
        expect(api.freshProxyRecords(fetched).p).toEqual({ name: 'p', id: 'A' });
        const cached = await api.getProxiesMerged(raw());
        expect(cached.proxies.p).toEqual({ name: 'p', id: 'A' });
        expect(api.freshProxyRecords(cached)).not.toHaveProperty('p');
        expect(api.freshProxyRecords(cached).GLOBAL).toBeDefined();
    });

    it('tells when and under which snapshot the cache fetched the provider nodes it served, also after a failed read', async () => {
        let now = 1000;
        const time = vi.spyOn(performance, 'now').mockImplementation(() => now);
        try {
            const raw = () => ({ proxies: { GLOBAL: { name: 'GLOBAL', all: ['p'] } } });
            vi.stubGlobal('fetch', vi.fn()
                .mockResolvedValueOnce({ ok: true, json: async () => ({ providers: { p1: { proxies: [{ name: 'p', id: 'A' }] } } }) })
                .mockRejectedValue(new Error('down')));
            const fetchedUnder = api.providerSnapshot();
            const fetched = await api.getProxiesMerged(raw());
            expect(api.cachedProxyRecords(fetched)).toBeNull();
            now = 2000;
            const cached = await api.getProxiesMerged(raw());
            expect(api.cachedProxyRecords(cached)).toEqual({ records: { p: { name: 'p', id: 'A' } }, fetchedAt: 1000, snapshot: fetchedUnder });
            // A failed read hands over the same nodes: still the time and snapshot they were read under.
            api.expireProviderSnapshot();
            expect(api.providerSnapshot()).toBe(fetchedUnder + 1);
            now = 9000;
            const fallback = await api.getProxiesMerged(raw());
            expect(api.cachedProxyRecords(fallback)?.fetchedAt).toBe(1000);
            expect(api.cachedProxyRecords(fallback)?.snapshot).toBe(fetchedUnder);
        } finally {
            time.mockRestore();
        }
    });
});

describe('expireProviderSnapshot', () => {
    let api;
    beforeEach(async () => { api = await providerApi(); });
    afterEach(() => vi.unstubAllGlobals());
    const raw = () => ({ proxies: { GLOBAL: { name: 'GLOBAL', all: ['p'] } } });
    const reply = (/** @type {number} */ delay) => ({
        ok: true, json: async () => ({ providers: { p1: { proxies: [{ name: 'p', history: [{ delay }] }] } } }),
    });

    it('reads provider nodes again instead of serving the history a retest replaced', async () => {
        const fetchMock = vi.fn().mockResolvedValueOnce(reply(300)).mockResolvedValueOnce(reply(80));
        vi.stubGlobal('fetch', fetchMock);
        expect((await api.getProxiesMerged(raw())).proxies.p.history[0].delay).toBe(300);
        api.expireProviderSnapshot();
        const after = await api.getProxiesMerged(raw());
        expect(fetchMock).toHaveBeenCalledTimes(2);
        expect(after.proxies.p.history[0].delay).toBe(80);
        expect(api.freshProxyRecords(after)).toHaveProperty('p');
    });

    it('keeps a request begun before the retest out of the cache', async () => {
        /** @type {(value: any) => void} */
        let finishOld = () => {};
        const fetchMock = vi.fn()
            .mockImplementationOnce(() => new Promise((resolve) => { finishOld = resolve; }))
            .mockResolvedValueOnce(reply(80))
            .mockResolvedValueOnce(reply(90));
        vi.stubGlobal('fetch', fetchMock);
        const old = api.getProxiesMerged(raw());
        await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
        api.expireProviderSnapshot();
        const fresh = await api.getProxiesMerged(raw());
        finishOld(reply(300));
        // The caller already waiting gets the newer answer, not the history the retest replaced.
        expect((await old).proxies.p.history[0].delay).toBe(80);
        expect(fresh.proxies.p.history[0].delay).toBe(80);
        // The fresh answer is the cached one: the late old answer did not replace it.
        const cached = await api.getProxiesMerged(raw());
        expect(fetchMock).toHaveBeenCalledTimes(2);
        expect(cached.proxies.p.history[0].delay).toBe(80);
    });

    it('keeps the last-known-good provider nodes when the read after it fails', async () => {
        const fetchMock = vi.fn().mockResolvedValueOnce(reply(300)).mockRejectedValueOnce(new Error('down'));
        vi.stubGlobal('fetch', fetchMock);
        await api.getProxiesMerged(raw());
        api.expireProviderSnapshot();
        const first = await api.getProxiesMerged(raw());
        // The read whose request failed already gets the cached nodes, marked as cached.
        expect(first.proxies.p.history[0].delay).toBe(300);
        expect(api.freshProxyRecords(first)).not.toHaveProperty('p');
        // A read in between that needs no provider node does not throw them away.
        await api.getProxiesMerged({ proxies: { GLOBAL: { name: 'GLOBAL', all: [] } } });
        const after = await api.getProxiesMerged(raw());
        expect(fetchMock).toHaveBeenCalledTimes(2);
        expect(after.proxies.p.history[0].delay).toBe(300);
        expect(api.freshProxyRecords(after)).not.toHaveProperty('p');
    });

    it('keeps the last-known-good provider nodes across a second failure after the backoff', async () => {
        let now = 1000;
        const time = vi.spyOn(performance, 'now').mockImplementation(() => now);
        try {
            const fetchMock = vi.fn().mockResolvedValueOnce(reply(300)).mockRejectedValue(new Error('down'));
            vi.stubGlobal('fetch', fetchMock);
            await api.getProxiesMerged(raw());
            api.expireProviderSnapshot();
            expect((await api.getProxiesMerged(raw())).proxies.p.history[0].delay).toBe(300);
            // The failure backoff runs out and the provider read fails again.
            now += 6000;
            const again = await api.getProxiesMerged(raw());
            expect(fetchMock).toHaveBeenCalledTimes(3);
            expect(again.proxies.p.history[0].delay).toBe(300);
            expect(api.freshProxyRecords(again)).not.toHaveProperty('p');
        } finally {
            time.mockRestore();
        }
    });

    it('still hands over the last-known-good nodes when retests keep outdating the read', async () => {
        /** @type {Array<(value: any) => void>} */
        const finish = [];
        const fetchMock = vi.fn().mockResolvedValueOnce(reply(300))
            .mockImplementation(() => new Promise((resolve) => { finish.push(resolve); }));
        vi.stubGlobal('fetch', fetchMock);
        await api.getProxiesMerged(raw());
        api.expireProviderSnapshot();
        const read = api.getProxiesMerged(raw());
        // Every request it makes is outdated by another retest before it lands.
        for (let i = 0; i < 3; i++) {
            await vi.waitFor(() => expect(finish.length).toBe(i + 1));
            api.expireProviderSnapshot();
            finish[i](reply(90));
        }
        const merged = await read;
        expect(merged.proxies.p.history[0].delay).toBe(300);
        expect(api.freshProxyRecords(merged)).not.toHaveProperty('p');
    });

    it('reads again for a waiting caller when nothing newer is cached', async () => {
        /** @type {(value: any) => void} */
        let finishOld = () => {};
        const fetchMock = vi.fn()
            .mockImplementationOnce(() => new Promise((resolve) => { finishOld = resolve; }))
            .mockResolvedValueOnce(reply(80));
        vi.stubGlobal('fetch', fetchMock);
        const old = api.getProxiesMerged(raw());
        await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
        api.expireProviderSnapshot();
        finishOld(reply(300));
        expect((await old).proxies.p.history[0].delay).toBe(80);
        expect(fetchMock).toHaveBeenCalledTimes(2);
    });
});

describe('stripSpeedTestGroup', () => {
    it('refuses an ambiguous snapshot without removing a possibly user-owned group', () => {
        const data = { proxies: { [SPEED_TEST_GROUP]: { type: 'Selector', all: ['a'], hidden: true }, GLOBAL: { all: ['Proxy', SPEED_TEST_GROUP] }, Proxy: { all: ['a'] }, a: {} } };
        expect(() => stripSpeedTestGroup(data, null)).toThrow('Proxy configuration kept changing');
        expect(Object.keys(data.proxies)).toEqual([SPEED_TEST_GROUP, 'GLOBAL', 'Proxy', 'a']);
        expect(data.proxies.GLOBAL.all).toEqual(['Proxy', SPEED_TEST_GROUP]);
    });
    it('drops the hidden speed-test group and its GLOBAL entry', () => {
        const data = { proxies: { [SPEED_TEST_GROUP]: { all: ['a'], hidden: true }, GLOBAL: { all: ['Proxy', SPEED_TEST_GROUP] }, Proxy: { all: ['a'] }, a: {} } };
        stripSpeedTestGroup(data, true);
        expect(Object.keys(data.proxies)).toEqual(['GLOBAL', 'Proxy', 'a']);
        expect(data.proxies.GLOBAL.all).toEqual(['Proxy']);
    });
    it.each([true, null])('keeps a profile-owned node or visible group (ownership=%s)', (owned) => {
        const group = { proxies: { [SPEED_TEST_GROUP]: { all: ['a'], hidden: false }, GLOBAL: { all: [SPEED_TEST_GROUP] } } };
        stripSpeedTestGroup(group, owned);
        expect(group.proxies.GLOBAL.all).toEqual([SPEED_TEST_GROUP]);
        expect(group.proxies[SPEED_TEST_GROUP]).toBeDefined();
        const node = { proxies: { [SPEED_TEST_GROUP]: { type: 'Shadowsocks' }, GLOBAL: { all: [SPEED_TEST_GROUP] } } };
        stripSpeedTestGroup(node, owned);
        expect(node.proxies[SPEED_TEST_GROUP]).toBeDefined();
    });
    it('keeps a user-owned hidden group and its parent membership', () => {
        const data = { proxies: { [SPEED_TEST_GROUP]: { type: 'URLTest', all: ['a'], hidden: true }, GLOBAL: { all: [SPEED_TEST_GROUP] } } };
        stripSpeedTestGroup(data, false);
        expect(data.proxies[SPEED_TEST_GROUP]).toBeDefined();
        expect(data.proxies.GLOBAL.all).toEqual([SPEED_TEST_GROUP]);
    });
    it('leaves other bodies alone', () => {
        const data = { proxies: { GLOBAL: { all: ['Proxy'] } } };
        expect(stripSpeedTestGroup(data)).toBe(data);
        expect(stripSpeedTestGroup(null)).toBeNull();
    });
});
