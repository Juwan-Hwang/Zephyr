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
    it('does not infer optional routes before a current capability snapshot', async () => {
        const { supportsRead } = await import('./capabilities.js');
        for (const key of ['proxyProvidersApi', 'providerHealthcheck', 'delayAcceptsHttpUrl']) {
            expect(supportsRead(null, key)).toBe(false);
            expect(supportsRead({ runtimeUnconfirmed: true, caps: { [key]: true } }, key)).toBe(false);
        }
    });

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
        expect(await api.testProxy('A')).toBe(-1);
        expect(fetch).not.toHaveBeenCalled();
    });

    it('does not retry a provider, group or independent delay read against another process', async () => {
        const api = await import('../api.js');
        api.replaceControllerSession(first);
        const read = vi.fn(() => new Promise(() => {}));
        vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: read })));
        const mergedInput = { proxies: { group: { all: ['A'] } } };
        await expect(api.getProxiesMerged(mergedInput)).resolves.toBe(mergedInput);
        const checks = [
            expect(api.getProxies()).rejects.toBeInstanceOf(api.ProxyConfigurationPending),
            expect(api.testProxy('A', 3000, undefined, { shared: false })).resolves.toBe(-1),
        ];
        await vi.waitFor(() => expect(read).toHaveBeenCalledTimes(2));
        api.replaceControllerSession(second);
        await Promise.all(checks);
        expect(fetch).toHaveBeenCalledTimes(2);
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
        expect(fetch).not.toHaveBeenCalled();
    });
});

function snapshot(instance = 3, apply = 0, controller = second) {
    return {
        info: {
            kind: 'sing-box', native: false, runtimeUnconfirmed: false,
            run: { session: 'local', instance, apply },
            caps: { kind: 'sing-box', control: 'ClashSingBox' },
            evidence: { level: 'managed_ready' },
        },
        facts: { mode: { source: 'kernel', value: 'rule' } },
        controller,
    };
}

async function setup(invoke) {
    vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
    vi.stubGlobal('fetch', vi.fn(async () => new Response('{"connections":[]}')));
    return import('../kernel-client.js');
}

describe('authorized session readback', () => {
    it('binds undo to the exact live run, retaining the transport on cancellation', async () => {
        const current = snapshot();
        current.info.canUndoSwitch = true;
        const blocked = { status: 'blocked', reason: { state: 'cancelled' } };
        const restored = snapshot(5, 0, first);
        const invoke = vi.fn().mockResolvedValueOnce(current).mockRejectedValueOnce(blocked)
            .mockResolvedValueOnce(restored.info.run).mockResolvedValueOnce(restored);
        const client = await setup(invoke);
        const original = await client.refreshKernelSession();
        const run = original.info.run;
        await expect(client.undoKernelSwitch({ ...run, apply: 1 })).rejects.toThrow('Stale');
        await expect(client.undoKernelSwitch(run)).rejects.toBe(blocked);
        expect(client.currentKernelSession()).toBe(original);
        expect(await client.undoKernelSwitch({ ...run, target: 'foreign' })).toBe(true);
        expect(client.currentKernelSession().info.run).toEqual(restored.info.run);
        expect(invoke.mock.calls.slice(1, 3)).toEqual([
            ['undo_kernel_switch', { run }], ['undo_kernel_switch', { run }],
        ]);
        await expect(client.undoKernelSwitch(run)).rejects.toThrow('Stale');
        expect(invoke).toHaveBeenCalledTimes(4);
    });

    it('ignores an undo receipt that arrives after another handoff', async () => {
        const current = snapshot();
        current.info.canUndoSwitch = true;
        const late = Promise.withResolvers();
        const invoke = vi.fn().mockResolvedValueOnce(current).mockReturnValueOnce(late.promise).mockResolvedValueOnce(snapshot(7));
        const client = await setup(invoke);
        const original = await client.refreshKernelSession();
        const undo = client.undoKernelSwitch(original.info.run);
        const latest = await client.refreshKernelSession();
        late.resolve(snapshot(5).info.run);
        expect(await undo).toBe(false);
        expect(client.currentKernelSession()).toBe(latest);
        expect(invoke).toHaveBeenCalledTimes(3);
    });

    it.each([true, false])('ignores a superseded IPC completion (failed=%s)', async failed => {
        const pending = Promise.withResolvers();
        const invoke = vi.fn().mockReturnValueOnce(pending.promise).mockResolvedValueOnce(snapshot());
        const client = await setup(invoke);
        const late = client.refreshKernelSession();
        const current = await client.refreshKernelSession();
        expect(current.info.run).toEqual(snapshot().info.run);
        expect(current.facts).toEqual(snapshot().facts);
        if (failed) pending.reject('denied');
        else pending.resolve(snapshot(1, 0, first));
        expect(await late).toBeNull();
        expect(client.currentKernelSession()).toBe(current);
        await client.getConnections();
        expect(fetch.mock.calls[0][1].headers.Authorization).toBe('Bearer new-token');
        const { appStore } = await import('../ui/state.js');
        expect(appStore.get('kernel')).toBe('sing-box');
        expect(JSON.stringify([current, appStore.get()])).not.toContain('new-token');
    });

    it('keeps the same stream on a metadata refresh but replaces equal-port credentials', async () => {
        const invoke = vi.fn().mockResolvedValueOnce(snapshot(1, 0, first))
            .mockResolvedValueOnce(snapshot(1, 0, first)).mockResolvedValueOnce(snapshot(1));
        const client = await setup(invoke);
        const api = await import('../api.js');
        await client.refreshKernelSession();
        const pass = api.getLatencyTestSignal();
        await client.refreshKernelSession();
        expect(pass.aborted).toBe(false);
        await client.refreshKernelSession();
        expect(pass.aborted).toBe(true);
        await client.getConnections();
        expect(fetch.mock.calls[0][1].headers.Authorization).toBe('Bearer new-token');
    });

    it('does not let a late receipt displace a newer session or authorize an earlier apply', async () => {
        const receipt = { status: 'observing', run: snapshot(4, 3).info.run };
        const older = { status: 'rolled_back', run: snapshot(3).info.run };
        const invoke = vi.fn().mockResolvedValueOnce(receipt).mockResolvedValueOnce(snapshot(4, 1))
            .mockResolvedValueOnce(snapshot(5)).mockResolvedValueOnce(older);
        const client = await setup(invoke);
        expect(await client.switchKernel('plan')).toBe(receipt);
        expect(client.currentKernelSession()).toBeNull();
        await expect(client.getConnections()).rejects.toThrow('unavailable');
        const current = await client.refreshKernelSession();
        expect(current.info.run.instance).toBe(5);
        expect(await client.activateNativeKernel('old')).toBe(older);
        expect(client.currentKernelSession()).toBe(current);
        expect(invoke).toHaveBeenCalledTimes(4);
    });

    it('does not invalidate traffic on blocked consent but parks on native success', async () => {
        const native = snapshot(4, 0, null);
        Object.assign(native.info, { native: true, caps: null, evidence: { level: 'process_only' } });
        const blocked = { status: 'blocked', reason: { state: 'cancelled' } };
        const invoke = vi.fn().mockResolvedValueOnce(snapshot()).mockRejectedValueOnce(blocked)
            .mockResolvedValueOnce({ status: 'observing', run: native.info.run }).mockResolvedValueOnce(native);
        const client = await setup(invoke);
        const previous = await client.refreshKernelSession();
        await expect(client.activateNativeKernel('denied')).rejects.toBe(blocked);
        expect(client.currentKernelSession()).toBe(previous);
        await client.activateNativeKernel('granted');
        expect(client.currentKernelSession().info.native).toBe(true);
        await expect(client.getConnections()).rejects.toThrow('unavailable');
        expect(fetch).not.toHaveBeenCalled();
    });

    it('bounds startup lock contention and fails closed on stalled IPC', async () => {
        vi.useFakeTimers();
        const invoke = vi.fn().mockRejectedValue('busy').mockRejectedValueOnce('busy').mockResolvedValueOnce(snapshot());
        const client = await setup(invoke);
        const success = client.refreshKernelSession();
        await vi.advanceTimersByTimeAsync(100);
        expect((await success).info.kind).toBe('sing-box');
        const denied = client.refreshKernelSession();
        await vi.advanceTimersByTimeAsync(1000);
        expect(await denied).toBeNull();
        expect(invoke).toHaveBeenCalledTimes(6);
        invoke.mockReturnValueOnce(new Promise(() => {}));
        const stalled = client.refreshKernelSession();
        await vi.advanceTimersByTimeAsync(3001);
        expect(await stalled).toBeNull();
        expect(client.currentKernelSession()).toBeNull();
        await expect(client.getConnections()).rejects.toThrow('unavailable');
    });

    it.each(['foreign', 'malformed', 'unconfirmed', 'stopped', 'native', 'unrecognized'])('refuses %s authority', async kind => {
        const bad = snapshot(6);
        if (kind === 'foreign') bad.info.run.session = 'foreign';
        if (kind === 'malformed') bad.info.run.instance = Number.MAX_SAFE_INTEGER + 1;
        if (kind === 'unconfirmed') bad.info.runtimeUnconfirmed = true;
        if (kind === 'stopped') bad.info.run = null;
        if (kind === 'native') bad.info.native = true;
        if (kind === 'unrecognized') bad.info.caps.control = 'None';
        const client = await setup(vi.fn().mockResolvedValueOnce(snapshot()).mockResolvedValueOnce(bad));
        await client.refreshKernelSession();
        expect(await client.refreshKernelSession()).toBeNull();
        await expect(client.getConnections()).rejects.toThrow('unavailable');
        expect(fetch).not.toHaveBeenCalled();
    });
});

describe('managed controller fixtures shared with Rust', () => {
    it('omits compatibility listener values while keeping separately observed facts', async () => {
        const { default: configs } = await import('../../../../crates/kernel/tests/control/sing-box/configs.json');
        const current = snapshot();
        current.facts.endpoint = { source: 'observed', value: { port: 1080, scheme: 'socks5h' } };
        const client = await setup(vi.fn().mockResolvedValueOnce(current));
        await client.refreshKernelSession();
        const response = { ...configs, mode: 'Global' };
        fetch.mockResolvedValueOnce({ ok: true, json: async () => response });
        const data = await client.getConfig();
        expect(data.mode).toBe('global');
        for (const field of ['port', 'mixed-port', 'socks-port', 'tun', 'allow-lan']) expect(data).not.toHaveProperty(field);
        expect(response['mixed-port']).toBe(0);
        expect(response.mode).toBe('Global');
        expect(client.currentKernelSession().facts.endpoint).toEqual(current.facts.endpoint);
        fetch.mockResolvedValueOnce({ ok: true, json: async () => ({ mode: 'Other' }) });
        expect(await client.getConfig()).not.toHaveProperty('mode');
    });

    it('excludes synthetic or invalid GLOBAL without changing a real manual group', async () => {
        const { default: synthetic } = await import('../../../../crates/kernel/tests/control/sing-box/synthetic_global.json');
        const { default: real } = await import('../../../../crates/kernel/tests/control/sing-box/proxy_global.json');
        const client = await setup(vi.fn().mockResolvedValueOnce(snapshot()).mockResolvedValue(1));
        await client.refreshKernelSession();
        for (const group of [synthetic, { ...real, all: ['DIRECT'] }, real]) {
            const proxies = { GLOBAL: group, leaf: {} };
            fetch.mockResolvedValueOnce({ ok: true, json: async () => ({ proxies }) });
            const data = await client.getProxies();
            expect(data.proxies.leaf).toBe(proxies.leaf);
            expect(data.proxies.GLOBAL).toBe(group === real ? real : undefined);
            expect(proxies.GLOBAL).toBe(group);
            fetch.mockResolvedValueOnce({ ok: true, json: async () => group });
            const record = client.getProxyRecord('GLOBAL');
            if (group === real) await expect(record).resolves.toBe(real);
            else await expect(record).rejects.toMatchObject({ status: 404 });
        }
    });

    it('never wakes a federated helper for a delay or provider health probe', async () => {
        const active = snapshot();
        Object.assign(active.info, { kind: 'mihomo', federated: true, evidence: { level: 'applied' },
            caps: { kind: 'mihomo', control: 'ClashMihomo', providerHealthcheck: true, delayAcceptsHttpUrl: true } });
        const client = await setup(vi.fn().mockResolvedValueOnce(active));
        await client.refreshKernelSession();
        expect(await client.testProxy('A')).toBe(-1);
        expect(fetch).not.toHaveBeenCalled();
    });

    it('resolves the saved HTTP address per run while keeping explicit comparisons exact', async () => {
        const managed = snapshot();
        managed.info.caps.delayAcceptsHttpUrl = false;
        const ordinary = snapshot(4);
        Object.assign(ordinary.info, { kind: 'mihomo', evidence: { level: 'applied' },
            caps: { kind: 'mihomo', control: 'ClashMihomo', delayAcceptsHttpUrl: true } });
        const client = await setup(vi.fn().mockResolvedValueOnce(managed).mockResolvedValueOnce(ordinary));
        const api = await import('../api.js');
        api.setLatencyTestUrl('http://local.invalid/ping');
        await client.refreshKernelSession();
        expect(api.getLatencyTestUrl()).toBe(api.DEFAULT_LATENCY_TEST_URL);
        fetch.mockResolvedValueOnce(new Response('{"delay":5}'));
        expect(await client.testProxy('A')).toBe(5);
        expect(new URL(fetch.mock.calls[0][0]).searchParams.get('url')).toBe(api.DEFAULT_LATENCY_TEST_URL);
        await client.refreshKernelSession();
        expect(api.getLatencyTestUrl()).toBe('http://local.invalid/ping');
    });

    it('does not discover missing provider nodes when health checks are unavailable', async () => {
        const current = snapshot();
        Object.assign(current.info.caps, { proxyProvidersApi: true, providerHealthcheck: false });
        const client = await setup(vi.fn().mockResolvedValueOnce(current));
        await client.refreshKernelSession();
        fetch.mockResolvedValueOnce(new Response('', { status: 404 }));
        expect(await client.testProxy('A')).toBe(-1);
        expect(fetch).toHaveBeenCalledOnce();
    });

    it('never queries unsupported provider routes or measures a different latency URL', async () => {
        const client = await setup(vi.fn().mockResolvedValueOnce(snapshot()).mockResolvedValue(1));
        await client.refreshKernelSession();
        expect(await client.getProxyProviders()).toEqual({ providers: {} });
        const probe = url => client.testProxy('A', 1000, undefined, { url });
        expect(await probe('http://local.invalid')).toBe(-1);
        expect(fetch).not.toHaveBeenCalled();
        fetch.mockResolvedValueOnce(new Response('', { status: 404 }));
        expect(await probe('https://local.invalid')).toBe(-1);
        expect(fetch).toHaveBeenCalledOnce();
        expect(new URL(fetch.mock.calls[0][0]).searchParams.get('url')).toBe('https://local.invalid');
    });
});

describe('resume invalidation', () => {
    function ordinary(instance, apply) {
        const result = snapshot(instance, apply);
        result.activeConfig = 'confirmed.yaml';
        const kind = 'mihomo';
        Object.assign(result.info, { kind, caps: { kind, control: 'ClashMihomo' }, evidence: { level: 'applied' } });
        return result;
    }

    it('restores only the authorized profile and rechecks ownership after asynchronous work', async () => {
        const previous = ordinary(3, 1);
        const invoke = vi.fn().mockResolvedValueOnce(previous).mockResolvedValueOnce(ordinary(3, 2));
        const client = await setup(invoke);
        const run = { ...previous.info.run, activeConfig: 'injected.yaml', ...first };
        const session = await client.resumedSession(run);
        expect(session.activeConfig).toBe('confirmed.yaml');
        expect(client.ownsResume(run)).toBe(true);
        await client.getConnections();
        expect(fetch.mock.calls[0][1].headers.Authorization).toBe('Bearer new-token');
        await client.refreshKernelSession();
        expect(client.ownsResume(run)).toBe(false);
    });

    it('does not run ordinary recovery for an extension or an old or missing generation', async () => {
        const invoke = vi.fn().mockResolvedValueOnce(snapshot()).mockResolvedValue(ordinary(4, 2));
        const client = await setup(invoke);
        for (const run of [snapshot().info.run, null, ordinary(4, 1).info.run, ordinary(3, 2).info.run]) {
            expect(await client.resumedSession(run)).toBeNull();
        }
        expect(client.currentKernelSession().info.run).toEqual(ordinary(4, 2).info.run);
    });
});

describe('host invalidations and heartbeat reconciliation', () => {
    it('reuses an ordinary startup connection while filling in its run identity', async () => {
        const result = snapshot();
        const kind = 'mihomo';
        Object.assign(result.info, { kind, caps: { kind, control: 'ClashMihomo' }, evidence: { level: 'applied' } });
        const invoke = vi.fn().mockResolvedValue(result);
        const client = await setup(invoke);
        const api = await import('../api.js');
        api.replaceControllerSession(second);
        const pass = api.getLatencyTestSignal();
        const hint = { state: 'active', run: result.info.run };
        await client.reconcileKernelSession('heartbeat', hint);
        expect(client.ownsResume(hint.run)).toBe(true);
        await client.reconcileKernelSession('heartbeat', hint);
        expect(invoke).toHaveBeenCalledOnce();
        expect(pass.aborted).toBe(false);
    });

    it('ignores busy, foreign, retired, helper and unchanged hints and reads a missed apply exactly once', async () => {
        const invoke = vi.fn().mockResolvedValueOnce(snapshot(3, 2, first)).mockResolvedValue(snapshot(3, 3));
        const client = await setup(invoke);
        const { info } = await client.refreshKernelSession();
        const api = await import('../api.js');
        const pass = api.getLatencyTestSignal();
        for (const run of [info.run, snapshot(3, 1).info.run, { ...info.run, session: 'foreign' }, null]) {
            await client.reconcileKernelSession('heartbeat', { state: 'active', run });
        }
        await client.reconcileKernelSession('heartbeat', null);
        await client.reconcileKernelSession('kernel-exited', { owner: { role: 'helper', run: info.run } });
        await client.reconcileKernelSession('kernel-exited', { owner: { role: 'primary', run: snapshot(2).info.run } });
        await client.reconcileKernelSession('kernel-transition', { run: snapshot(1).info.run, status: 'rolled_back' });
        expect(invoke).toHaveBeenCalledOnce();
        expect(pass.aborted).toBe(false);
        const hint = { state: 'active', run: snapshot(3, 3).info.run, controller: first };
        await Promise.all([client.reconcileKernelSession('heartbeat', hint), client.reconcileKernelSession('heartbeat', hint)]);
        expect(invoke).toHaveBeenCalledTimes(2);
        expect(pass.aborted).toBe(true);
        await client.getConnections();
        expect(fetch.mock.calls[0][1].headers.Authorization).toBe('Bearer new-token');
    });

    it('parks on a primary exit before IPC and accepts only the verified rollback run', async () => {
        const lost = Promise.withResolvers();
        const restored = { ...snapshot(5), activeConfig: 'original.yaml' };
        const invoke = vi.fn().mockResolvedValueOnce(snapshot(3, 0, first))
            .mockReturnValueOnce(lost.promise).mockResolvedValueOnce(restored);
        const client = await setup(invoke);
        const { info } = await client.refreshKernelSession();
        const { Bus, Events } = await import('../ui/events.js');
        const restarted = vi.fn();
        Bus.on(Events.CORE_RESTARTED, restarted);
        const exit = client.reconcileKernelSession('kernel-exited', { owner: { role: 'primary', run: info.run } });
        await expect(client.getConnections()).rejects.toThrow('unavailable');
        expect(fetch).not.toHaveBeenCalled();
        await client.reconcileKernelSession('kernel-transition', {
            run: info.run, status: 'rolled_back', controller: first, activeConfig: 'unexpected.yaml',
        });
        lost.resolve(snapshot(3, 0, first));
        await exit;
        expect(restarted).toHaveBeenCalledExactlyOnceWith({
            activeConfig: 'original.yaml', trafficUpdated: true, prepared: true, dnsOverlay: null,
        });
        expect(client.currentKernelSession().info.run).toEqual(restored.info.run);
        await client.getConnections();
        expect(fetch.mock.calls[0][1].headers.Authorization).toBe('Bearer new-token');
    });

    it('revokes a lost privileged owner before rereading and ignores a delayed revocation on a reused port', async () => {
        const pending = Promise.withResolvers();
        const invoke = vi.fn().mockResolvedValueOnce(snapshot(3, 1, first)).mockReturnValueOnce(pending.promise);
        const client = await setup(invoke);
        const { info } = await client.refreshKernelSession();
        const api = await import('../api.js');
        const pass = api.getLatencyTestSignal();
        const hint = { state: 'revoked', run: info.run };
        const refresh = client.reconcileKernelSession('heartbeat', hint);
        expect(pass.aborted).toBe(true);
        await expect(client.getConnections()).rejects.toThrow('unavailable');
        expect(fetch).not.toHaveBeenCalled();
        pending.resolve(snapshot(4, 1, second));
        await refresh;
        await client.reconcileKernelSession('heartbeat', hint);
        await client.reconcileKernelSession('heartbeat', { state: 'revoked', run: snapshot(4, 0).info.run });
        expect(invoke).toHaveBeenCalledTimes(2);
        await client.getConnections();
        expect(fetch.mock.calls[0][1].headers.Authorization).toBe('Bearer new-token');
    });

    it('closes a missed stop without polling a stopped session for credentials', async () => {
        const stopped = snapshot(3, 0, null);
        Object.assign(stopped.info, { run: null, evidence: { level: 'stopped' } });
        const invoke = vi.fn().mockResolvedValueOnce(snapshot()).mockResolvedValue(stopped);
        const client = await setup(invoke);
        await client.refreshKernelSession();
        for (let i = 0; i < 3; i++) await client.reconcileKernelSession('heartbeat', { state: 'stopped' });
        expect(invoke).toHaveBeenCalledTimes(2);
        expect(client.currentKernelSession().info.run).toBeNull();
        await expect(client.getConnections()).rejects.toThrow('unavailable');
    });
});

describe('ordinary start receipt', () => {
    function ordinary(instance) {
        const result = snapshot(instance);
        const kind = 'mihomo';
        Object.assign(result.info, { kind, caps: { kind, control: 'ClashMihomo' }, evidence: { level: 'applied' } });
        result.activeConfig = 'verified.yaml';
        return result;
    }

    it.each(['managed_ready', 'routed_ready'])('requires a matching managed startup receipt for %s', async level => {
        const live = snapshot(8);
        live.activeConfig = 'verified.yaml';
        if (level === 'routed_ready') {
            live.controller = null;
            live.info.kind = 'example';
            live.info.caps = { kind: 'example', control: 'LocalRpc' };
            live.info.evidence = { level };
        }
        const invoke = vi.fn().mockResolvedValue(live);
        await setup(invoke);
        const api = await import('../api.js');
        const run = live.info.run;
        await expect(api.attachStartedCore({ run })).rejects.toThrow('no longer confirmed');
        await expect(api.attachStartedCore({ run, managed: true })).resolves.toMatchObject({
            run, managed: true, active_config: 'verified.yaml', kernel: live.info.kind,
        });
        await expect(api.attachStartedCore({ run: ordinary(7).info.run, managed: true })).rejects.toThrow('no longer confirmed');
        expect(fetch).not.toHaveBeenCalled();
    });

    it('sends the approved run and profile without adopting a retired edit', async () => {
        const live = ordinary(8);
        const invoke = vi.fn().mockResolvedValueOnce(live).mockResolvedValue({ hot_reload_success: false });
        const client = await setup(invoke);
        const api = await import('../api.js');
        const patch = { 'allow-lan': false };
        await expect(api.invoke('update_config', { patch })).rejects.toThrow('unavailable');
        await client.refreshKernelSession();
        for (const run of [null, {}, ordinary(7).info.run, { ...live.info.run, apply: 1 }]) {
            await expect(api.invoke('update_config', { patch, run })).rejects.toThrow('unavailable');
        }
        expect(invoke).toHaveBeenCalledOnce();
        await api.invoke('update_config', { patch });
        expect(invoke).toHaveBeenLastCalledWith('update_config', { patch, run: live.info.run, expectProfile: 'verified.yaml' });
        await api.invoke('update_config', { patch, expectProfile: '' });
        expect(invoke).toHaveBeenLastCalledWith('update_config', { patch, run: live.info.run, expectProfile: '' });
    });

    it.each([snapshot(), { ...ordinary(8), info: { ...ordinary(8).info, federated: true } }])(
        'refuses unpaired profile edits outside an ordinary session %#', async live => {
            const invoke = vi.fn().mockResolvedValueOnce(live);
            const client = await setup(invoke);
            const api = await import('../api.js');
            await client.refreshKernelSession();
            await expect(api.invoke('update_config', { patch: {} })).rejects.toThrow('unavailable');
            expect(invoke).toHaveBeenCalledOnce();
            expect(fetch).not.toHaveBeenCalled();
        });

    it('carries the pre-grant run and stop count across the final Linux TUN restart IPC', async () => {
        const live = ordinary(8);
        const invoke = vi.fn().mockResolvedValueOnce(live).mockRejectedValueOnce('TUN_RECORD_RETIRED').mockResolvedValueOnce(ordinary(9));
        const client = await setup(invoke);
        await client.refreshKernelSession();
        const tunRetry = { run: live.info.run, stops: 12 };
        await expect(client.restartCore('stale.yaml', ['stale'], tunRetry)).rejects.toBe('TUN_RECORD_RETIRED');
        expect(invoke).toHaveBeenNthCalledWith(2, 'start_core', { configPath: '', customArgs: [], force: true, tunRetry });
        expect(client.currentKernelSession()?.info.run).toEqual(ordinary(9).info.run);
    });

    it('distinguishes a user restart from a forced background restart', async () => {
        const live = ordinary(8);
        const invoke = vi.fn().mockRejectedValueOnce('stopped').mockResolvedValueOnce(live)
            .mockResolvedValueOnce({ run: live.info.run }).mockResolvedValueOnce(live);
        const client = await setup(invoke);
        const request = { configPath: 'verified.yaml', customArgs: [], force: true };
        await expect(client.restartCore('verified.yaml')).rejects.toBe('stopped');
        expect(invoke).toHaveBeenNthCalledWith(1, 'start_core', request);
        await client.restartCore('verified.yaml', [], undefined, true);
        expect(invoke).toHaveBeenNthCalledWith(3, 'start_core', { ...request, explicitStart: true });
    });

    it('reports only authorized profile data after restart and retires the old controller', async () => {
        const result = ordinary(8);
        const receipt = { run: result.info.run, active_config: 'wrong.yaml', ...first };
        const invoke = vi.fn().mockResolvedValueOnce(receipt).mockResolvedValueOnce(result);
        const client = await setup(invoke);
        const { Bus, Events } = await import('../ui/events.js');
        const listener = vi.fn();
        Bus.on(Events.CORE_RESTARTED, listener);
        expect(await client.restartCore('requested.yaml')).toEqual({
            kernel: 'mihomo', run: result.info.run, active_config: 'verified.yaml',
            already_running: false, prism_already_applied: false,
        });
        expect(listener).toHaveBeenCalledExactlyOnceWith({ activeConfig: 'verified.yaml', trafficUpdated: true });
        await client.getConnections();
        expect(fetch.mock.calls[0][1].headers.Authorization).toBe('Bearer new-token');
    });

    it.each([
        ['prism_rebuild', { hot_reload_success: true }],
        ['prism_apply', { status: { hot_reload_success: true } }],
        ['apply_runtime_dns', 'confirmed'],
        ['update_config', { hot_reload_success: true }],
        ['override_set_content', { configModified: true, reloaded: true }],
        ['override_apply_all', [{ success: false }, { configModified: true, reloaded: true }]],
    ])('reads the approved apply before %s returns to selection recovery', async (command, reply) => {
        const previous = ordinary(8);
        const next = ordinary(8);
        next.info.run.apply++;
        const invoke = vi.fn().mockResolvedValueOnce(previous).mockResolvedValueOnce(reply)
            .mockResolvedValueOnce(next).mockResolvedValueOnce(false);
        const client = await setup(invoke);
        const api = await import('../api.js');
        await client.refreshKernelSession();
        const process = api.coreReplacements();
        const pass = api.getLatencyTestSignal();
        expect(await api.invoke(command)).toBe(reply);
        expect(api.coreReplacements()).toBe(process);
        expect(pass.aborted).toBe(true);
        expect(api.ownsWriteRun(previous.info.run)).toBe(false);
        expect(api.ownsWriteRun(next.info.run)).toBe(true);
        expect((await api.switchProxyResult('GLOBAL', 'B')).ok).toBe(true);
        expect(invoke).toHaveBeenLastCalledWith('switch_global_node', { name: 'B', run: next.info.run });
    });

    it.each([
        ['apply_runtime_dns', 'unchanged'],
        ['prism_rebuild', { hot_reload_success: false }],
        ['update_config', { hot_reload_success: false, reload_unconfirmed: false }],
        ['override_apply_all', [{ configModified: true, reloaded: false }]],
        ['override_set_content', { configModified: true }],
    ])('preserves the session when %s saves without delivery or is rejected', async (command, reply) => {
        const invoke = vi.fn().mockResolvedValueOnce(ordinary(8)).mockResolvedValueOnce(reply);
        const client = await setup(invoke);
        const api = await import('../api.js');
        const previous = await client.refreshKernelSession();
        await api.invoke(command);
        expect(client.currentKernelSession()).toBe(previous);
        expect(invoke).toHaveBeenCalledTimes(2);
    });

    it.each([
        ['update_config', { reload_unconfirmed: true, hot_reload_success: false }],
        ['prism_apply', { hot_reload_uncertain: true, status: { hot_reload_success: true } }],
        ['override_refresh_remote', { reloaded: false, reloadUncertain: true }],
        ['override_apply_all', [{ reloaded: true }, { reloadUncertain: true }]],
    ])('parks before reading an uncertain %s outcome', async (command, reply) => {
        const pending = Promise.withResolvers();
        const invoke = vi.fn().mockResolvedValueOnce(ordinary(8)).mockResolvedValueOnce(reply)
            .mockReturnValueOnce(pending.promise);
        const client = await setup(invoke);
        const api = await import('../api.js');
        await client.refreshKernelSession();
        const pass = api.getLatencyTestSignal();
        const result = api.invoke(command);
        await vi.waitFor(() => expect(invoke).toHaveBeenCalledTimes(3));
        expect(api.bundledWriteRun()).toBeNull();
        expect(pass.aborted).toBe(true);
        const next = ordinary(8);
        next.info.run.apply++;
        pending.resolve(next);
        expect(await result).toBe(reply);
        expect(api.bundledWriteRun()).toEqual(next.info.run);
    });

    it.each(['unsent', 'rejected'])('preserves the current session on a %s DNS write', async delivery => {
        const invoke = vi.fn().mockResolvedValueOnce(ordinary(8)).mockRejectedValueOnce({ delivery, message: 'DNS failed' });
        const client = await setup(invoke);
        const api = await import('../api.js');
        const previous = await client.refreshKernelSession();
        await expect(api.invoke('apply_runtime_dns')).rejects.toThrow('DNS failed');
        expect(client.currentKernelSession()).toBe(previous);
        expect(invoke).toHaveBeenCalledTimes(2);
    });

    it.each([{ delivery: 'unknown', message: 'DNS failed' }, new Error('DNS failed')])(
        'parks the submitting session on an uncertain DNS error without an event', async failure => {
            const read = Promise.withResolvers();
            const invoke = vi.fn().mockResolvedValueOnce(ordinary(8)).mockRejectedValueOnce(failure)
                .mockReturnValueOnce(read.promise);
            const client = await setup(invoke);
            const api = await import('../api.js');
            await client.refreshKernelSession();
            const pass = api.getLatencyTestSignal();
            const failed = expect(api.invoke('apply_runtime_dns')).rejects.toThrow('DNS failed');
            await vi.waitFor(() => expect(invoke).toHaveBeenCalledTimes(3));
            expect(api.bundledWriteRun()).toBeNull();
            expect(pass.aborted).toBe(true);
            const next = ordinary(8);
            next.info.run.apply++;
            read.resolve(next);
            await failed;
            expect(api.bundledWriteRun()).toEqual(next.info.run);
        },
    );

    it('leaves a newer apply in place when a DNS error arrives late', async () => {
        const reply = Promise.withResolvers();
        const next = ordinary(8);
        next.info.run.apply++;
        const invoke = vi.fn().mockResolvedValueOnce(ordinary(8)).mockReturnValueOnce(reply.promise).mockResolvedValueOnce(next);
        const client = await setup(invoke);
        const api = await import('../api.js');
        await client.refreshKernelSession();
        const failed = expect(api.invoke('apply_runtime_dns')).rejects.toThrow('DNS failed');
        const current = await client.refreshKernelSession();
        reply.reject({ delivery: 'unknown', message: 'DNS failed' });
        await failed;
        expect(client.currentKernelSession()).toBe(current);
        expect(api.bundledWriteRun()).toEqual(next.info.run);
        expect(invoke).toHaveBeenCalledTimes(3);
    });

    it('ignores an uncertain response after a newer apply took ownership', async () => {
        const pending = Promise.withResolvers();
        const next = ordinary(8);
        next.info.run.apply++;
        const invoke = vi.fn().mockResolvedValueOnce(ordinary(8)).mockReturnValueOnce(pending.promise)
            .mockResolvedValueOnce(next);
        const client = await setup(invoke);
        const api = await import('../api.js');
        await client.refreshKernelSession();
        const old = api.invoke('override_apply_all');
        const current = await client.refreshKernelSession();
        pending.resolve([{ reloadUncertain: true }]);
        await old;
        expect(client.currentKernelSession()).toBe(current);
        expect(api.bundledWriteRun()).toEqual(next.info.run);
        expect(invoke).toHaveBeenCalledTimes(3);
    });

    it('refuses a delayed start after a newer process has taken the same controller', async () => {
        const live = ordinary(9);
        const invoke = vi.fn().mockResolvedValueOnce(live);
        const client = await setup(invoke);
        const { attachStartedCore } = await import('../api.js');
        await expect(attachStartedCore({ run: ordinary(8).info.run })).rejects.toThrow('no longer confirmed');
        const current = client.currentKernelSession();
        expect(client.ownsResume(live.info.run)).toBe(true);
        await expect(attachStartedCore({ run: ordinary(7).info.run })).rejects.toThrow('no longer confirmed');
        expect(client.currentKernelSession()).toBe(current);
        expect(invoke).toHaveBeenCalledOnce();
    });

    it('parks on the old exit without requesting credentials during a frontend restart', async () => {
        const start = Promise.withResolvers();
        const next = ordinary(9);
        const invoke = vi.fn().mockResolvedValueOnce(ordinary(8)).mockReturnValueOnce(start.promise)
            .mockResolvedValueOnce(next);
        const client = await setup(invoke);
        const { info } = await client.refreshKernelSession();
        const pending = client.restartCore('verified.yaml');
        await client.reconcileKernelSession('kernel-exited', { owner: { role: 'primary', run: info.run } });
        await expect(client.getConnections()).rejects.toThrow('unavailable');
        expect(await client.resumedSession(info.run)).toBeNull();
        expect(invoke).toHaveBeenCalledTimes(2);
        start.resolve({ run: next.info.run });
        await expect(pending).resolves.toMatchObject({ run: next.info.run });
        expect(client.ownsResume(next.info.run)).toBe(true);
    });

    it('ignores retired events while reading the same-port launch receipt outside restartCore', async () => {
        const read = Promise.withResolvers();
        const next = ordinary(9);
        const invoke = vi.fn().mockResolvedValueOnce(ordinary(8)).mockReturnValueOnce(read.promise);
        const client = await setup(invoke);
        const { info } = await client.refreshKernelSession();
        const { attachStartedCore } = await import('../api.js');
        const pending = attachStartedCore({ run: next.info.run });
        await client.reconcileKernelSession('kernel-exited', { owner: { role: 'primary', run: info.run } });
        await client.reconcileKernelSession('kernel-transition', { status: 'rolled_back', run: info.run });
        await client.reconcileKernelSession('kernel-transition', { status: 'recovery_failed' });
        expect(await client.resumedSession(info.run)).toBeNull();
        expect(invoke).toHaveBeenCalledTimes(2);
        read.resolve(next);
        await expect(pending).resolves.toMatchObject({ run: next.info.run });
        expect(client.ownsResume(next.info.run)).toBe(true);
    });
});
