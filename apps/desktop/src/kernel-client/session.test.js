import { afterEach, describe, expect, it, vi } from 'vitest';

const first = { port: 4551, secret: 'old-token' };
const second = { port: first.port, secret: 'new-token' };

afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    vi.resetModules();
});

describe('controller session lifetime', () => {
    it.each(['headers', 'error', 'body', 'error-body'])('retires pending %s on credential rotation', async stage => {
        const api = await import('../api.js');
        const pending = Promise.withResolvers();
        const read = vi.fn(() => pending.promise);
        const request = vi.fn(async () => {
            if (stage === 'body') return { ok: true, json: read };
            if (stage === 'error-body') return { ok: false, status: 404, text: read };
            return read();
        });
        vi.stubGlobal('fetch', request);
        api.replaceControllerSession(first);
        const old = api.getConnections();
        const rejected = expect(old).rejects.toBeInstanceOf(api.ProxyConfigurationPending);
        await vi.waitFor(() => expect(read).toHaveBeenCalledOnce());
        const [url, { headers, signal }] = request.mock.calls[0];
        expect(url).toBe('http://127.0.0.1:4551/connections');
        expect(headers.Authorization).toBe('Bearer old-token');
        const pass = api.getLatencyTestSignal();
        api.replaceControllerSession(second);
        expect(pass.aborted).toBe(true);
        expect(signal.aborted).toBe(true);
        await rejected;
        const frame = { connections: [] };
        request.mockResolvedValueOnce({ ok: true, json: async () => frame });
        expect(await api.getConnections()).toBe(frame);
        const next = request.mock.calls[1][1];
        expect(next.headers.Authorization).toBe('Bearer new-token');
        if (stage === 'error') pending.reject(new Error('Connection refused'));
        else pending.resolve({ ok: true });
        await Promise.resolve();
        expect(api.isCoreReachable()).toBe(true);
        api.replaceControllerSession(null);
        expect(next.signal.aborted).toBe(false);
    });

    it.each([null, { port: 0, secret: 'key' }, { port: 65536, secret: 'key' },
        { port: 123, secret: '' }, { port: 123, secret: 'bad\r\nheader' }])('parks without a valid controller %#', async controller => {
        const api = await import('../api.js');
        vi.stubGlobal('fetch', vi.fn());
        api.replaceControllerSession(controller);
        expect(api.isCoreReachable()).toBe(false);
        await expect(api.getConnections()).rejects.toBeInstanceOf(api.ApiError);
        await expect(api.getProxies()).rejects.toBeInstanceOf(api.ApiError);
        await expect(api.patchConfig({})).rejects.toBeInstanceOf(api.ApiError);
        expect(await api.testProxy('A')).toBe(-1);
        expect(fetch).not.toHaveBeenCalled();
    });

    it('does not retry a provider, group or independent delay read against another process', async () => {
        const api = await import('../api.js');
        api.replaceControllerSession(first);
        const read = vi.fn(() => new Promise(() => {}));
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: read })));
        const checks = [
            expect(api.getProxies()).rejects.toBeInstanceOf(api.ProxyConfigurationPending),
            expect(api.getProxiesMerged({ proxies: { group: { all: ['A'] } } })).rejects.toBeInstanceOf(api.ProxyConfigurationPending),
            expect(api.testProxy('A', 3000, undefined, { shared: false })).resolves.toBe(-1),
        ];
        await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(3));
        api.replaceControllerSession(second);
        await Promise.all(checks);
        expect(fetch).toHaveBeenCalledTimes(3);
        for (const [, init] of fetch.mock.calls) expect(init.signal.aborted).toBe(true);
    });

    it('retires prepared and queued choices and blocks writes without host authority', async () => {
        const api = await import('../api.js');
        vi.stubGlobal('fetch', vi.fn());
        api.replaceControllerSession(first);
        const paused = Promise.withResolvers();
        const prepare = vi.fn(() => paused.promise);
        const preparing = api.switchProxyResult('group', 'A', { prepare });
        const queued = api.switchProxyResult('group', 'B');
        await vi.waitFor(() => expect(prepare).toHaveBeenCalledOnce());
        api.replaceControllerSession(second, true);
        paused.resolve();
        for (const choice of [preparing, queued, api.switchProxyResult('GLOBAL', 'B')]) {
            await expect(choice).resolves.toMatchObject({ ok: false, reason: api.SWITCH_BUSY });
        }
        await expect(api.closeAllConnections()).rejects.toBeInstanceOf(api.ApiError);
        await expect(api.patchConfig({ mode: 'rule' })).rejects.toBeInstanceOf(api.ApiError);
        expect(fetch).not.toHaveBeenCalled();
    });
});
