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
    vi.stubGlobal('__TAURI_INTERNALS__', { invoke, transformCallback: () => 19, unregisterCallback: vi.fn() });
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

it.each(['observing', 'rolled_back'])('reattaches the exact bundled TUN run after %s', async status => {
    const { client, invoke } = await setup();
    const next = live({ ...run, instance: 4, apply: 0 });
    const actual = status === 'observing';
    next.facts = { tunEnabled: { source: actual ? 'observed' : 'kernel', value: actual } };
    invoke.mockResolvedValueOnce({ status, run: next.info.run }).mockResolvedValueOnce(next);
    await expect(client.switchBundledTun(run, true, new AbortController().signal)).resolves.toEqual({
        run: next.info.run, activeConfig: next.activeConfig, actual,
    });
    expect(invoke.mock.calls).toEqual([
        ['switch_bundled_tun', { run, enable: true, onStarted: '__CHANNEL__:19' }],
        ['get_kernel_session', undefined],
    ]);
});

it('refuses a later application of the same replacement instance', async () => {
    const { client, invoke } = await setup();
    const receipt = { ...run, instance: 4, apply: 0 };
    const next = live({ ...receipt, apply: 1 });
    next.facts = { tunEnabled: { source: 'observed', value: true } };
    invoke.mockResolvedValueOnce({ status: 'observing', run: receipt }).mockResolvedValueOnce(next);
    await expect(client.switchBundledTun(run, true, new AbortController().signal)).rejects.toThrow();
    expect(client.currentKernelSession().info.run).toEqual(next.info.run);
});

async function defaultsButton(platform, reset) {
    vi.spyOn(navigator, 'platform', 'get').mockReturnValue(platform);
    const notifications = await import('../ui/notifications.js');
    const notify = vi.spyOn(notifications, 'showNotification').mockImplementation(() => {});
    const confirm = vi.spyOn(notifications, 'showConfirmModal').mockResolvedValue(true);
    const { bindRestoreDefaults } = await import('../ui/settings/restore-defaults.js');
    const button = document.createElement('button');
    bindRestoreDefaults(button, reset);
    return { button, notify, confirm };
}

it.each([
    ['Win32', 'managed'], ['MacIntel', 'native'], ['MacIntel', 'xray'],
    ['Linux x86_64', 'managed'], ['Linux x86_64', 'native'], ['Linux x86_64', 'xray'],
])('blocks full reset before confirmation on %s for %s even without TUN', async (platform, kind) => {
    const { invoke, appStore } = await setup();
    appStore.set('currentLang', 'en');
    const extension = live();
    extension.info.kind = kind === 'xray' ? 'xray' : 'sing-box';
    extension.info.native = kind === 'native';
    extension.info.caps = kind === 'native' ? null : { kind: extension.info.kind, control: kind === 'managed' ? 'ClashSingBox' : 'LocalRpc' };
    extension.info.evidence.level = { managed: 'managed_ready', native: 'process_only', xray: 'routed_ready' }[kind];
    extension.facts = { tunEnabled: { source: 'kernel', value: false } };
    if (kind !== 'managed') extension.controller = null;
    invoke.mockResolvedValueOnce(extension);
    const reset = vi.fn();
    const { button, notify, confirm } = await defaultsButton(platform, reset);
    button.click();
    await vi.waitFor(() => expect(notify).toHaveBeenCalledWith(expect.stringContaining('mihomo'), 'warning'));
    expect(confirm).not.toHaveBeenCalled();
    expect(reset).not.toHaveBeenCalled();
    expect(invoke.mock.calls).toEqual([['get_kernel_session', undefined]]);
});

it.each(['active', 'reloaded', 'stopped', 'replaced', 'unknown'])('rechecks Linux reset ownership before writes (%s)', async state => {
    const stopped = { info: { ...live().info, run: null, evidence: { level: 'stopped' } }, controller: null, facts: {} };
    const { client, invoke, appStore } = await setup();
    appStore.set('currentLang', 'en');
    if (state === 'unknown') {
        invoke.mockResolvedValueOnce({ ...stopped, info: { ...stopped.info, runtimeUnconfirmed: true, evidence: { level: 'unconfirmed' } } });
    } else if (state === 'stopped' || state === 'replaced') {
        invoke.mockResolvedValueOnce(stopped).mockResolvedValueOnce(4)
            .mockResolvedValueOnce(stopped).mockResolvedValueOnce(state === 'stopped' ? 4 : 5);
    } else {
        invoke.mockResolvedValueOnce(live()).mockResolvedValueOnce(state === 'active' ? live() : live({ ...run, apply: 4 }));
    }
    const rechecked = vi.fn();
    const { button, notify, confirm } = await defaultsButton('Linux x86_64', async (target, _t, hosted) => {
        expect(hosted).toBe(false);
        rechecked(await client.recheckResetTarget(target));
    });
    await button.onclick();
    if (state === 'unknown') {
        expect(confirm).not.toHaveBeenCalled();
        expect(rechecked).not.toHaveBeenCalled();
        expect(notify).toHaveBeenCalledWith(expect.any(String), 'error');
    } else {
        expect(confirm).toHaveBeenCalledOnce();
        expect(rechecked).toHaveBeenCalledWith(state === 'active' || state === 'stopped');
    }
    expect(invoke.mock.calls.every(([command]) => ['get_kernel_session', 'get_core_instance_revision'].includes(command))).toBe(true);
});

it.each(['off', 'on', 'missing', 'stale', 'stopped', 'extension'])('clears Linux TUN only with checked ownership and device evidence (%s)', async state => {
    const { invoke, client } = await setup();
    const fetch = vi.fn(async () => new Response(JSON.stringify(state === 'missing' ? {} : { tun: { enable: state === 'on' } })));
    vi.stubGlobal('fetch', fetch);
    if (state === 'stopped') {
        invoke.mockResolvedValueOnce({ info: { ...live().info, run: null, evidence: { level: 'stopped' } }, controller: null, facts: {} })
            .mockResolvedValueOnce(4);
    } else if (state === 'extension') {
        const extension = live();
        extension.info.kind = 'sing-box';
        extension.info.caps = { kind: 'sing-box', control: 'ClashSingBox' };
        extension.info.evidence.level = 'managed_ready';
        invoke.mockResolvedValueOnce(extension);
    } else {
        invoke.mockResolvedValueOnce(live());
    }
    if (state === 'stale') invoke.mockRejectedValueOnce(new Error('TUN_RECORD_RETIRED'));
    const result = client.clearInlineTunIfOff();
    if (state === 'missing' || state === 'extension' || state === 'stale') {
        await expect(result).rejects.toThrow('TUN_');
    } else {
        await expect(result).resolves.toBe(state !== 'on');
    }
    if (state === 'extension' || state === 'stopped') expect(fetch).not.toHaveBeenCalled();
    if (state === 'on' || state === 'missing' || state === 'extension') {
        expect(invoke.mock.calls).toEqual([['get_kernel_session', undefined]]);
    } else {
        expect(invoke).toHaveBeenLastCalledWith('reset_hosted_tun', state === 'stopped'
            ? { run: null, expectedInstance: 4 } : { run, expectedInstance: 2 });
    }
});

it('does not mistake unconfirmed ownership for a stopped core before reset', async () => {
    const { client, invoke } = await setup();
    invoke.mockResolvedValueOnce({ info: { ...live().info, run: null, runtimeUnconfirmed: true,
        evidence: { level: 'unconfirmed' } }, controller: null, facts: {} });
    await expect(client.hostedResetTarget()).rejects.toThrow('TUN_RECORD_RETIRED');
    expect(invoke).toHaveBeenCalledOnce();
});

it.each(['observing', 'rolled_back', 'cancelled', 'replaced', 'unknown'])('clears TUN only after verified publication (%s)', async status => {
    const original = live();
    original.facts = { tunEnabled: { source: status === 'unknown' ? 'expected' : 'observed', value: true } };
    const { client, invoke } = await setup(original);
    invoke.mockResolvedValueOnce(original);
    const target = await client.hostedResetTarget();
    expect(target).toEqual({ run, expectedInstance: 2 });
    invoke.mockClear();
    const next = live({ ...run, instance: 3 });
    const rollback = status === 'rolled_back';
    next.facts = { tunEnabled: { source: rollback ? 'observed' : 'kernel', value: rollback } };
    invoke.mockResolvedValueOnce(status === 'replaced' ? next : original);
    if (status === 'cancelled') invoke.mockRejectedValueOnce({ status: 'blocked', reason: { state: 'cancelled' } });
    else invoke.mockResolvedValueOnce({ status, run: next.info.run }).mockResolvedValueOnce(next);
    const task = client.resetHostedTun(target, new AbortController().signal);
    if (status === 'observing') {
        await expect(task).resolves.toMatchObject({ actual: false, run: next.info.run });
        expect(invoke).toHaveBeenLastCalledWith('reset_hosted_tun', { run: next.info.run, expectedInstance: 3 });
    } else {
        await expect(task).rejects.toBeDefined();
        expect(invoke.mock.calls.some(([command]) => command === 'reset_hosted_tun')).toBe(false);
        if (status === 'unknown' || status === 'replaced') expect(invoke).toHaveBeenCalledOnce();
    }
});

it.each([true, false])('binds a stopped TUN reset to the original instance (still stopped=%s)', async idle => {
    const stopped = { info: { ...live().info, run: null, evidence: { level: 'stopped' } }, controller: null, facts: {} };
    const { client, invoke } = await setup(stopped);
    invoke.mockResolvedValueOnce(stopped).mockResolvedValueOnce(4).mockResolvedValueOnce(idle ? stopped : live());
    const outcome = vi.fn();
    const { button, confirm } = await defaultsButton('MacIntel', async target => {
        await client.resetHostedTun(target, new AbortController().signal).then(outcome, outcome);
    });
    button.click();
    await vi.waitFor(() => expect(outcome).toHaveBeenCalledOnce());
    expect(confirm).toHaveBeenCalledOnce();
    if (idle) {
        expect(outcome).toHaveBeenCalledWith(null);
        expect(invoke).toHaveBeenLastCalledWith('reset_hosted_tun', { run: null, expectedInstance: 4 });
    } else {
        expect(outcome).toHaveBeenCalledWith(expect.any(Error));
        expect(invoke).toHaveBeenCalledTimes(3);
    }
});

it.each([true, false])('binds automatic protection to the visible session (stopped=%s)', async stopped => {
    const session = live();
    session.info.disconnectProtection = 'disabled';
    if (stopped) {
        session.info.run = null;
        session.info.evidence = { level: 'stopped' };
        session.controller = null;
    }
    const { client, invoke } = await setup(session);
    if (stopped) invoke.mockResolvedValueOnce(7);
    invoke.mockRejectedValueOnce('denied');
    await expect(client.restoreDisconnectProtection()).rejects.toBeDefined();
    expect(invoke).toHaveBeenLastCalledWith('restore_disconnect_protection', {
        run: stopped ? null : run, expectedInstance: stopped ? 7 : run.instance,
    });
    expect(client.currentKernelSession().info.disconnectProtection).toBe('disabled');
});

it('requests a localized host decision without supplying the warning or consent', async () => {
    const { client, invoke } = await setup();
    invoke.mockResolvedValueOnce('true').mockResolvedValueOnce(true);
    expect(await client.releaseDisconnectRequirement('ja')).toBe(false);
    expect(await client.releaseDisconnectRequirement('zh')).toBe(true);
    invoke.mockResolvedValueOnce(false).mockResolvedValueOnce(true);
    expect(await client.acceptOrdinaryStart('ja')).toBe(false);
    expect(await client.acceptOrdinaryStart('zh')).toBe(true);
    expect(invoke.mock.calls).toEqual([
        ['release_disconnect_requirement', { language: 'ja' }],
        ['release_disconnect_requirement', { language: 'zh' }],
        ['accept_ordinary_start', { language: 'ja' }],
        ['accept_ordinary_start', { language: 'zh' }],
    ]);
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

const handoff = { status: 'requires_handoff', target: { kind: 'sing-box', flavor: 'release' } };
const ready = { planId: 'opaque', kind: handoff.target.kind };

it.each([
    { action: 'set_default', kind: 'sing-box' },
    { action: 'set_override', profile: 'work.yaml', kind: 'sing-box' },
    { action: 'clear_override', profile: 'work.yaml' },
])('prepares $action with the exact original change and run without starting a switch', async change => {
    const { client, invoke } = await setup();
    invoke.mockResolvedValueOnce(handoff).mockResolvedValueOnce(ready);
    const edit = { ...change };
    const pending = client.preflightKernelPreference(edit);
    edit.action = 'activate';
    await expect(pending).resolves.toEqual({ status: 'prepared', ready });
    expect(invoke.mock.calls).toEqual([
        ['set_kernel_preference', { change, run }],
        ['preflight_kernel', { intent: { action: 'preference', change, run }, onStarted: '__CHANNEL__:19' }],
    ]);
});

it('skips preparation when the default has no effect on the active profile', async () => {
    const { client, invoke } = await setup();
    invoke.mockResolvedValueOnce(saved).mockResolvedValueOnce(live(run, 'sing-box'));
    await expect(client.preflightKernelPreference({ action: 'set_default', kind: 'sing-box' })).resolves.toBe(saved);
    expect(invoke.mock.calls.map(([name]) => name)).toEqual(['set_kernel_preference', 'get_kernel_session']);
});

it.each(['cancel', 'new session', 'changed target'])('discards stale preference plans on %s', async reason => {
    const { client, invoke } = await setup();
    const signal = new AbortController();
    const pending = Promise.withResolvers();
    const started = Promise.withResolvers();
    invoke.mockResolvedValueOnce(handoff).mockImplementationOnce(() => {
        started.resolve();
        return pending.promise;
    });
    const preview = client.preflightKernelPreference({ action: 'clear_override', profile: 'work.yaml' }, signal.signal);
    await started.promise;
    await expect(client.setDefaultKernel('mihomo')).rejects.toThrow('KERNEL_PREFERENCE_BUSY');
    if (reason === 'cancel') signal.abort();
    if (reason === 'new session') {
        invoke.mockResolvedValueOnce(live({ ...run, apply: 5 }));
        await client.refreshKernelSession();
    }
    pending.resolve(reason === 'changed target' ? { ...ready, kind: 'mihomo' } : ready);
    if (reason === 'cancel') await expect(preview).rejects.toMatchObject({ name: 'AbortError' });
    else await expect(preview).rejects.toThrow('KERNEL_PREFERENCE_STALE');
    expect(invoke).toHaveBeenLastCalledWith('cancel_kernel_preflight', { id: ready.planId });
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

it('binds the local federation grant to the visible setting and run and checks its readback', async () => {
    const state = live();
    state.info.nodeFederation = false;
    const { client, invoke } = await setup(state);
    await expect(client.setNodeFederation(false)).rejects.toThrow('KERNEL_PREFERENCE_STALE');
    expect(invoke).not.toHaveBeenCalled();
    invoke.mockResolvedValueOnce(saved).mockResolvedValueOnce(state);
    await expect(client.setNodeFederation(true)).rejects.toThrow('KERNEL_PREFERENCE_STALE');
    expect(invoke).toHaveBeenCalledWith('set_kernel_preference', {
        change: { action: 'set_federation', previous: false, enabled: true }, run,
    });
    invoke.mockResolvedValueOnce(saved).mockResolvedValueOnce({ ...state, info: { ...state.info, nodeFederation: true } });
    await expect(client.setNodeFederation(true)).resolves.toEqual(saved);
});

function routed(current = run) {
    const result = live(current);
    result.info.kind = 'example';
    result.info.caps = { kind: 'example', control: 'LocalRpc' };
    result.info.evidence = { level: 'routed_ready' };
    result.controller = null;
    return result;
}

it('requests only an installed archive on the current run and cancels mismatched version previews', async () => {
    const { client, invoke } = await setup(routed());
    const tag = 'v1.2.3';
    const archive = 'a'.repeat(64);
    const signal = new AbortController().signal;
    const preview = (owner = run, digest = archive) => client.preflightKernelVersion('example', tag, digest, owner, signal);
    await expect(preview({ ...run, apply: 0 })).rejects.toThrow('Invalid');
    await expect(preview(run, 'path')).rejects.toThrow('Invalid');
    expect(invoke).not.toHaveBeenCalled();
    const ready = { planId: 'ticket', kind: 'example', version: tag, managed: { intent: 'restart' } };
    invoke.mockResolvedValueOnce(ready).mockResolvedValueOnce({ ...ready, version: 'v1.2.4' }).mockResolvedValueOnce(true);
    expect(await preview()).toBe(ready);
    expect(invoke.mock.calls).toEqual([['preflight_kernel', {
        intent: { action: 'version', kind: 'example', tag, archive, run }, onStarted: '__CHANNEL__:19',
    }]]);
    await expect(preview()).rejects.toThrow('Stale');
    expect(invoke).toHaveBeenLastCalledWith('cancel_kernel_preflight', { id: 'ticket' });
});

it('uses local IPC alone and checks the acknowledged balancer state', async () => {
    const { client, invoke } = await setup(routed());
    const fetch = vi.fn();
    vi.stubGlobal('fetch', fetch);
    const pin = { action: 'pin', group: 3, member: 1 };
    invoke.mockResolvedValueOnce(1).mockResolvedValueOnce(null).mockResolvedValueOnce(0);
    expect(await client.kernelBalancer(run, pin)).toBe(1);
    expect(await client.kernelBalancer(run, { action: 'automatic', group: 3 })).toBeNull();
    await expect(client.kernelBalancer(run, pin)).rejects.toThrow('Unconfirmed');
    expect(invoke).toHaveBeenCalledWith('kernel_balancer', { run, request: pin });
    expect(invoke).toHaveBeenCalledTimes(3);
    expect(fetch).not.toHaveBeenCalled();
});

it('discards late observations and rejects writes for a previous run', async () => {
    const { client, invoke } = await setup(routed());
    const pending = Promise.withResolvers();
    invoke.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(routed({ ...run, apply: run.apply + 1 }));
    const read = client.kernelBalancer(run, { action: 'read', group: 0 });
    await client.refreshKernelSession();
    pending.resolve(null);
    await expect(read).rejects.toThrow('Stale');
    await expect(client.kernelBalancer(run, { action: 'automatic', group: 0 })).rejects.toThrow('Stale');
    expect(invoke).toHaveBeenCalledTimes(2);
});

it('cannot dispatch a balancer request on a Clash or malformed control session', async () => {
    const { client, invoke } = await setup();
    await expect(client.kernelBalancer(run, { action: 'read', group: 0 })).rejects.toThrow('Stale');
    expect(invoke).not.toHaveBeenCalled();
    const { validSession } = await import('./session.js');
    expect(validSession({ ...routed(), controller: live().controller })).toBe(false);
    expect(validSession({ ...routed(), info: { ...routed().info, evidence: { level: 'applied' } } })).toBe(false);
});

it('binds static selection to the original menu and submits no group names or RPC writes', async () => {
    const initial = routed();
    initial.routedMenu = { names: ['Private', 'a', 'b'], groups: [{ slot: 2, kind: 'static', name: 0, members: [1, 2], selected: 1 }] };
    const { client, invoke, appStore } = await setup(initial);
    const result = { planId: 'ticket', kind: 'example', managed: { intent: 'restart', selectorDefaults: { changed: 1 } } };
    invoke.mockResolvedValueOnce(result);
    for (const [slot, position] of [[1, 0], [2, 1], [2, 2], [2, -1]]) {
        await expect(client.preflightStaticChoice(run, slot, position)).rejects.toThrow('Invalid selection');
    }
    expect(await client.preflightStaticChoice(run, 2, 0)).toBe(result);
    expect(invoke.mock.calls).toEqual([['preflight_kernel', { intent: { action: 'select', group: 2, member: 0, run }, onStarted: '__CHANNEL__:19' }]]);
    expect(JSON.stringify(appStore.get())).not.toContain('Private');
    invoke.mockResolvedValueOnce({ ...result, kind: 'other' }).mockResolvedValueOnce(true);
    await expect(client.preflightStaticChoice(run, 2, 0)).rejects.toThrow('Stale');
    expect(invoke).toHaveBeenLastCalledWith('cancel_kernel_preflight', { id: 'ticket' });
});

it('activates a different managed profile only after resolving it against the current owner', async () => {
    const old = live();
    old.info.activationTargets = ['sing-box'];
    const { client, invoke } = await setup(old);
    const next = live({ ...run, instance: 4, apply: 0 });
    next.activeConfig = 'home.yaml';
    Object.assign(next.info, {
        kind: 'sing-box', profileOverride: 'sing-box', evidence: { level: 'managed_ready' },
        caps: { kind: 'sing-box', control: 'ClashSingBox' },
    });
    invoke.mockResolvedValueOnce(handoff).mockResolvedValueOnce({ status: 'observing', run: next.info.run }).mockResolvedValueOnce(next);
    const activated = await client.activateExtensionProfile('home.yaml');
    expect(activated).toBe(client.currentKernelSession());
    expect(activated.activeConfig).toBe('home.yaml');
    expect(invoke.mock.calls).toEqual([
        ['set_kernel_preference', { change: { action: 'activate', profile: 'home.yaml' }, run }],
        ['activate_kernel_profile', { profile: 'home.yaml', kind: 'sing-box', run, onStarted: '__CHANNEL__:19' }],
        ['get_kernel_session', undefined],
    ]);
});

it.each(['managed_ready', 'routed_ready'])('prepares a separate profile even for a running %s extension', async level => {
    const old = live();
    const kind = level === 'managed_ready' ? 'sing-box' : 'example';
    Object.assign(old.info, {
        kind, evidence: { level }, profileOverride: kind, activationTargets: [kind], handoffTargets: [],
        caps: { kind, control: level === 'managed_ready' ? 'ClashSingBox' : 'LocalRpc' },
    });
    if (level === 'routed_ready') old.controller = null;
    const { client, invoke } = await setup(old);
    const next = { ...old, activeConfig: 'home.yaml', info: { ...old.info, run: { ...run, instance: 4, apply: 0 } } };
    const decision = { ...handoff, target: { ...handoff.target, kind } };
    invoke.mockResolvedValueOnce(decision).mockResolvedValueOnce({ status: 'observing', run: next.info.run }).mockResolvedValueOnce(next);
    const activated = await client.activateExtensionProfile('home.yaml');
    expect(activated.activeConfig).toBe('home.yaml');
    expect(invoke.mock.calls[1]).toEqual(['activate_kernel_profile', { profile: 'home.yaml', kind, run, onStarted: '__CHANNEL__:19' }]);
});

it.each(['managed_ready', 'routed_ready'])('activates a profile following the bundled default from cold %s without undo', async level => {
    const old = live();
    const kind = level === 'managed_ready' ? 'sing-box' : 'example';
    Object.assign(old.info, {
        kind, evidence: { level }, profileOverride: kind, activationTargets: ['mihomo', kind], canUndoSwitch: false,
        caps: { kind, control: level === 'managed_ready' ? 'ClashSingBox' : 'LocalRpc' },
    });
    if (level === 'routed_ready') old.controller = null;
    const { client, invoke } = await setup(old);
    const next = live({ ...run, instance: 4, apply: 0 });
    next.activeConfig = 'home.yaml';
    next.info.profileOverride = null;
    invoke.mockResolvedValueOnce({ ...handoff, target: old.info.default })
        .mockResolvedValueOnce({ status: 'observing', run: next.info.run }).mockResolvedValueOnce(next);
    expect((await client.activateExtensionProfile('home.yaml')).info.kind).toBe('mihomo');
    expect(invoke.mock.calls[1]).toEqual(['activate_kernel_profile', { profile: 'home.yaml', kind: 'mihomo', run, onStarted: '__CHANNEL__:19' }]);
});

it('leaves ordinary activation to the profile loader and never starts a cancelled extension', async () => {
    const old = live();
    old.info.activationTargets = ['sing-box'];
    const { client, invoke } = await setup(old);
    invoke.mockResolvedValueOnce({ ...handoff, target: old.info.default }).mockResolvedValueOnce(handoff);
    expect(await client.activateExtensionProfile('home.yaml')).toBeNull();
    const abort = new AbortController();
    const pending = client.activateExtensionProfile('home.yaml', abort.signal);
    abort.abort();
    await expect(pending).rejects.toThrow('STALE');
    expect(invoke.mock.calls.map(([name]) => name)).toEqual(['set_kernel_preference', 'set_kernel_preference']);
});

it('keeps the original transport and cancels only its own activation ticket before admission', async () => {
    const old = live();
    old.info.activationTargets = ['sing-box'];
    const { client, invoke } = await setup(old);
    const before = client.currentKernelSession();
    const signal = new AbortController();
    const started = Promise.withResolvers();
    const response = Promise.withResolvers();
    window.__TAURI_INTERNALS__.transformCallback = frame => {
        started.resolve(frame);
        return 19;
    };
    invoke.mockResolvedValueOnce(handoff).mockReturnValueOnce(response.promise).mockResolvedValueOnce(true);
    const pending = client.activateExtensionProfile('home.yaml', signal.signal);
    const send = await started.promise;
    signal.abort();
    send({ index: 0, message: 'active-ticket' });
    send({ index: 0, message: 'unrelated' });
    response.reject({ status: 'blocked', reason: { state: 'stale' } });
    await expect(pending).rejects.toMatchObject({ name: 'AbortError' });
    expect(invoke).toHaveBeenCalledTimes(3);
    expect(invoke).toHaveBeenLastCalledWith('cancel_kernel_preflight', { id: 'active-ticket' });
    expect(client.currentKernelSession()).toBe(before);
});

it.each([true, false])('only reports a rollback when the same original profile is verified (%s)', async matching => {
    const old = live();
    old.info.activationTargets = ['sing-box'];
    const { client, invoke } = await setup(old);
    const next = live({ ...run, instance: 6, apply: 0 });
    if (!matching) next.activeConfig = 'third.yaml';
    invoke.mockResolvedValueOnce(handoff).mockResolvedValueOnce({ status: 'rolled_back', run: next.info.run }).mockResolvedValueOnce(next);
    await expect(client.activateExtensionProfile('home.yaml')).rejects.toThrow(matching
        ? 'KERNEL_PROFILE_ROLLED_BACK' : 'KERNEL_PROFILE_ACTIVATION_FAILED');
    expect(client.currentKernelSession().activeConfig).toBe(next.activeConfig);
});

it('checks matching inheritance against the same run and reads back the cleared field', async () => {
    const { client, invoke } = await setup();
    const clear = () => client.clearMatchingOverride('work.yaml', 'mihomo');
    await expect(client.clearMatchingOverride('home.yaml', 'mihomo')).rejects.toThrow('STALE');
    expect(invoke).not.toHaveBeenCalled();
    invoke.mockResolvedValueOnce(handoff);
    await expect(clear()).rejects.toThrow('UNKNOWN');
    invoke.mockResolvedValueOnce(saved).mockResolvedValueOnce(live());
    await expect(clear()).rejects.toThrow('STALE');
    const next = live();
    next.info.profileOverride = null;
    invoke.mockClear().mockResolvedValueOnce(saved).mockResolvedValueOnce(next);
    await expect(clear()).resolves.toEqual(saved);
    expect(invoke.mock.calls).toEqual([
        ['set_kernel_preference', { change: { action: 'clear_matching', profile: 'work.yaml', kind: 'mihomo' }, run }],
        ['get_kernel_session', undefined],
    ]);
    await expect(clear()).rejects.toThrow('STALE');
});

it('submits an inactive edit with the previous value and refuses any handoff or stale run', async () => {
    const { client, invoke } = await setup();
    const pick = () => client.editInactiveKernel('home.yaml', null, 'sing-box', run);
    invoke.mockResolvedValueOnce(saved).mockResolvedValueOnce(live());
    await expect(pick()).resolves.toEqual(saved);
    expect(invoke).toHaveBeenCalledWith('set_kernel_preference', {
        change: { action: 'edit_inactive', profile: 'home.yaml', before: null, after: 'sing-box' }, run,
    });
    invoke.mockResolvedValueOnce(handoff);
    await expect(pick()).rejects.toThrow('UNKNOWN');
    await expect(client.editInactiveKernel('work.yaml', null, 'sing-box', run)).rejects.toThrow('STALE');
    await expect(client.editInactiveKernel('home.yaml', null, 'sing-box', { ...run, apply: 0 })).rejects.toThrow('STALE');
    expect(invoke).toHaveBeenCalledTimes(3);
});

it.each([null, run])('saves and clears an inactive override without a handoff with run %o', async captured => {
    const initial = live(captured);
    Object.assign(initial.info, {
        handoffTargets: [], activationTargets: [], kind: 'sing-box',
        caps: { kind: 'sing-box', control: 'ClashSingBox' }, evidence: { level: captured ? 'managed_ready' : 'stopped' },
    });
    if (!captured) initial.controller = null;
    const { client, invoke } = await setup(initial);
    for (const [before, after] of [[null, 'sing-box'], ['sing-box', null]]) {
        invoke.mockResolvedValueOnce(saved).mockResolvedValueOnce(initial);
        await expect(client.editInactiveKernel('home.yaml', before, after, captured)).resolves.toEqual(saved);
        expect(invoke.mock.calls).toEqual([
            ['set_kernel_preference', { change: { action: 'edit_inactive', profile: 'home.yaml', before, after }, run: captured }],
            ['get_kernel_session', undefined],
        ]);
        invoke.mockClear();
    }
    invoke.mockResolvedValueOnce({ ...live(), activeConfig: 'home.yaml' });
    await client.refreshKernelSession();
    await expect(client.editInactiveKernel('home.yaml', null, 'sing-box', captured)).rejects.toThrow('STALE');
    await expect(client.editInactiveKernel('other.yaml', null, 'sing-box', null)).rejects.toThrow('STALE');
    expect(invoke).toHaveBeenCalledTimes(1);
});
