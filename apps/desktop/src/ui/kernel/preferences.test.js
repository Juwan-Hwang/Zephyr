import { afterEach, expect, it, vi } from 'vitest';
import { appStore } from '../state.js';
import { initKernelPreferences, previewRequestedKernel } from './preferences.js';

const client = vi.hoisted(() => ({
    cancelKernelPreflight: vi.fn(), currentKernelSession: vi.fn(), preflightKernelPreference: vi.fn(),
    clearMatchingOverride: vi.fn(), setDefaultKernel: vi.fn(), preflightKernelSwitch: vi.fn(), switchKernel: vi.fn(), undoKernelSwitch: vi.fn(),
}));
const notify = vi.hoisted(() => vi.fn());
vi.mock('../../kernel-client.js', () => client);
vi.mock('../../i18n.js', () => ({ t: key => key }));
vi.mock('../notifications.js', () => ({ showNotification: notify }));
const run = { session: 'here', instance: 3, apply: 7 };
const ready = {
    planId: 'local-id', version: 'v1', kind: 'next', expiresInSeconds: 30,
    managed: { intent: 'activate', retain: false, staleSeconds: [], impacts: [], dropped: 0,
        selectorDefaults: { status: 'compared', changed: 1, missing: 0, unchecked: 0 } },
};
let dispose;
function mount(override = {}, activeConfig = 'private.yaml') {
    const info = {
        families: ['first', 'next', 'other', 'unknown'].map(kind => ({ kind, displayName: '<i>' + kind, independentDefault: ['first', 'next'].includes(kind) })),
        native: false, kind: 'first', handoffTargets: ['next', 'other'], default: { kind: 'first' },
        run, profileOverrideKnown: true, profileOverride: null, runtimeUnconfirmed: false, ...override,
    };
    client.cancelKernelPreflight.mockResolvedValue(true);
    client.currentKernelSession.mockReturnValue({ info, activeConfig });
    appStore.set('kernelInfo', info);
    document.body.innerHTML = '<div id="kernel-preferences"></div>';
    dispose = initKernelPreferences();
    const [scope, family] = document.querySelectorAll('select');
    const select = value => { scope.value = value; scope.dispatchEvent(new Event('change')); };
    return { scope, family, select, submit: document.querySelector('button') };
}
afterEach(() => {
    vi.restoreAllMocks();
    dispose?.();
    appStore.set('kernelInfo', null);
    document.body.replaceChildren();
    vi.resetAllMocks();
});

function request() {
    mount();
    vi.spyOn(HTMLDialogElement.prototype, 'showModal').mockImplementation(() => {});
    vi.spyOn(HTMLDialogElement.prototype, 'close').mockImplementation(() => {});
    return previewRequestedKernel('next');
}

it('requires separate local consent before downloading and before a temporary switch', async () => {
    client.preflightKernelSwitch.mockResolvedValue(ready);
    client.switchKernel.mockResolvedValue({ status: 'observing' });
    const done = request();
    const dialog = document.querySelector('dialog');
    expect(dialog.textContent).toContain('kernelSessionOnly');
    expect(dialog.textContent).toContain('<i>next');
    expect(dialog.querySelector('i')).toBeNull();
    expect(client.preflightKernelSwitch).not.toHaveBeenCalled();
    dialog.querySelector('.btn-primary').click();
    await vi.waitFor(() => expect(dialog.textContent).toContain('kernelChoiceCounts'));
    expect(client.preflightKernelSwitch.mock.calls).toEqual([['next', run, expect.any(AbortSignal)]]);
    expect(client.switchKernel).not.toHaveBeenCalled();
    dialog.querySelector('.btn-primary').click();
    await done;
    expect(client.switchKernel.mock.calls).toEqual([['local-id']]);
    expect(client.preflightKernelPreference).not.toHaveBeenCalled();
    expect(document.querySelector('dialog')).toBeNull();
});

it('dismisses without preparing and rejects unavailable families', async () => {
    const done = request();
    document.querySelector('dialog .btn-secondary').click();
    await done;
    await previewRequestedKernel('unknown');
    expect(document.querySelector('dialog')).toBeNull();
    expect(client.preflightKernelSwitch).not.toHaveBeenCalled();
});

it('cancels a tray preview back to mihomo without changing the Xray run or preferences', async () => {
    mount({ kind: 'xray', caps: { control: 'LocalRpc' }, evidence: { level: 'routed_ready' },
        families: ['xray', 'mihomo'].map(kind => ({ kind, displayName: kind })),
        handoffTargets: ['mihomo'], default: { kind: 'xray' } });
    const before = structuredClone(appStore.get('kernelInfo'));
    vi.spyOn(HTMLDialogElement.prototype, 'showModal').mockImplementation(() => {});
    vi.spyOn(HTMLDialogElement.prototype, 'close').mockImplementation(() => {});
    client.preflightKernelSwitch.mockResolvedValue({ ...ready, kind: 'mihomo' });
    const done = previewRequestedKernel('mihomo');
    const dialog = document.querySelector('dialog');
    dialog.querySelector('.btn-primary').click();
    await vi.waitFor(() => expect(dialog.textContent).toContain('kernelChoiceCounts'));
    dialog.querySelector('.btn-secondary').click();
    await done;
    expect(client.preflightKernelSwitch).toHaveBeenCalledWith('mihomo', run, expect.any(AbortSignal));
    expect(client.cancelKernelPreflight).toHaveBeenCalledWith('local-id');
    expect(client.switchKernel).not.toHaveBeenCalled();
    expect(client.preflightKernelPreference).not.toHaveBeenCalled();
    expect(client.setDefaultKernel).not.toHaveBeenCalled();
    expect(appStore.get('kernelInfo')).toEqual(before);
});

it('discards a requested plan on run replacement', async () => {
    client.preflightKernelSwitch.mockResolvedValue(ready);
    const done = request();
    document.querySelector('dialog .btn-primary').click();
    appStore.set('kernelInfo', null);
    await done;
    await vi.waitFor(() => expect(client.cancelKernelPreflight).toHaveBeenCalledWith('local-id'));
    expect(client.switchKernel).not.toHaveBeenCalled();
});

it.each([{ runtimeUnconfirmed: true }, { native: true }, { run: null }, { profileOverrideKnown: false }, { handoffTargets: [] }])('does not offer unsupported handoffs for %o', info => {
    expect(mount(info).submit).toBeNull();
});

it.each([true, false])('offers a single run-bound undo for a confirmed predecessor (native=%s)', async native => {
    const { submit } = mount({ native, canUndoSwitch: true, handoffTargets: [] });
    expect(submit.textContent).toBe('kernelUndoSwitch');
    client.undoKernelSwitch.mockRejectedValue({ status: 'blocked', reason: { state: 'cancelled' } });
    submit.click();
    submit.click();
    await vi.waitFor(() => expect(submit.disabled).toBe(false));
    expect(client.undoKernelSwitch.mock.calls).toEqual([[run]]);
    expect(notify).not.toHaveBeenCalled();
    client.currentKernelSession.mockReturnValue(null);
    submit.click();
    expect(client.undoKernelSwitch).toHaveBeenCalledTimes(1);
});

it('warns after an unconfirmed undo even if session refresh removed the button', async () => {
    const { submit } = mount({ canUndoSwitch: true, handoffTargets: [] });
    client.undoKernelSwitch.mockImplementationOnce(async () => {
        client.currentKernelSession.mockReturnValue(null);
        appStore.set('kernelInfo', null);
        return false;
    });
    submit.click();
    await vi.waitFor(() => expect(notify.mock.calls).toEqual([['kernelUndoUnconfirmed', 'warning']]));
    expect(submit.isConnected).toBe(false);
});

it('does not warn after a verified undo', async () => {
    const { submit } = mount({ canUndoSwitch: true, handoffTargets: [] });
    client.undoKernelSwitch.mockResolvedValueOnce(true);
    submit.click();
    await vi.waitFor(() => expect(submit.disabled).toBe(false));
    expect(notify).not.toHaveBeenCalled();
});

it.each(['profile', 'default', 'switch'])('prepares %s once and commits only the reviewed plan', async action => {
    const { family, select, submit } = mount();
    select(action);
    expect([...family.options].map(item => item.value)).toEqual(['next', 'other']);
    expect(document.querySelector('i')).toBeNull();
    client.preflightKernelPreference.mockResolvedValue({ status: 'prepared', ready });
    client.preflightKernelSwitch.mockResolvedValue(ready);
    client.switchKernel.mockResolvedValue({ status: 'rolled_back' });
    submit.click();
    submit.click();
    const [, cancel, apply] = document.querySelectorAll('button');
    await vi.waitFor(() => expect(apply.hidden).toBe(false));
    expect(document.body.textContent).toContain('kernelChoiceCounts');
    expect(document.body.textContent).not.toContain('private.yaml');
    expect(client.switchKernel).not.toHaveBeenCalled();
    if (action === 'switch') {
        expect(client.preflightKernelSwitch.mock.calls).toEqual([['next', run, expect.any(AbortSignal)]]);
        expect(client.preflightKernelPreference).not.toHaveBeenCalled();
    } else {
        const change = action === 'default' ? { action: 'set_default', kind: 'next' }
            : { action: 'set_override', kind: 'next', profile: 'private.yaml' };
        expect(client.preflightKernelPreference.mock.calls).toEqual([[change, expect.any(AbortSignal)]]);
    }
    apply.click();
    cancel.click();
    await vi.waitFor(() => expect(submit.disabled).toBe(false));
    expect(client.switchKernel.mock.calls).toEqual([['local-id']]);
    expect(notify).toHaveBeenCalledWith('kernelRolledBack', 'warning');
    expect(client.cancelKernelPreflight).not.toHaveBeenCalled();
});

it.each([{ intent: 'check' }, { retain: true }, { dropped: -1 }, { staleSeconds: ['secret'] },
    { selectorDefaults: { status: 'compared', changed: 1, missing: 0, unchecked: -1 } }])(
    'discards an unusable review before offering a restart (%j)', async override => {
        const { submit } = mount();
        client.preflightKernelPreference.mockResolvedValue({ status: 'prepared', ready: {
            ...ready, managed: { ...ready.managed, ...override },
        } });
        submit.click();
        await vi.waitFor(() => expect(submit.disabled).toBe(false));
        expect(client.cancelKernelPreflight.mock.calls).toEqual([['local-id']]);
        expect(client.switchKernel).not.toHaveBeenCalled();
        expect(document.body.textContent).not.toContain('secret');
    });

it('surfaces a blocked rule from a direct preflight error without exposing the host message', async () => {
    const { submit } = mount();
    client.preflightKernelPreference.mockRejectedValue({ audit: {
        section: 'rule', index: 4, code: 'implicit_direct', message: 'private',
    } });
    submit.click();
    await vi.waitFor(() => expect(submit.disabled).toBe(false));
    expect(notify.mock.calls).toEqual([['kernelExtUnsafeRule', 'error']]);
    expect(client.switchKernel).not.toHaveBeenCalled();
});

it('keeps the stored override only in the temporary switch list', () => {
    const { family, select } = mount({ profileOverride: 'next' });
    expect([...family.options].map(item => item.value)).toEqual(['other']);
    select('switch');
    expect([...family.options].map(item => item.value)).toEqual(['next', 'other']);
});

it('omits the profile scope when its only candidate would be a no-op', () => {
    const { scope, family } = mount({ profileOverride: 'next', handoffTargets: ['next'] });
    expect([...scope.options].map(item => item.value)).toEqual(['switch', 'default']);
    expect(family.value).toBe('next');
});

it.each([true, false])('saves matching inheritance without a handoff (other targets: %s)', async others => {
    const { family, submit } = mount({ profileOverride: 'first', handoffTargets: others ? ['next'] : [] });
    expect(family.selectedOptions[0].text).toBe('kernelInherited');
    if (others) {
        family.value = 'next';
        family.dispatchEvent(new Event('change'));
        expect(submit.textContent).toBe('ruleLibraryPreview');
        family.value = '';
        family.dispatchEvent(new Event('change'));
    }
    expect(submit.textContent).toBe('save');
    client.clearMatchingOverride.mockResolvedValue({ status: 'saved' });
    submit.click();
    await vi.waitFor(() => expect(submit.disabled).toBe(false));
    expect(client.clearMatchingOverride.mock.calls).toEqual([['private.yaml', 'first']]);
    expect(client.preflightKernelPreference).not.toHaveBeenCalled();
    expect(client.switchKernel).not.toHaveBeenCalled();
});

it('saves an independent default without offering restart or cancellation', async () => {
    const { family, select, submit } = mount({ profileOverride: 'first' });
    select('default');
    expect([...family.options].map(item => item.value)).toEqual(['next']);
    expect(submit.textContent).toBe('save');
    client.setDefaultKernel.mockResolvedValue({ status: 'saved' });
    submit.click();
    expect(document.querySelectorAll('button')).toHaveLength(1);
    await vi.waitFor(() => expect(submit.disabled).toBe(false));
    expect(client.setDefaultKernel.mock.calls).toEqual([['next']]);
    expect(client.preflightKernelPreference).not.toHaveBeenCalled();
    expect(client.switchKernel).not.toHaveBeenCalled();
});

it('cancels a late clear-override preview after a session change', async () => {
    const { family, submit } = mount({ profileOverride: 'first', default: { kind: 'next' } });
    expect(family.selectedOptions[0].text).toBe('kernelInherited');
    const reply = Promise.withResolvers();
    client.preflightKernelPreference.mockReturnValue(reply.promise);
    submit.click();
    const [[change, signal]] = client.preflightKernelPreference.mock.calls;
    expect(change).toEqual({ action: 'clear_override', profile: 'private.yaml' });
    client.currentKernelSession.mockReturnValue(null);
    appStore.set('kernelInfo', null);
    reply.resolve({ status: 'prepared', ready });
    await vi.waitFor(() => expect(client.cancelKernelPreflight).toHaveBeenCalledWith('local-id'));
    expect(signal.aborted).toBe(true);
    expect(client.switchKernel).not.toHaveBeenCalled();
});

it('discards an unrelated target and never shows it as an actionable restart', async () => {
    const { submit } = mount();
    client.preflightKernelPreference.mockResolvedValue({ status: 'prepared', ready: { ...ready, kind: 'other' } });
    submit.click();
    await vi.waitFor(() => expect(submit.disabled).toBe(false));
    expect(client.cancelKernelPreflight.mock.calls).toEqual([['local-id']]);
    expect(client.switchKernel).not.toHaveBeenCalled();
    expect(notify).toHaveBeenCalledWith('kernelExtOperationError', 'error');
});

it('offers only independent defaults while stopped, without a profile or live actions', async () => {
    const { scope, family, submit } = mount({ run: null, evidence: { level: 'stopped' }, canUndoSwitch: true }, null);
    expect([...scope.options].map(item => item.value)).toEqual(['default']);
    expect([...family.options].map(item => item.value)).toEqual(['next']);
    expect(document.querySelector('p').textContent).toBe('kernelStopped');
    client.setDefaultKernel.mockResolvedValue({ status: 'saved' });
    submit.click();
    await vi.waitFor(() => expect(submit.disabled).toBe(false));
    expect(client.setDefaultKernel.mock.calls).toEqual([['next']]);
    expect(client.preflightKernelPreference).not.toHaveBeenCalled();
});
