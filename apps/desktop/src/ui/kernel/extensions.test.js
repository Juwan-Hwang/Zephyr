import { afterEach, expect, it, vi } from 'vitest';

const { api, notify } = vi.hoisted(() => ({
    api: { grant: vi.fn(), list: vi.fn(), install: vi.fn(), cancel: vi.fn(), uninstall: vi.fn(), open: vi.fn(),
        check: vi.fn(), preview: vi.fn(), discard: vi.fn(), apply: vi.fn() },
    notify: vi.fn(),
}));
vi.mock('../../kernel-client.js', () => ({
    listKernels: api.list,
    checkKernelUpdate: api.check,
    preflightKernelVersion: api.preview,
    cancelKernelPreflight: api.discard,
    switchKernel: api.apply,
    setNodeFederation: api.grant,
    installKernel: api.install,
    cancelKernelInstall: api.cancel,
    uninstallKernel: api.uninstall,
}));
vi.mock('../../i18n.js', () => ({ t: (key, vars) => vars ? JSON.stringify([key, vars]) : key }));
vi.mock('../../api.js', () => ({ openUrl: api.open }));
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

const pin = 'v1.14.9';
const next = 'v1.14.10';
const first = 'a'.repeat(64);
const second = 'b'.repeat(64);
const base = { kind: 'example', installed: true, pinnedVersion: pin, installedArchives: { [pin]: first } };

it('offers only the helper at startup and never changes federation on download cancellation', async () => {
    const { appStore } = await import('../state.js');
    const root = mount();
    const info = { run: null, runtimeUnconfirmed: false, profileOverrideKnown: true, nodeFederation: true, evidence: { level: 'stopped' } };
    appStore.set('kernelInfo', info);
    const helper = { ...base, kind: 'sing-box', federationHelper: true, installed: false };
    api.list.mockResolvedValueOnce([base, helper]).mockResolvedValueOnce([{ ...helper, progress: 'downloading' }]).mockResolvedValue([helper]);
    api.install.mockResolvedValueOnce('download');
    const dispose = initKernelExtensions(root);
    await vi.waitFor(() => expect(root.querySelector('[data-action="install"]')).not.toBeNull());
    expect(root.textContent).not.toContain('example');
    root.querySelector('[data-action="install"]').click();
    await vi.waitFor(() => expect(root.querySelector('[data-action="cancel"]')).not.toBeNull());
    root.querySelector('[data-action="cancel"]').click();
    expect(api.cancel).toHaveBeenCalledWith('sing-box', 'download');
    expect(api.grant).not.toHaveBeenCalled();
    root.querySelector('input').click();
    expect(api.grant).toHaveBeenCalledWith(false);
    dispose();
    appStore.set('kernelInfo', null);
});

it.each(['corrupt', 'unknown', 'cleanup'])('retires only the identified %s archive before reinstalling', async state => {
    const root = mount();
    const latest = { tag: next, newerThanPin: true, compatibility: { status: 'supported' } };
    const slot = { latestTag: next, archiveSha256: second };
    const issue = state === 'corrupt'
        ? { storageIssues: [{ ...slot, failure: 'KERNEL_REINSTALL_REQUIRED', repair: 'uninstall-and-reinstall' }] }
        : { unverifiedUpdates: [{ ...slot, cleanupOnly: state === 'cleanup' }] };
    api.list.mockResolvedValueOnce([{ ...base, latest, ...issue }]).mockResolvedValue([{ ...base, latest }]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.textContent).toContain(second.slice(0, 12)));
    expect(root.textContent).toContain(state === 'corrupt' ? 'kernelExtRepair' : 'subVersionUnverified');
    expect(root.querySelector('[data-action="version"]')).toBeNull();
    if (state !== 'cleanup') expect(root.querySelector('[data-action="update"]')).toBeNull();
    root.querySelector(`[data-archive="${second}"]`).click();
    await vi.waitFor(() => expect(root.textContent).not.toContain(second.slice(0, 12)));
    expect(api.uninstall).toHaveBeenCalledExactlyOnceWith(base.kind, next, { archiveSha256: second, cleanupOnly: state === 'cleanup' });
    expect(api.install).not.toHaveBeenCalled();
    expect(root.querySelector('[data-action="update"]')).not.toBeNull();
    dispose();
});

it('never removes an active corrupt archive or treats it as a switch target', async () => {
    const root = mount();
    api.list.mockResolvedValue([{ ...base, activeArchive: second, installedArchives: { [pin]: first, [next]: second },
        storageIssues: [{ latestTag: next, archiveSha256: second, failure: 'KERNEL_REINSTALL_REQUIRED', repair: 'uninstall-and-reinstall' }] }]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.textContent).toContain('kernelExtRepair'));
    expect(root.querySelector(`[data-tag="${next}"]`)).toBeNull();
    dispose();
});

it.each(['supported', 'too-new'])('checks explicitly and restricts installs to a compatible update (%s)', async status => {
    const root = mount();
    const latest = { tag: next, newerThanPin: true, compatibility: { status } };
    api.list.mockResolvedValueOnce([base]).mockResolvedValue([{ ...base, latest }]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.querySelector('[data-action="check"]')).not.toBeNull());
    expect(api.check).not.toHaveBeenCalled();
    root.querySelector('[data-action="check"]').click();
    await vi.waitFor(() => expect(root.textContent).toContain(next));
    expect(api.check).toHaveBeenCalledWith('example');
    expect(api.install).not.toHaveBeenCalled();
    const button = root.querySelector('[data-action="update"]');
    if (status === 'supported') {
        button.click();
        await vi.waitFor(() => expect(api.install).toHaveBeenCalledWith('example', next));
    } else {
        expect(root.textContent).toContain('kernelCatalogBlocked');
        expect(button).toBeNull();
    }
    expect(api.preview).not.toHaveBeenCalled();
    expect(api.apply).not.toHaveBeenCalled();
    dispose();
});

it.each([true, false])('reviews the exact alternative build, never the active one (rollback=%s)', async rollback => {
    const { appStore } = await import('../state.js');
    const root = mount();
    const run = { session: 'local', instance: 2, apply: 3 };
    const info = { run, runtimeUnconfirmed: false, kind: 'example', version: rollback ? next : pin };
    appStore.set('kernelInfo', info);
    const target = rollback ? pin : next;
    api.list.mockResolvedValue([{ ...base, installedArchives: { [pin]: first, [next]: second }, activeArchive: rollback ? second : first }]);
    api.preview.mockResolvedValue({ planId: 'checked', version: target, kind: info.kind, expiresInSeconds: 60,
        managed: { intent: 'restart', impacts: [], retain: false, dropped: 0, staleSeconds: [], selectorDefaults: { status: 'unchecked' } } });
    api.discard.mockResolvedValue(true);
    api.apply.mockResolvedValue({ status: 'observing' });
    const dispose = initKernelExtensions();
    try {
        await vi.waitFor(() => expect(root.textContent).toContain(`${info.version} · kernelRunning`));
        const options = root.querySelectorAll('[data-action="version"]');
        expect(options).toHaveLength(1);
        expect(options[0].textContent).toBe(rollback ? 'kernelPreviewRollback' : 'ruleLibraryPreview');
        options[0].click();
        expect(api.preview).toHaveBeenCalledWith('example', target, rollback ? first : second, run, expect.any(AbortSignal));
        const review = root.nextElementSibling;
        await vi.waitFor(() => expect(review.textContent).toContain('kernelExtChecked'));
        expect(api.apply).not.toHaveBeenCalled();
        if (rollback) {
            review.querySelector('.btn-primary').click();
            await vi.waitFor(() => expect(api.apply).toHaveBeenCalledWith('checked'));
        } else {
            appStore.set('kernelInfo', { ...info, run: { ...run, instance: 3 } });
            await vi.waitFor(() => expect(api.discard).toHaveBeenCalledWith('checked'));
            expect(api.apply).not.toHaveBeenCalled();
        }
    } finally {
        dispose();
        appStore.set('kernelInfo', null);
    }
});

it('labels install-only extensions before download and keeps removal available', async () => {
    const root = mount();
    api.list.mockResolvedValue([
        { kind: 'one', installed: false, activationSupported: false, pinnedDownloadBytes: 1000 },
        { kind: 'two', installed: true, activationSupported: false, balancerAccess: 'no_private_transport' },
        { kind: 'three', installed: false, activationSupported: true },
    ]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.children).toHaveLength(3));
    const [available, installed, supported] = root.children;
    expect(available.textContent).toContain('kernelExtInstallOnly');
    expect(available.querySelector('[data-action="install"]').disabled).toBe(false);
    expect(installed.textContent).toContain('kernelExtInstallOnly');
    expect(installed.querySelector('[data-action="uninstall"]').disabled).toBe(false);
    expect(supported.textContent).not.toContain('kernelExtInstallOnly');
    dispose();
});

it('explains unavailable balancer controls independently of installation status', async () => {
    const root = mount();
    api.list.mockResolvedValue([
        { kind: 'example', installed: true, balancerAccess: 'no_private_transport' },
        { kind: 'another', installed: false, balancerAccess: 'requires_runtime_verification' },
    ]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.children).toHaveLength(2));
    expect(root.firstElementChild.textContent).toContain('kernelExtNoPrivateTransport');
    expect(root.lastElementChild.textContent).not.toContain('kernelExtNoPrivateTransport');
    dispose();
});

it('shows pinned sources for all families but only offers extension installation', async () => {
    const root = mount();
    api.list.mockResolvedValue([
        { kind: 'mihomo', bundled: true, pinnedVersion: 'v1.19.35', license: 'Gpl3', sourceRepo: 'MetaCubeX/mihomo' },
        { kind: 'sing-box', bundled: false, pinnedVersion: 'v1.14.10', license: 'Gpl3OrLaterWithNameClause',
            sourceRepo: 'SagerNet/sing-box', installed: false, progress: 'idle', pinnedDownloadBytes: 1000, downloadBytes: 1 },
        { kind: 'xray', bundled: false, pinnedVersion: 'v26.12.22', license: 'Mpl2', sourceRepo: 'XTLS/Xray-core', pinnedDownloadBytes: null },
    ]);
    api.open.mockResolvedValue(undefined);
    api.install.mockResolvedValue('ticket');
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.textContent).toContain('sing-box'));
    const [bundled, extension, unsupported] = root.children;
    expect(bundled.textContent).toContain('GPL-3.0');
    expect(bundled.querySelector('[data-action]')).toBeNull();
    expect(extension.textContent).toContain('GPL-3.0-or-later (kernelNameClause)');
    expect(unsupported.textContent).toContain('MPL-2.0');
    expect(unsupported.querySelector('[data-action="install"]').disabled).toBe(true);
    expect(api.open).not.toHaveBeenCalled();
    extension.querySelector('button:not([data-action])').click();
    expect(api.open).toHaveBeenCalledWith('https://github.com/SagerNet/sing-box/tree/v1.14.10');
    const install = extension.querySelector('button[data-action="install"]');
    expect(install.textContent).toContain('1.00 KB');
    install.click();
    await vi.waitFor(() => expect(api.install).toHaveBeenCalledWith('sing-box'));
    dispose();
});

it('never opens a custom URL or path from malformed source metadata', async () => {
    const root = mount();
    api.list.mockResolvedValue([
        { kind: 'a', bundled: true, license: 'Mpl2', sourceRepo: 'evil.test@other.test/core', pinnedVersion: 'v1.2.3' },
        { kind: 'b', bundled: true, license: 'Gpl3', sourceRepo: 'owner/core', pinnedVersion: 'v1.2.3/../../other' },
    ]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.children).toHaveLength(2));
    expect(root.querySelector('button')).toBeNull();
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

it('blocks downloads independently of helper support and preserves local removal and repair state', async () => {
    const { appStore } = await import('../state.js');
    const root = mount();
    appStore.set('kernelInfo', { disconnectProtection: 'required_unavailable' });
    api.list.mockResolvedValue([{ kind: 'new' }, { kind: 'broken', inventoryIssue: true }, { kind: 'local', installed: true }]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.children).toHaveLength(3));
    const [add, repair, remove] = root.querySelectorAll('button');
    expect(add.disabled).toBe(true);
    expect(remove.disabled).toBe(false);
    add.click();
    expect(api.install).not.toHaveBeenCalled();
    appStore.set('kernelInfo', { disconnectProtection: 'unsupported' });
    expect(add.disabled).toBe(false);
    expect(repair.disabled).toBe(true);
    dispose();
    appStore.set('kernelInfo', null);
});

it('shows only the active mapping and clears it on retirement or uncertainty', async () => {
    const { appStore } = await import('../state.js');
    const root = mount();
    root.insertAdjacentHTML('afterend', '<div id="kernel-federation" hidden><input type="checkbox"><p id="kernel-node-assignments"></p></div>');
    const summary = document.getElementById('kernel-node-assignments');
    const info = {
        nodeFederation: false, federated: true, runtimeUnconfirmed: false,
        run: { session: 'current', instance: 1, apply: 2 },
        nodeAssignments: { primary: 98, helper: 2, node: 'private' },
    };
    api.list.mockResolvedValue([]);
    appStore.set('kernelInfo', info);
    const dispose = initKernelExtensions();
    expect(summary.hidden).toBe(false);
    expect(JSON.parse(summary.textContent)).toEqual(['kernelNodeAssignments', { primary: 98, helper: 2 }]);
    for (const patch of [
        { run: null }, { runtimeUnconfirmed: true }, { nodeFederation: true, federated: false },
        { nodeAssignments: undefined }, { nodeAssignments: { primary: -1, helper: 2 } },
    ]) {
        appStore.set('kernelInfo', { ...info, ...patch });
        await vi.waitFor(() => expect(summary.hidden).toBe(true));
        expect(summary.textContent).toBe('');
        appStore.set('kernelInfo', info);
        await vi.waitFor(() => expect(summary.hidden).toBe(false));
    }
    expect(api.grant).not.toHaveBeenCalled();
    dispose();
    appStore.set('kernelInfo', null);
});

it('shows the host default before installation and persists an explicit opt-out', async () => {
    const { appStore } = await import('../state.js');
    const root = mount();
    root.insertAdjacentHTML('afterend', '<div id="kernel-federation" hidden><input type="checkbox"></div>');
    const toggle = document.querySelector('input');
    const info = { nodeFederation: true, runtimeUnconfirmed: false, profileOverrideKnown: true };
    appStore.set('kernelInfo', info);
    api.list.mockResolvedValue([{ kind: 'sing-box', federationHelper: true, installed: false }]);
    api.grant.mockImplementationOnce(async () => appStore.set('kernelInfo', { ...info, nodeFederation: false }));
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.textContent).toContain('sing-box'));
    expect(toggle.parentElement.hidden).toBe(false);
    expect(toggle.checked).toBe(true);
    expect(api.grant).not.toHaveBeenCalled();
    toggle.click();
    await vi.waitFor(() => expect(toggle.checked).toBe(false));
    expect(api.grant).toHaveBeenCalledWith(false);
    dispose();
    appStore.set('kernelInfo', null);
});

it('requires a local build to enable and allows revocation after removal', async () => {
    const { appStore } = await import('../state.js');
    const root = mount();
    root.insertAdjacentHTML('afterend', '<div id="kernel-federation" hidden><input type="checkbox"></div>');
    const toggle = document.querySelector('input');
    const info = { nodeFederation: false, runtimeUnconfirmed: false, profileOverrideKnown: true };
    appStore.set('kernelInfo', info);
    api.list.mockResolvedValue([{ kind: 'sing-box', installed: false }]);
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(root.textContent).toContain('sing-box'));
    expect(toggle.disabled).toBe(true);
    appStore.set('kernelInfo', { ...info, nodeFederation: true });
    await vi.waitFor(() => expect(toggle.checked).toBe(true));
    api.grant.mockRejectedValueOnce(new Error('secret'));
    toggle.click();
    await vi.waitFor(() => expect(api.grant).toHaveBeenCalledWith(false));
    expect(toggle.checked).toBe(true);
    expect(notify).toHaveBeenCalledWith('kernelExtOperationError', 'error');
    dispose();
    appStore.set('kernelInfo', null);
});

it('enables only the helper identified by the host, independently of its display name', async () => {
    const { appStore } = await import('../state.js');
    const root = mount();
    root.insertAdjacentHTML('afterend', '<div id="kernel-federation" hidden><input type="checkbox"></div>');
    const toggle = document.querySelector('input');
    const info = { nodeFederation: false, runtimeUnconfirmed: false, profileOverrideKnown: true };
    appStore.set('kernelInfo', info);
    api.list.mockResolvedValue([{ kind: 'example', federationHelper: true, installed: true }]);
    api.grant.mockImplementationOnce(async () => appStore.set('kernelInfo', { ...info, nodeFederation: true }));
    const dispose = initKernelExtensions();
    await vi.waitFor(() => expect(toggle.disabled).toBe(false));
    toggle.click();
    await vi.waitFor(() => expect(toggle.checked).toBe(true));
    expect(api.grant).toHaveBeenCalledWith(true);
    dispose();
    appStore.set('kernelInfo', null);
});
