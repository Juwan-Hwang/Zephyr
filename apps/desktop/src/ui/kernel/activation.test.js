import { afterEach, expect, it, vi } from 'vitest';
import { activateWithProgress } from './activation.js';

const client = vi.hoisted(() => ({
    activateExtensionProfile: vi.fn(), currentKernelSession: vi.fn(), listKernels: vi.fn(),
}));
const confirm = vi.hoisted(() => vi.fn());
const notify = vi.hoisted(() => vi.fn());
vi.mock('../../kernel-client.js', () => client);
vi.mock('../../i18n.js', () => ({ t: (key, args) => key + (args?.percent ?? args?.n ?? '') }));
vi.mock('../notifications.js', () => ({ showNotification: notify, showConfirmModal: confirm }));

afterEach(() => {
    vi.useRealTimers();
    vi.resetAllMocks();
    document.body.replaceChildren();
});

it('tracks just the resolved download, cancels preparation and leaves the original profile selected', async () => {
    vi.useFakeTimers();
    const before = { activeConfig: 'before.yaml' };
    client.currentKernelSession.mockReturnValue(before);
    client.activateExtensionProfile.mockImplementation((_profile, signal, begin) => {
        begin('next');
        return new Promise((_ok, reject) => signal.addEventListener('abort', () => reject(new DOMException('', 'AbortError'))));
    });
    client.listKernels.mockResolvedValue(['other', 'next'].map((kind, i) => ({ kind, progress: 'downloading', receivedBytes: i, downloadBytes: 4 })));
    const result = activateWithProgress('private.yaml');
    await vi.advanceTimersByTimeAsync(400);
    expect(document.querySelector('aside span').textContent).toBe('next · kernelExtDownloading25 · 1.00 B / 4.00 B');
    client.listKernels.mockResolvedValue([
        { kind: 'other', progress: 'downloading', receivedBytes: 7, downloadBytes: 10 },
        { kind: 'next', progress: 'downloading', receivedBytes: 2000 },
    ]);
    await vi.advanceTimersByTimeAsync(900);
    expect(document.querySelector('aside span').textContent).toBe('next · updStageDownloading · 2.00 KB');
    expect(document.body.textContent).not.toContain('private.yaml');
    document.querySelector('aside button').click();
    expect(await result).toEqual({ session: before, fallbackOccurred: true });
    await vi.advanceTimersByTimeAsync(5000);
    expect(client.listKernels).toHaveBeenCalledTimes(2);
    expect(document.querySelector('aside')).toBeNull();
    expect(notify).not.toHaveBeenCalled();
});

it('shows only translated host categories on failure and ignores a late inventory result', async () => {
    vi.useFakeTimers();
    const inventory = Promise.withResolvers();
    const activation = Promise.withResolvers();
    client.listKernels.mockReturnValue(inventory.promise);
    client.activateExtensionProfile.mockImplementation((_profile, _signal, begin) => {
        begin('next');
        return activation.promise;
    });
    const result = activateWithProgress('private.yaml');
    await vi.advanceTimersByTimeAsync(400);
    activation.reject({ status: 'blocked', reason: { state: 'missing_build', text: 'private' } });
    await expect(result).rejects.toThrow('kernelExtMissing');
    inventory.resolve([]);
    await vi.advanceTimersByTimeAsync(3000);
    expect(document.querySelector('aside')).toBeNull();
    expect(client.listKernels).toHaveBeenCalledTimes(1);
});

it.each([
    [{ profile_loss: { dropped: 2, stale: 0, impacts: 0, retain: false } }, 'kernelExtDropped2'],
    [{ profile_loss: { dropped: 0, stale: 1, impacts: 0, retain: false } }, 'kernelExtStale1'],
    [{ profile_loss: { dropped: 0, stale: 0, impacts: 3, retain: false } }, 'kernelExtImpacts3'],
    [{ audit: { section: 'rule', code: 'protection_lost', index: 2 } }, 'kernelExtUnsafeRule3'],
])('keeps the previous session on declined repair for %o', async (reason, message) => {
    const before = { activeConfig: 'before.yaml' };
    client.currentKernelSession.mockReturnValue(before);
    client.activateExtensionProfile.mockRejectedValue({ status: 'blocked', reason: { ...reason, secret: 'sensitive' } });
    confirm.mockResolvedValue(false);
    expect(await activateWithProgress('private.yaml')).toEqual({ session: before, fallbackOccurred: true });
    expect(confirm.mock.calls).toEqual([['kernelExtIncomplete', message, { confirmText: 'kernelExtRetry' }]]);
    expect(client.activateExtensionProfile).toHaveBeenCalledOnce();
    expect(notify).not.toHaveBeenCalled();
});

it.each([true, false])('only starts a fresh activation after explicit retry on the same run (%s)', async valid => {
    const before = { activeConfig: 'before.yaml' };
    const after = { activeConfig: 'after.yaml' };
    client.currentKernelSession.mockReturnValue(before);
    client.activateExtensionProfile.mockRejectedValueOnce({ status: 'blocked', reason: {
        profile_loss: { dropped: 1, impacts: 0, stale: 0, retain: false },
    } }).mockResolvedValueOnce(after);
    confirm.mockImplementation(() => {
        if (!valid) client.currentKernelSession.mockReturnValue(after);
        return true;
    });
    const pending = activateWithProgress('after.yaml');
    if (valid) {
        expect(await pending).toEqual({ session: after, fallbackOccurred: false });
        const [first, second] = client.activateExtensionProfile.mock.calls;
        expect(first[1]).not.toBe(second[1]);
        expect(second[0]).toBe('after.yaml');
    } else {
        await expect(pending).rejects.toThrow('kernelExtOperationError');
        expect(client.activateExtensionProfile).toHaveBeenCalledOnce();
    }
});
