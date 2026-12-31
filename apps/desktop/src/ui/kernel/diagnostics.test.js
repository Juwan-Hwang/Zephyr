import { afterEach, expect, it, vi } from 'vitest';
import { initKernelDiagnostics } from './diagnostics.js';
import { appStore } from '../state.js';

const host = vi.hoisted(() => ({ kernelDiagnostics: vi.fn(), copyToClipboard: vi.fn(), showNotification: vi.fn() }));
vi.mock('../../kernel-client.js', () => host);
vi.mock('../tray.js', () => host);
vi.mock('../notifications.js', () => host);
vi.mock('../../i18n.js', () => ({ t: (key, args) => args ? `${key} ${args.n ?? args.path}` : key }));

const steps = [
    { phase: 'prepare', code: 'ready', ms: 10 },
    { phase: 'handoff', code: 'observing', ms: 5 },
    { phase: 'verify', code: 'verification_failed', ms: 725 },
    { phase: 'recover', code: 'rolled_back', ms: 20 },
];
const preview = JSON.stringify({ target: 'sing-box', steps }, null, 2);
const row = { target: 'sing-box', steps, preview, current: false, private: 'node-17 /secret/key 127.0.0.1 token@private' };
let dispose;
function mount() {
    document.body.innerHTML = '<details id="kernel-diagnostics"><summary></summary><button></button><ol></ol></details>';
    dispose = initKernelDiagnostics();
    return document.querySelector('details');
}

afterEach(() => {
    dispose?.();
    appStore.set('kernelInfo', null);
    document.body.replaceChildren();
    vi.resetAllMocks();
});

it('requests history only on demand and copies exactly the opened host projection', async () => {
    host.kernelDiagnostics.mockResolvedValue([row]);
    host.copyToClipboard.mockResolvedValue(true);
    const root = mount();
    expect(host.kernelDiagnostics).not.toHaveBeenCalled();
    root.open = true;
    await vi.waitFor(() => expect(root.textContent).toContain('kernelRolledBack'));
    expect(root.querySelector('strong').textContent).not.toContain('kernelRunning');
    expect(root.querySelector('bdi').textContent).toBe('ready · 10 ms');
    expect(root.textContent).not.toContain('node-17');
    const details = root.querySelector('li details');
    const copy = details.querySelector('button');
    copy.click();
    expect(host.copyToClipboard).not.toHaveBeenCalled();
    details.open = true;
    const text = details.querySelector('pre').textContent;
    expect(text).toBe(preview);
    host.kernelDiagnostics.mockResolvedValue([]);
    appStore.set('kernelInfo', { run: { instance: 17 } });
    copy.click();
    await vi.waitFor(() => expect(host.showNotification).toHaveBeenCalledWith('copyEnvCopied', 'success'));
    expect(host.copyToClipboard.mock.calls).toEqual([[text]]);
    expect(host.kernelDiagnostics).toHaveBeenCalledTimes(1);
    root.querySelector('button').click();
    await vi.waitFor(() => expect(root.textContent).toContain('kernelTimelineEmpty'));
    copy.click();
    expect(host.copyToClipboard).toHaveBeenCalledTimes(1);
});

it.each([
    [{ section: 'rule', index: 0 }, 'kernelExtUnsafeRule 1'],
    [{ section: 'rule', index: 17 }, 'kernelExtUnsafeRule 18'],
    [{ section: 'proxy_provider', index: 2, member: 8 }, 'proxy-providers[2].proxies[8]'],
])('keeps the repair coordinates local for %j', async (coordinates, expected) => {
    const audit = { ...coordinates, code: 'protection_lost' };
    host.kernelDiagnostics.mockResolvedValue([{ ...row, audit }]);
    host.copyToClipboard.mockResolvedValue(true);
    const root = mount();
    root.open = true;
    await vi.waitFor(() => expect(root.querySelector('li p')?.textContent).toContain(expected));
    const details = root.querySelector('li details');
    details.open = true;
    details.querySelector('button').click();
    expect(host.copyToClipboard.mock.calls).toEqual([[preview]]);
});

it('labels manual undo separately and keeps recovery failures visible', async () => {
    const undo = (code, current) => ({ ...row, undo: true, current, preview: null,
        steps: [steps[0], { phase: 'recover', code, ms: 3 }] });
    host.kernelDiagnostics.mockResolvedValue([undo('restored', true), undo('recovery_failed', false), row]);
    const root = mount();
    root.open = true;
    await vi.waitFor(() => expect(root.querySelectorAll('li')).toHaveLength(3));
    const [success, failed, previous] = root.querySelectorAll('li');
    expect(success.querySelector('strong').textContent).toContain('kernelUndoSwitch');
    expect(success.textContent).toContain('kernelRunning');
    expect(success.textContent).toContain('kernelApplied');
    expect(failed.textContent).not.toContain('kernelRunning');
    expect(failed.textContent).toContain('kernelRecoveryWarning');
    expect(previous.textContent).not.toContain('kernelUndoSwitch');
});

it('ignores stale replies and reports failure without falling back to the complete record', async () => {
    const old = Promise.withResolvers();
    const failed = [...steps.slice(0, -1), { phase: 'recover', code: 'recovery_failed', ms: 50 }];
    host.kernelDiagnostics.mockReturnValueOnce(old.promise).mockResolvedValue([{ ...row, steps: failed, preview: null }]);
    const root = mount();
    root.open = true;
    await vi.waitFor(() => expect(host.kernelDiagnostics).toHaveBeenCalledOnce());
    root.querySelector('button').click();
    await vi.waitFor(() => expect(root.textContent).toContain('kernelRecoveryWarning'));
    old.resolve([row]);
    await old.promise;
    expect(root.querySelector('li details')).toBeNull();
    expect(root.textContent).not.toContain('rolled_back');
    expect(root.textContent).not.toContain('token@private');
});
