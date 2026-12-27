import { afterEach, expect, it, vi } from 'vitest';

const run = { session: 'local', instance: 2, apply: 3 };
const saved = { status: 'saved' };
function live(current = run, kind = 'mihomo') {
    return {
        info: {
            kind: 'mihomo', native: false, runtimeUnconfirmed: false, run: current,
            default: { kind, flavor: 'release' }, profileOverride: 'mihomo', profileOverrideKnown: true,
            caps: { kind: 'mihomo', control: 'ClashMihomo' }, evidence: { level: 'applied' },
        },
        facts: {}, activeConfig: 'work.yaml', controller: { port: 12345, secret: 'private-token' },
    };
}

async function setup(initial = live()) {
    const invoke = vi.fn().mockResolvedValueOnce(initial);
    vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
    vi.resetModules();
    const client = await import('../kernel-client.js');
    await client.refreshKernelSession();
    const { appStore } = await import('../ui/state.js');
    return { client, invoke: invoke.mockClear(), appStore };
}

afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
});

it('saves only the default under an override without aborting an outstanding controller read', async () => {
    const { client, invoke, appStore } = await setup();
    const pending = Promise.withResolvers();
    const fetch = vi.fn().mockReturnValue(pending.promise);
    vi.stubGlobal('fetch', fetch);
    const inFlight = client.getConfig();
    invoke.mockResolvedValueOnce(saved).mockResolvedValueOnce(live(run, 'sing-box'));
    expect(await client.setDefaultKernel('sing-box')).toEqual(saved);
    expect(invoke.mock.calls).toEqual([
        ['set_kernel_preference', { change: { action: 'set_default', kind: 'sing-box' }, run }],
        ['get_kernel_session', undefined],
    ]);
    expect(appStore.get('kernelInfo')).toMatchObject({ run, kind: 'mihomo', default: { kind: 'sing-box' }, profileOverride: 'mihomo' });
    expect(JSON.stringify(appStore.get())).not.toContain('private-token');
    expect(fetch.mock.calls[0][1].signal.aborted).toBe(false);
    pending.resolve(new Response(JSON.stringify({ mode: 'rule' })));
    await expect(inFlight).resolves.toMatchObject({ mode: 'rule' });
});

it('does not commit or activate a live request before preflight', async () => {
    const { client, invoke } = await setup();
    const request = { status: 'requires_handoff', target: { kind: 'sing-box', flavor: 'release' } };
    invoke.mockResolvedValue(request);
    const before = client.currentKernelSession();
    expect(await client.setProfileKernel('work.yaml', null)).toBe(request);
    expect(await client.resolveProfileActivation('home.yaml')).toBe(request);
    expect(invoke.mock.calls).toEqual([
        ['set_kernel_preference', { change: { action: 'clear_override', profile: 'work.yaml' }, run }],
        ['set_kernel_preference', { change: { action: 'activate', profile: 'home.yaml' }, run }],
    ]);
    expect(client.currentKernelSession()).toBe(before);
});

it('allows a confirmed stopped edit without a launch', async () => {
    const stopped = { info: { ...live().info, run: null, evidence: { level: 'stopped' } }, controller: null, facts: {} };
    const { client, invoke } = await setup(stopped);
    invoke.mockResolvedValueOnce(saved).mockResolvedValueOnce(stopped);
    expect(await client.setProfileKernel('home.yaml', 'sing-box')).toEqual(saved);
    expect(invoke.mock.calls).toEqual([
        ['set_kernel_preference', { change: { action: 'set_override', profile: 'home.yaml', kind: 'sing-box' }, run: null }],
        ['get_kernel_session', undefined],
    ]);
});

it('blocks unknown attribution and never tears down a live session on metadata refresh failure', async () => {
    const { client, invoke } = await setup();
    const before = client.currentKernelSession();
    invoke.mockResolvedValueOnce(saved).mockRejectedValueOnce('unavailable');
    await expect(client.setDefaultKernel('sing-box')).rejects.toThrow('KERNEL_PREFERENCE_STALE');
    expect(client.currentKernelSession()).toBe(before);
    const unknown = live();
    unknown.info.profileOverrideKnown = false;
    invoke.mockResolvedValueOnce(unknown);
    await client.refreshKernelSession();
    await expect(client.setDefaultKernel('sing-box')).rejects.toThrow('KERNEL_PREFERENCE_BUSY');
    expect(invoke).toHaveBeenCalledTimes(3);
});

it('rejects concurrent edits and ignores a late result from the previous apply', async () => {
    const { client, invoke } = await setup();
    const pending = Promise.withResolvers();
    const replacement = live({ ...run, apply: 4 });
    invoke.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(replacement);
    const save = client.setDefaultKernel('sing-box');
    await expect(client.setProfileKernel('work.yaml', null)).rejects.toThrow('KERNEL_PREFERENCE_BUSY');
    await client.refreshKernelSession();
    pending.resolve(saved);
    await expect(save).rejects.toThrow('KERNEL_PREFERENCE_STALE');
    expect(invoke).toHaveBeenCalledTimes(2);
    expect(client.currentKernelSession().info).toEqual(replacement.info);
});
