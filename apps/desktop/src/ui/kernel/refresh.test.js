import { afterEach, expect, it, vi } from 'vitest';
import { appStore } from '../state.js';
import { initKernelRefresh } from './refresh.js';

const client = vi.hoisted(() => ({ kernelRefresh: vi.fn(), listen: vi.fn(), showNotification: vi.fn() }));
vi.mock('../../kernel-client.js', () => client);
vi.mock('../../api.js', () => client);
vi.mock('../notifications.js', () => client);
vi.mock('../../i18n.js', () => ({ t: key => key }));
const run = { session: 'current', instance: 1, apply: 0 };
const info = { run, native: false, runtimeUnconfirmed: false, evidence: { level: 'managed_ready' } };
let dispose;
function mount() {
    document.body.innerHTML = '<div id="kernel-refresh" hidden><p></p><button></button><button></button></div>';
    appStore.set('kernelInfo', info);
    client.listen.mockResolvedValue(vi.fn());
    dispose = initKernelRefresh();
    return document.getElementById('kernel-refresh');
}
afterEach(() => {
    dispose?.();
    appStore.set('kernelInfo', null);
    document.body.replaceChildren();
    vi.resetAllMocks();
});

it('defers once and applies the replacement only after fresh status', async () => {
    const { kernelRefresh } = client;
    kernelRefresh.mockResolvedValueOnce({ operation: 2, seconds: 570, warned: true }).mockResolvedValueOnce(null)
        .mockResolvedValueOnce({ operation: 3, seconds: 573, deferred: true }).mockResolvedValue(null);
    const root = mount();
    await vi.waitFor(() => expect(root.textContent).toContain('kernelRefreshWarning · #2'));
    const [defer, apply] = root.querySelectorAll('button');
    const stale = apply.onclick;
    defer.click();
    defer.click();
    await vi.waitFor(() => expect(root.textContent).toContain('kernelRefreshDeferred · #3 · 9m'));
    expect(defer.hidden).toBe(true);
    stale();
    apply.click();
    expect(kernelRefresh.mock.calls.filter(call => call.length === 2)).toEqual([
        [run, { defer: 2 }], [run, { apply: 3 }],
    ]);
    expect(root.hidden).toBe(true);
});

it('ignores old-generation notices and late replies after a switch', async () => {
    const reply = Promise.withResolvers();
    client.kernelRefresh.mockReturnValueOnce(reply.promise).mockResolvedValue(null);
    const root = mount();
    await vi.waitFor(() => expect(client.kernelRefresh).toHaveBeenCalledWith(run));
    const event = client.listen.mock.calls[0][1];
    const warning = { payload: { state: 'warning', run } };
    appStore.set('kernelInfo', { ...info, run: { ...run, apply: 1 } });
    event(warning);
    reply.resolve({ operation: 1, seconds: 3 });
    await reply.promise;
    expect(root.hidden).toBe(true);
    expect(client.showNotification).not.toHaveBeenCalled();
    event({ payload: { state: 'warning', run: { ...run, apply: 1 } } });
    expect(client.showNotification).toHaveBeenCalledWith('kernelRefreshWarning', 'warning');
    event({ payload: { state: 'reselect', run } });
    expect(client.showNotification).toHaveBeenCalledTimes(1);
    event({ payload: { state: 'reselect', run: { ...run, apply: 1 } } });
    expect(client.showNotification).toHaveBeenCalledWith('kernelRefreshReselect', 'warning');
});
