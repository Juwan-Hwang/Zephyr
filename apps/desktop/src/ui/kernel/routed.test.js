import { afterEach, expect, it, vi } from 'vitest';
import { routedMenu } from '../../kernel-client/session.js';
import { appStore } from '../state.js';
import { initRoutedGroups } from './routed.js';

const client = vi.hoisted(() => ({ preflightStaticChoice: vi.fn(), switchKernel: vi.fn(), cancelKernelPreflight: vi.fn(), currentKernelSession: vi.fn(), kernelBalancer: vi.fn() }));
vi.mock('../../kernel-client.js', () => client);
vi.mock('../../i18n.js', () => ({ t: key => key }));
const run = { session: 'current', instance: 3, apply: 0 };
const info = { run, caps: { control: 'LocalRpc' }, evidence: { level: 'routed_ready' } };
const names = ['<img src=x>', 'First', 'Second', 'Static'];
const live = { slot: 4, name: 0, members: [2, 1], kind: 'balancer' };
const fixed = { slot: 7, name: 3, members: [1, 2], kind: 'static', selected: 1 };
const menu = groups => routedMenu({ info, routedMenu: { names, groups } });
let dispose;
function mount(groups) {
    document.body.innerHTML = '<div id="kernel-routed"></div>';
    client.currentKernelSession.mockReturnValue({ info, routedMenu: menu(groups) });
    appStore.set('kernelInfo', info);
    dispose = initRoutedGroups();
    return document.querySelectorAll('select');
}
afterEach(() => {
    dispose?.();
    appStore.set('kernelInfo', null);
    document.body.replaceChildren();
    vi.resetAllMocks();
});

it('rejects ambiguous, stale or invalid member mappings', () => {
    for (const group of [{ ...live, members: [1, 1] }, { ...fixed, selected: 2 }, { ...live, selected: 1 }, { ...live, name: -1 }]) {
        expect(menu([group])).toBeNull();
    }
    expect(menu([live, live])).toBeNull();
    expect(menu([fixed, live])).toBeNull();
    expect(routedMenu({ info: {}, routedMenu: { names, groups: [live] } })).toBeNull();
});

it('uses the expanded handler order and only displays a pin after readback', async () => {
    const reply = Promise.withResolvers();
    client.kernelBalancer.mockResolvedValueOnce(null).mockReturnValueOnce(reply.promise).mockResolvedValueOnce(null);
    const [group, member] = mount([live, fixed]);
    await vi.waitFor(() => expect(member.disabled).toBe(false));
    expect(document.querySelector('img')).toBeNull();
    expect(group.options[0].text).toBe(names[0]);
    expect([...member.options].map(o => o.text)).toEqual(['auto', 'Second', 'First']);
    member.value = '0';
    member.dispatchEvent(new Event('change'));
    expect(member.disabled).toBe(true);
    expect(member.value).toBe('');
    reply.resolve(0);
    await vi.waitFor(() => expect(member.value).toBe('0'));
    member.value = '-1';
    member.dispatchEvent(new Event('change'));
    await vi.waitFor(() => expect(member.value).toBe('-1'));
    group.value = '1';
    group.dispatchEvent(new Event('change'));
    expect(member.selectedOptions[0].text).toBe('Second');
    expect(client.kernelBalancer.mock.calls).toEqual([
        [run, { action: 'read', group: 4 }], [run, { action: 'pin', group: 4, member: 0 }],
        [run, { action: 'automatic', group: 4 }],
    ]);
});

it('does not retry an unknown write or publish a late read into another session', async () => {
    const late = Promise.withResolvers();
    client.kernelBalancer.mockResolvedValueOnce(1).mockRejectedValueOnce(new Error('secret')).mockReturnValueOnce(late.promise);
    const [, member] = mount([live]);
    await vi.waitFor(() => expect(member.value).toBe('1'));
    member.value = '0';
    member.dispatchEvent(new Event('change'));
    const refresh = document.querySelector('button');
    await vi.waitFor(() => expect(refresh.disabled).toBe(false));
    expect(member.disabled).toBe(true);
    expect(document.body.textContent).not.toContain('secret');
    expect(client.kernelBalancer).toHaveBeenCalledTimes(2);
    refresh.click();
    client.currentKernelSession.mockReturnValue(null);
    appStore.set('kernelInfo', null);
    late.resolve(1);
    await vi.waitFor(() => expect(document.querySelector('select')).toBeNull());
    expect(member.value).toBe('');
});

it('previews static edits without RPC, cancels the first plan and explicitly applies only the second', async () => {
    const plan = { planId: 'one', kind: 'example', version: '1', expiresInSeconds: 60,
        managed: { intent: 'restart', retain: false, staleSeconds: [], impacts: [], dropped: 0,
            selectorDefaults: { status: 'compared', changed: 1, missing: 0, unchecked: 0 } } };
    client.preflightStaticChoice.mockResolvedValueOnce(plan).mockResolvedValueOnce({ ...plan, planId: 'two' });
    client.cancelKernelPreflight.mockResolvedValue(true);
    client.switchKernel.mockResolvedValue({ status: 'observing' });
    const [, member] = mount([fixed]);
    for (const commit of [false, true]) {
        expect(member.value).toBe('1');
        member.value = '0';
        member.dispatchEvent(new Event('change'));
        const [cancel, apply] = document.querySelectorAll('#kernel-routed div button');
        await vi.waitFor(() => expect(apply.hidden).toBe(false));
        expect(client.switchKernel).not.toHaveBeenCalled();
        expect(client.preflightStaticChoice).toHaveBeenLastCalledWith(run, 7, 0, expect.any(AbortSignal));
        if (!commit) cancel.click();
        else apply.click();
        await vi.waitFor(() => expect(member.disabled).toBe(false));
    }
    expect(client.cancelKernelPreflight.mock.calls).toEqual([['one']]);
    expect(client.switchKernel.mock.calls).toEqual([['two']]);
    expect(client.kernelBalancer).not.toHaveBeenCalled();
});
