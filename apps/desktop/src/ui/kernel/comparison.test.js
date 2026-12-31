import { afterEach, expect, it, vi } from 'vitest';
import { reviewSwitch } from './review.js';

const client = vi.hoisted(() => ({ probeKernel: vi.fn(), switchKernel: vi.fn(), cancelKernelPreflight: vi.fn() }));
vi.mock('../../kernel-client.js', () => client);
vi.mock('../../i18n.js', () => ({ t: key => key }));
vi.mock('../notifications.js', () => ({ showNotification: vi.fn() }));

const result = {
    current: { kind: 'mihomo', version: '1.2.3', successes: 3, attempts: 3, medianMs: 23 },
    candidate: { kind: 'sing-box', version: '4.5.6', successes: 0, attempts: 3, medianMs: null },
    outcome: 'different-semantics', elapsedMs: 321,
};

async function preview(probeSlots = [2, 9]) {
    const root = document.createElement('div');
    const ready = { planId: 'opaque', kind: 'sing-box', version: '4.5.6', expiresInSeconds: 30,
        managed: { probeSlots, intent: 'activate', retain: false, staleSeconds: [], impacts: [], dropped: 0,
            selectorDefaults: { status: 'unchecked' } } };
    const dismiss = reviewSwitch(root, () => true, async () => ready, vi.fn());
    await vi.waitFor(() => expect(root.querySelector('.btn-primary').hidden).toBe(false));
    const [start, cancel, apply] = root.querySelectorAll('button');
    return { root, start, cancel, apply, dismiss, output: root.querySelector('output') };
}

afterEach(() => vi.resetAllMocks());

it('probes only the explicitly selected source slot and keeps the plan available', async () => {
    client.cancelKernelPreflight.mockResolvedValue(true);
    client.probeKernel.mockResolvedValue(result);
    const { root, start, apply, output, dismiss } = await preview();
    expect(client.probeKernel).not.toHaveBeenCalled();
    const select = root.querySelector('select');
    select.value = '9';
    start.click();
    start.click();
    apply.click();
    expect(apply.disabled).toBe(true);
    expect(client.switchKernel).not.toHaveBeenCalled();
    expect(client.probeKernel.mock.calls).toEqual([['opaque', 9]]);
    await vi.waitFor(() => expect(apply.disabled).toBe(false));
    expect(output.value).toContain('mihomo 1.2.3 · 3/3 · 23 ms');
    expect(output.value).toContain('sing-box 4.5.6 · 0/3 · –');
    expect(output.value).toContain('321 ms');
    select.value = '2';
    select.dispatchEvent(new Event('change'));
    expect(output.value).toBe('');
    dismiss();
});

it('retires the plan once and discards results after cancellation', async () => {
    const pending = Promise.withResolvers();
    client.cancelKernelPreflight.mockResolvedValue(true);
    client.probeKernel.mockReturnValue(pending.promise);
    const { root, start, cancel, output, dismiss } = await preview();
    start.click();
    cancel.click();
    dismiss();
    pending.resolve(result);
    await pending.promise;
    expect(client.cancelKernelPreflight.mock.calls).toEqual([['opaque']]);
    expect(root.childElementCount).toBe(0);
    expect(output.value).not.toContain('23 ms');
});

it('distinguishes a sanitized prerelease from the same numeric release', async () => {
    client.cancelKernelPreflight.mockResolvedValue(true);
    const { start, output, dismiss } = await preview();
    for (const suffix of ['alpha.1', 'beta', 'rc.1234', 'prerelease']) {
        client.probeKernel.mockResolvedValueOnce({ ...result,
            current: { ...result.current, version: '1.19.35' },
            candidate: { ...result.candidate, version: `1.19.35-${suffix}` },
        });
        start.click();
        await vi.waitFor(() => expect(output.value).toContain(`sing-box 1.19.35-${suffix} ·`));
        expect(output.value).toContain('mihomo 1.19.35 ·');
    }
    dismiss();
});

it('keeps private errors and malformed banners out of the report', async () => {
    client.cancelKernelPreflight.mockResolvedValue(true);
    client.probeKernel.mockRejectedValueOnce('private');
    const { start, output, dismiss } = await preview();
    start.click();
    await vi.waitFor(() => expect(output.value).toBe('kernelExtOperationError'));
    client.probeKernel.mockResolvedValueOnce({ ...result, candidate: { ...result.candidate, kind: 'xray' } });
    start.click();
    await vi.waitFor(() => expect(output.value).toBe('kernelExtOperationError'));
    for (const version of ['private', '1.2.3+private', '1.2.3-alpha.1+private', '1.2.3-rc.12345', '1.2.3-private']) {
        client.probeKernel.mockResolvedValueOnce({ ...result, current: { ...result.current, version } });
        start.click();
        await vi.waitFor(() => expect(output.value).toBe('kernelExtOperationError'));
    }
    dismiss();
    const absent = await preview([]);
    expect(absent.output).toBeNull();
    absent.dismiss();
});
