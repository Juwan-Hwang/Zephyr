import { afterEach, expect, it, vi } from 'vitest';
import { activateWithProgress } from './activation.js';

const client = vi.hoisted(() => ({
    activateExtensionProfile: vi.fn(), currentKernelSession: vi.fn(), listKernels: vi.fn(),
}));
const notify = vi.hoisted(() => vi.fn());
vi.mock('../../kernel-client.js', () => client);
vi.mock('../../i18n.js', () => ({ t: (key, args) => key + (args?.percent ?? '') }));
vi.mock('../notifications.js', () => ({ showNotification: notify }));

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
    expect(document.querySelector('aside').textContent).toContain('next · kernelExtDownloading25');
    expect(document.body.textContent).not.toContain('private.yaml');
    document.querySelector('aside button').click();
    expect(await result).toEqual({ session: before, fallbackOccurred: true });
    await vi.advanceTimersByTimeAsync(5000);
    expect(client.listKernels).toHaveBeenCalledTimes(1);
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
