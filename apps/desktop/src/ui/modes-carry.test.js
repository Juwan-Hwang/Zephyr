import { describe, it, expect, vi, beforeEach } from 'vitest';

const api = {
    invoke: vi.fn(),
    ownsWriteRun: vi.fn(() => true),
    bundledWriteRun: vi.fn(() => ({ session: 'local', instance: 2, apply: 3 })),
    closeAllConnections: vi.fn(async () => {}),
    // The raw send; switchProxyResult below checks canSend at its turn first.
    switchProxy: vi.fn(),
    SWITCH_BUSY: 'busy',
    switchProxyResult: vi.fn(async (group, node, opts = {}) => {
        if (opts.canSend && !opts.canSend()) return { ok: false, reason: 'busy' };
        return { ok: Boolean(await api.switchProxy(group, node)), reason: null };
    }),
    getProxies: vi.fn(async () => ({ proxies: {} })),
    SPECIAL_PROXY_NAMES: new Set(['DIRECT', 'REJECT', 'COMPATIBLE', 'PASS']),
    proxySwitchMark: vi.fn(() => 0), settleProxySwitches: vi.fn(async () => true), coreReplacements: vi.fn(() => 0),
    proxySwitchedSince: vi.fn(() => false),
};
vi.mock('../api.js', () => api);
vi.mock('./proxy-groups.js', () => ({ fetchProxyGroups: vi.fn() }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('../i18n.js', () => ({ translations: { en: {} }, currentLang: 'en' }));
vi.mock('./cache.js', () => ({ invalidateSettingsCache: vi.fn(), invalidateProxiesCache: vi.fn(), invalidateConfigCacheOnly: vi.fn() }));
vi.mock('./events.js', () => ({ Bus: { emit: vi.fn(), on: vi.fn() }, Events: { MODE_CHANGED: 'mode-changed' } }));
vi.mock('../utils/logger.js', () => ({ modesLogger: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() } }));
const store = new Map();
vi.mock('./state.js', () => ({ appStore: { get: (k) => store.get(k), set: (k, v) => store.set(k, v) } }));
vi.mock('./proxies.js', () => ({ refreshProxies: vi.fn(async () => {}), syncCoreConfig: vi.fn(async () => {}) }));

const { applyMode } = await import('./modes.js');
const groups = await import('./proxy-groups.js');
const { appStore } = await import('./state.js');
const { noteKnownSelection, knownSelection } = await import('./known-selection.js');

describe('carrying the node over on a mode switch', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        api.coreReplacements.mockReturnValue(0);
        api.ownsWriteRun.mockReturnValue(true);
        api.proxySwitchedSince.mockReset();
        api.proxySwitchedSince.mockReturnValue(false);
        appStore.set('isNetworkUpdating', false);
        appStore.set('uiGroupName', 'GLOBAL');
        appStore.set('knownSelections', []);
        api.invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: 'a.yaml' } : null));
        api.switchProxy.mockResolvedValue(true);
        // A test that ends before both reads leaves no read queued for the next.
        groups.fetchProxyGroups.mockReset();
        // Resolve both modes from the same snapshot before the mode write.
        groups.fetchProxyGroups
            .mockResolvedValueOnce({ current: 'node-b.example.com', uiGroupName: 'GLOBAL', proxies: [] })
            .mockResolvedValueOnce({ current: 'node-a.example.com', uiGroupName: 'Proxy', proxies: ['node-a.example.com', 'node-b.example.com'] });
    });

    it('binds the mode command to the run at click and keeps existing connections', async () => {
        await expect(applyMode('rule')).resolves.toBe('ok');
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', {
            mode: 'rule',
            run: api.bundledWriteRun(),
            globalTarget: null,
            ruleCarry: { group: 'Proxy', previous: 'node-a.example.com', target: 'node-b.example.com' },
        });
        expect(api.closeAllConnections).not.toHaveBeenCalled();
    });

    it('does not issue a mode write with no confirmed run', async () => {
        api.bundledWriteRun.mockReturnValueOnce(null);
        await expect(applyMode('direct')).resolves.toBe(false);
        expect(api.invoke).not.toHaveBeenCalled();
    });

    it.each(['profile', 'groups', 'response'])('drops a replacement during %s without publishing or carrying a mode', async stage => {
        appStore.set('currentOutboundMode', 'global');
        if (stage === 'profile') api.coreReplacements.mockReturnValueOnce(0).mockReturnValue(1);
        if (stage === 'groups') groups.fetchProxyGroups.mockReset().mockImplementationOnce(async () => {
            api.coreReplacements.mockReturnValue(1);
            return { current: 'node-b.example.com' };
        });
        if (stage === 'response') api.invoke.mockImplementation(async cmd => {
            if (cmd === 'switch_mode') api.coreReplacements.mockReturnValue(1);
            return { last_config: 'a.yaml' };
        });
        await expect(applyMode('rule')).resolves.toBe(false);
        expect(api.invoke.mock.calls.filter(([cmd]) => cmd === 'switch_mode')).toHaveLength(stage === 'response' ? 1 : 0);
        expect(appStore.get('currentOutboundMode')).toBe('global');
        expect(appStore.get('isNetworkUpdating')).toBe(false);
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(api.closeAllConnections).not.toHaveBeenCalled();
    });

    it('does not carry a node after a same-process reload while reading the target', async () => {
        groups.fetchProxyGroups.mockReset().mockResolvedValueOnce({ current: 'node-b.example.com', uiGroupName: 'GLOBAL' })
            .mockImplementationOnce(async () => {
                api.ownsWriteRun.mockReturnValue(false);
                return { current: 'other', uiGroupName: 'Proxy', proxies: ['node-b.example.com'] };
            });
        await expect(applyMode('rule')).resolves.toBe(false);
        expect(api.switchProxy).not.toHaveBeenCalled();
    });

    it('drops the cached group reads and redraws the list after a switch the backend reports as failed', async () => {
        const cache = await import('./cache.js');
        const proxies = await import('./proxies.js');
        proxies.refreshProxies.mockClear();
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'switch_mode') throw new Error('settings write failed');
            return null;
        });
        await expect(applyMode('direct')).rejects.toThrow('settings write failed');
        expect(cache.invalidateProxiesCache).toHaveBeenCalled();
        expect(cache.invalidateConfigCacheOnly).toHaveBeenCalled();
        expect(proxies.syncCoreConfig).toHaveBeenCalled();
        expect(proxies.refreshProxies).toHaveBeenCalled();
    });

    it.each([null, 'DIRECT', 'REJECT'])('opens GLOBAL when %s does not need carrying', async (current) => {
        appStore.set('uiGroupName', 'Proxy');
        groups.fetchProxyGroups.mockReset();
        groups.fetchProxyGroups.mockResolvedValueOnce({ current, uiGroupName: 'Proxy', proxies: [] });
        await expect(applyMode('global')).resolves.toBe('ok');
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', { mode: 'global', run: api.bundledWriteRun(), globalTarget: null });
        expect(appStore.get('uiGroupName')).toBe('GLOBAL');
        expect(api.switchProxy).not.toHaveBeenCalled();
    });

    it('passes the currently selected node so GLOBAL can pin it before mode activation', async () => {
        groups.fetchProxyGroups.mockReset()
            .mockResolvedValueOnce({ current: 'node-b.example.com', uiGroupName: 'Proxy', proxies: [] })
            .mockResolvedValueOnce({ current: 'node-b.example.com', uiGroupName: 'GLOBAL', proxies: ['node-b.example.com'] });
        await expect(applyMode('global')).resolves.toBe('ok');
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', {
            mode: 'global',
            run: api.bundledWriteRun(),
            globalTarget: 'node-b.example.com',
        });
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(knownSelection('a.yaml', 'GLOBAL')?.node).toBe('node-b.example.com');
    });

    it.each(['selection', 'profile', 'run'])('cancels a stale GLOBAL carry after a newer %s', async change => {
        api.settleProxySwitches.mockImplementationOnce(async () => {
            if (change === 'selection') api.proxySwitchedSince.mockReturnValue(true);
            if (change === 'run') api.ownsWriteRun.mockReturnValue(false);
            if (change === 'profile') api.invoke.mockResolvedValue({ last_config: 'b.yaml' });
        });
        await expect(applyMode('global')).resolves.toBe(false);
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
        expect(api.switchProxy).not.toHaveBeenCalled();
    });

    it('does not overwrite a later choice after the GLOBAL acknowledgement', async () => {
        api.invoke.mockImplementation(async cmd => {
            if (cmd === 'switch_mode') api.proxySwitchedSince.mockReturnValue(true);
            return { last_config: 'a.yaml' };
        });
        await expect(applyMode('global')).resolves.toBe('ok');
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('update_proxy_selection');
        expect(api.switchProxy).not.toHaveBeenCalled();
    });

    it('records the carried node as the known choice of the running profile', async () => {
        noteKnownSelection('a.yaml', { group: 'Proxy', node: 'node-a.example.com' });
        await expect(applyMode('rule')).resolves.toBe('ok');
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', expect.objectContaining({
            ruleCarry: { group: 'Proxy', previous: 'node-a.example.com', target: 'node-b.example.com' },
        }));
        expect(knownSelection('a.yaml', 'Proxy')).toEqual({ profile: 'a.yaml', group: 'Proxy', node: 'node-b.example.com' });
    });

    it('drops the cached node list once the node is carried, before redrawing it', async () => {
        const cache = await import('./cache.js');
        const proxies = await import('./proxies.js');
        cache.invalidateProxiesCache.mockClear();
        proxies.refreshProxies.mockClear();
        api.switchProxy.mockImplementation(async () => {
            expect(cache.invalidateProxiesCache).not.toHaveBeenCalled();
            return true;
        });
        await expect(applyMode('rule', { silent: true })).resolves.toBe('ok');
        expect(cache.invalidateProxiesCache).toHaveBeenCalled();
        await vi.waitFor(() => expect(proxies.refreshProxies).toHaveBeenCalled());
        expect(cache.invalidateProxiesCache.mock.invocationCallOrder.at(-1)).toBeLessThan(proxies.refreshProxies.mock.invocationCallOrder[0]);
    });

    it('saves the carried node, so a restart restores it', async () => {
        await applyMode('rule');
        expect(api.invoke).toHaveBeenCalledWith('update_proxy_selection', {
            profileName: 'a.yaml', nodeName: 'node-b.example.com', groupName: 'Proxy',
        });
    });

    it('does not switch when the running profile cannot be read', async () => {
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'get_settings') throw new Error('settings unavailable');
            return null;
        });
        await expect(applyMode('rule')).rejects.toThrow();
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
        expect(api.switchProxy).not.toHaveBeenCalled();
    });

    it('does not switch while a node switch sent before it is still on its way', async () => {
        api.proxySwitchedSince.mockReturnValueOnce(true);
        await expect(applyMode('rule')).resolves.toBe(false);
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
        expect(api.switchProxy).not.toHaveBeenCalled();
    });

    it('records nothing when another profile runs once the switch is done', async () => {
        const running = ['a.yaml', 'a.yaml', 'b.yaml'];
        api.invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: running.shift() ?? 'b.yaml' } : null));
        await applyMode('rule');
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', expect.objectContaining({
            ruleCarry: { group: 'Proxy', previous: 'node-a.example.com', target: 'node-b.example.com' },
        }));
        expect(knownSelection('a.yaml')).toBeNull();
        expect(knownSelection('b.yaml')).toBeNull();
    });

    it('does not send the node when another profile runs once the switches settle', async () => {
        // The profile read again after the wait for pending switches is another one.
        const running = ['a.yaml', 'b.yaml'];
        api.invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: running.shift() ?? 'b.yaml' } : null));
        await expect(applyMode('rule')).resolves.toBe(false);
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
        expect(knownSelection('b.yaml')).toBeNull();
    });

    it('keeps a choice the user made while the node was carried over', async () => {
        api.invoke.mockImplementation(async cmd => {
            if (cmd !== 'switch_mode') return { last_config: 'a.yaml' };
            noteKnownSelection('a.yaml', { group: 'Proxy', node: 'node-c.example.com' });
            return true;
        });
        await applyMode('rule');
        expect(knownSelection('a.yaml', 'Proxy')?.node).toBe('node-c.example.com');
    });

    it('keeps a choice recorded while the running profile was read', async () => {
        let reads = 0;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd !== 'get_settings') return null;
            // A node click lands during the first read, before the switch.
            if (reads++ === 0) noteKnownSelection('a.yaml', { group: 'Proxy', node: 'node-c.example.com' });
            return { last_config: 'a.yaml' };
        });
        // The click is newer: the carried node is not switched to.
        await expect(applyMode('rule')).resolves.toBe(false);
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(knownSelection('a.yaml', 'Proxy')?.node).toBe('node-c.example.com');
    });

    it('keeps a choice made while the node to carry was read', async () => {
        const answers = [
            { current: 'node-b.example.com', uiGroupName: 'GLOBAL', proxies: [] },
            { current: 'node-a.example.com', uiGroupName: 'Proxy', proxies: ['node-a.example.com', 'node-b.example.com'] },
        ];
        groups.fetchProxyGroups.mockReset();
        groups.fetchProxyGroups.mockImplementation(async () => {
            // A node click lands while the current node is read, before the mode request.
            if (answers.length === 2) noteKnownSelection('a.yaml', { group: 'Proxy', node: 'node-c.example.com' });
            return answers.shift() ?? null;
        });
        await applyMode('rule');
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(knownSelection('a.yaml', 'Proxy')?.node).toBe('node-c.example.com');
    });

    it('still carries the node when a late save of that same node lands meanwhile', async () => {
        let reads = 0;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd !== 'get_settings') return null;
            // The card switch to node-b, taken before the mode change, saves now.
            if (reads++ === 0) noteKnownSelection('a.yaml', { group: 'GLOBAL', node: 'node-b.example.com' });
            return { last_config: 'a.yaml' };
        });
        await expect(applyMode('rule')).resolves.toBe('ok');
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', expect.objectContaining({
            ruleCarry: { group: 'Proxy', previous: 'node-a.example.com', target: 'node-b.example.com' },
        }));
        expect(knownSelection('a.yaml', 'Proxy')?.node).toBe('node-b.example.com');
    });

    it('still records its node when a choice lands for another profile meanwhile', async () => {
        api.invoke.mockImplementation(async cmd => {
            if (cmd !== 'switch_mode') return { last_config: 'a.yaml' };
            noteKnownSelection('b.yaml', { group: 'Proxy', node: 'node-c.example.com' });
            return true;
        });
        await applyMode('rule');
        expect(knownSelection('a.yaml', 'Proxy')?.node).toBe('node-b.example.com');
        expect(knownSelection('b.yaml', 'Proxy')?.node).toBe('node-c.example.com');
    });

    it('leaves a group the user opened while the running profile was read', async () => {
        let reads = 0;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd !== 'get_settings') return null;
            if (reads++ === 0) appStore.set('uiGroupName', 'Streaming');
            return { last_config: 'a.yaml' };
        });
        await applyMode('rule');
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', expect.objectContaining({
            ruleCarry: { group: 'Proxy', previous: 'node-a.example.com', target: 'node-b.example.com' },
        }));
        expect(appStore.get('uiGroupName')).toBe('Streaming');
    });

    it('leaves a group the user opened while the switch ran', async () => {
        api.invoke.mockImplementation(async cmd => {
            if (cmd !== 'switch_mode') return { last_config: 'a.yaml' };
            appStore.set('uiGroupName', 'Streaming');
            return true;
        });
        await applyMode('rule');
        expect(appStore.get('uiGroupName')).toBe('Streaming');
    });
    it('carries into the group the node was read from, not one opened later', async () => {
        groups.fetchProxyGroups.mockReset();
        groups.fetchProxyGroups.mockImplementation(async ({ preferredGroupName }) => {
            if (groups.fetchProxyGroups.mock.calls.length === 1) {
                // The user opens another group right after the node is read.
                appStore.set('uiGroupName', 'Streaming');
                return { current: 'node-b.example.com', uiGroupName: 'GLOBAL', proxies: [] };
            }
            return { current: 'node-a.example.com', uiGroupName: preferredGroupName, proxies: ['node-b.example.com'] };
        });
        await applyMode('global');
        expect(groups.fetchProxyGroups).toHaveBeenCalledTimes(1);
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', {
            mode: 'global', run: api.bundledWriteRun(), globalTarget: 'node-b.example.com',
        });
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(appStore.get('uiGroupName')).toBe('Streaming');
    });

    it('carries nothing into a profile that came up after the node was read', async () => {
        const running = ['a.yaml', 'b.yaml'];
        api.invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: running.shift() ?? 'b.yaml' } : null));
        await expect(applyMode('rule')).resolves.toBe(false);
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(api.invoke).not.toHaveBeenCalledWith('update_proxy_selection', expect.anything());
    });

    it('reads the running profile before the node', async () => {
        await applyMode('rule');
        const firstSettingsRead = api.invoke.mock.calls.findIndex(([cmd]) => cmd === 'get_settings');
        expect(api.invoke.mock.invocationCallOrder[firstSettingsRead])
            .toBeLessThan(groups.fetchProxyGroups.mock.invocationCallOrder[0]);
    });
    it('aborts before the command if a switch does not settle', async () => {
        api.settleProxySwitches.mockResolvedValueOnce(false);
        await expect(applyMode('rule')).resolves.toBe(false);
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
    });

    it('checks the default DIRECT before Rule and preserves Global on a refusal', async () => {
        const data = { proxies: { GLOBAL: { now: 'node-b' }, Proxy: { now: 'DIRECT' } } };
        appStore.set('currentOutboundMode', 'global');
        groups.fetchProxyGroups.mockReset()
            .mockResolvedValueOnce({ current: 'node-b', uiGroupName: 'GLOBAL', data })
            .mockResolvedValueOnce({ current: 'DIRECT', uiGroupName: 'Proxy' });
        api.invoke.mockImplementation(async cmd => {
            if (cmd === 'switch_mode') throw new Error('selection refused');
            return { last_config: 'a.yaml' };
        });
        await expect(applyMode('rule')).rejects.toThrow('selection refused');
        expect(groups.fetchProxyGroups).toHaveBeenLastCalledWith({
            preferredGroupName: 'GLOBAL', existingData: data, existingConfig: { mode: 'rule' },
        });
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', {
            mode: 'rule', run: api.bundledWriteRun(), globalTarget: null,
            ruleCarry: { group: 'Proxy', previous: 'DIRECT', target: 'node-b' },
        });
        expect(appStore.get('currentOutboundMode')).toBe('global');
        expect(api.switchProxy).not.toHaveBeenCalled();
        expect(knownSelection('a.yaml')).toBeNull();
    });

    it('keeps Global when the current exit is unknown', async () => {
        groups.fetchProxyGroups.mockReset().mockResolvedValueOnce({ current: null, uiGroupName: 'GLOBAL' });
        await expect(applyMode('rule')).rejects.toThrow();
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
    });

    it('never activates Rule when the target cannot be read', async () => {
        groups.fetchProxyGroups.mockReset()
            .mockResolvedValueOnce({ current: 'node-b', uiGroupName: 'GLOBAL' })
            .mockResolvedValueOnce(null);
        await expect(applyMode('rule')).rejects.toThrow();
        expect(api.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('switch_mode');
    });

    it('keeps explicit Rule routing when there is no selector to inherit into', async () => {
        groups.fetchProxyGroups.mockReset()
            .mockResolvedValueOnce({ current: 'node-b', uiGroupName: 'GLOBAL' })
            .mockResolvedValueOnce({ uiGroupName: null, mainGroup: null });
        await expect(applyMode('rule')).resolves.toBe('ok');
        expect(api.invoke).toHaveBeenCalledWith('switch_mode', {
            mode: 'rule', run: api.bundledWriteRun(), globalTarget: null,
        });
        expect(api.switchProxy).not.toHaveBeenCalled();
    });
});
