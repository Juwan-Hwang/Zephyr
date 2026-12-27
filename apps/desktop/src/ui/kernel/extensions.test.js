import { afterEach, expect, it, vi } from 'vitest';

const { api, notify } = vi.hoisted(() => ({
    api: { list: vi.fn(), install: vi.fn(), cancel: vi.fn(), uninstall: vi.fn() },
    notify: vi.fn(),
}));
vi.mock('../../kernel-client.js', () => ({
    listKernels: api.list,
    installKernel: api.install,
    cancelKernelInstall: api.cancel,
    uninstallKernel: api.uninstall,
}));
vi.mock('../../i18n.js', () => ({ t: key => key }));
vi.mock('../notifications.js', () => ({ showNotification: notify }));

const { initKernelExtensions } = await import('./extensions.js');
afterEach(() => {
    document.body.replaceChildren();
    vi.clearAllMocks();
});

function mount() {
    document.body.innerHTML = '<div id="kernel-extensions"></div>';
    return document.getElementById('kernel-extensions');
}

it('lists only extensions and starts the pinned install operation', async () => {
    const root = mount();
    api.list.mockResolvedValue([
        { kind: 'mihomo', bundled: true },
        { kind: 'sing-box', bundled: false, pinnedVersion: '1.14.10', installed: false, progress: 'idle' },
    ]);
    api.install.mockResolvedValue('ticket');
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.textContent).toContain('sing-box'));
    expect(root.textContent).not.toContain('mihomo');
    root.querySelector('button[data-action="install"]').click();
    await vi.waitFor(() => expect(api.install).toHaveBeenCalledWith('sing-box'));
    dispose();
});

it('offers uninstall for an installed extension and releases its listener', async () => {
    const root = mount();
    api.list.mockResolvedValue([{ kind: 'sing-box', bundled: false, pinnedVersion: '1.14.10', installed: true, progress: 'idle' }]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.querySelector('button[data-action="uninstall"]')).not.toBeNull());
    root.querySelector('button[data-action="uninstall"]').click();
    await vi.waitFor(() => expect(api.uninstall).toHaveBeenCalledWith('sing-box'));
    dispose();
});

it('shows failed installs without exposing details and keeps retry available', async () => {
    const root = mount();
    api.list
        .mockResolvedValueOnce([{ kind: 'sing-box', bundled: false, pinnedVersion: '1.14.10', installed: false, progress: 'idle' }])
        .mockResolvedValue([{ kind: 'sing-box', bundled: false, pinnedVersion: '1.14.10', installed: false, progress: 'failed', transferIssue: 'secret path' }]);
    api.install.mockResolvedValue('ticket');
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.querySelector('button[data-action="install"]')).not.toBeNull());
    root.querySelector('button[data-action="install"]').click();
    await vi.waitFor(() => expect(root.textContent).toContain('kernelExtOperationError'));
    expect(root.textContent).not.toContain('secret path');
    expect(root.querySelector('button[data-action="install"]')).not.toBeNull();
    expect(notify).toHaveBeenCalledWith('kernelExtOperationError', 'error');
    dispose();
});
