import { afterEach, expect, it, vi } from 'vitest';

const { api, notify } = vi.hoisted(() => ({
    api: { preview: vi.fn(), preflight: vi.fn(), activate: vi.fn() },
    notify: vi.fn(),
}));
vi.mock('../../kernel-client.js', () => ({
    previewNativeKernel: api.preview,
    preflightNativeKernel: api.preflight,
    activateNativeKernel: api.activate,
}));
vi.mock('../notifications.js', () => ({ showNotification: notify }));

const { initNativeKernelAction } = await import('./native.js');
afterEach(() => {
    document.body.replaceChildren();
    vi.clearAllMocks();
});

function button() {
    document.body.innerHTML = '<button id="kernel-run-native" type="button"></button>';
    return /** @type {HTMLButtonElement} */ (document.getElementById('kernel-run-native'));
}

it('does not open the native picker when required protection is unavailable', async () => {
    const { appStore } = await import('../state.js');
    const control = button();
    appStore.set('kernelInfo', { disconnectProtection: 'required_unavailable' });
    const dispose = initNativeKernelAction();
    expect(control.disabled).toBe(true);
    control.click();
    expect(api.preview).not.toHaveBeenCalled();
    appStore.set('kernelInfo', { disconnectProtection: 'unsupported' });
    expect(control.disabled).toBe(false);
    dispose();
    appStore.set('kernelInfo', null);
});

it('checks and activates only the opaque plan returned by the host', async () => {
    const control = button();
    api.preview.mockResolvedValue({ operationId: 'operation' });
    api.preflight.mockResolvedValue({ planId: 'plan' });
    api.activate.mockResolvedValue({ status: 'observing' });
    const dispose = initNativeKernelAction();

    control.click();
    await vi.waitFor(() => expect(api.activate).toHaveBeenCalledOnce());
    expect(api.preview).toHaveBeenCalledWith();
    expect(api.preflight).toHaveBeenCalledWith('operation');
    expect(api.activate).toHaveBeenCalledWith('plan');
    expect(notify).toHaveBeenCalledWith(expect.any(String), 'success');
    dispose();
});

it('coalesces repeated clicks and re-enables after a failed host operation', async () => {
    const control = button();
    api.preview.mockRejectedValue(new Error('private path details'));
    initNativeKernelAction();

    control.click();
    control.click();
    expect(control.disabled).toBe(true);
    await vi.waitFor(() => expect(control.disabled).toBe(false));
    expect(api.preview).toHaveBeenCalledOnce();
    expect(notify).toHaveBeenCalledWith(expect.any(String), 'error');
    expect(notify.mock.calls[0][0]).not.toContain('private path details');
});

it('removes its event listener during settings teardown', () => {
    const control = button();
    const dispose = initNativeKernelAction();
    dispose();
    control.click();
    expect(api.preview).not.toHaveBeenCalled();
});

it('does not report a rolled-back native activation as running', async () => {
    const control = button();
    api.preview.mockResolvedValue({ operationId: 'operation' });
    api.preflight.mockResolvedValue({ planId: 'plan' });
    api.activate.mockResolvedValue({ status: 'rolled_back' });
    initNativeKernelAction();
    control.click();
    await vi.waitFor(() => expect(notify).toHaveBeenCalledWith(expect.any(String), 'error'));
});
