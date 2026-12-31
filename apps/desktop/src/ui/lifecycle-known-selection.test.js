import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const api = {
    abortLatencyTests: vi.fn(),
    closeAllConnections: vi.fn(async () => {}),
    restartCore: vi.fn(),
    invoke: vi.fn(),
    proxySwitchMark: vi.fn(() => 0), settleProxySwitches: vi.fn(async () => true), coreReplacements: vi.fn(() => 0),
    proxySwitchedSince: vi.fn(() => false),
};
vi.mock('../api.js', () => api);
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('./prism.js', () => ({ rebuild: vi.fn(async () => ({ hot_reload_success: true })), overrideApplyAll: vi.fn(async () => []) }));
vi.mock('./proxy-memory.js', () => ({
    restoreProxySelection: vi.fn(async () => {}),
    restoreProxySelectionResult: vi.fn(async () => 'restored'),
    saveProxySelection: vi.fn(async () => {}),
    waitForMihomoReady: vi.fn(async () => true),
}));
vi.mock('./proxy-groups.js', () => ({ fetchProxyGroups: vi.fn() }));
vi.mock('./proxies.js', () => ({ startSmartAutoTest: vi.fn(), stopSmartAutoTest: vi.fn(), syncCoreConfig: vi.fn(async () => {}) }));

const { switchToConfig } = await import('./lifecycle.js');
const memory = await import('./proxy-memory.js');
const groups = await import('./proxy-groups.js');
const { appStore } = await import('./state.js');
const { noteKnownSelection, knownSelection, renameKnownSelection, knownSelectionRevision, knownSelectionChangedSince, MAX_KNOWN_PROFILES } = await import('./known-selection.js');

/** Switch while the core never answers the group read; let the 500 ms timeout fire. */
async function switchWhileCoreBusy(target) {
    groups.fetchProxyGroups.mockImplementation(() => new Promise(() => {}));
    const pending = switchToConfig(target);
    // Room for every read the save may make while switches keep landing.
    await vi.advanceTimersByTimeAsync(2000);
    return pending;
}

describe('saving the selection before a profile switch', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        vi.useFakeTimers();
        appStore.set('uiGroupName', 'Main');
        appStore.set('knownSelections', []);
        api.restartCore.mockResolvedValue({ run: { session: 'current', instance: 2, apply: 1 }, active_config: 'b.yaml' });
        api.invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: 'a.yaml' } : null));
    });
    afterEach(() => {
        vi.useRealTimers();
    });

    it('fetch timeout still saves the known selection', async () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'node-1.example.com' });
        await switchWhileCoreBusy('b.yaml');
        expect(memory.saveProxySelection).toHaveBeenCalledWith('a.yaml', { node: 'node-1.example.com', group: 'Main' });
    });

    it('a failed read also falls back to the known selection', async () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'node-2.example.com' });
        groups.fetchProxyGroups.mockRejectedValue(new Error('core busy'));
        await switchToConfig('b.yaml');
        expect(memory.saveProxySelection).toHaveBeenCalledWith('a.yaml', { node: 'node-2.example.com', group: 'Main' });
    });

    it('does not save the known choice when the core was replaced during a timed-out read', async () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'node-7.example.com' });
        // A restart after resume replaced the core while the read waited.
        let replaced = 0;
        api.coreReplacements.mockImplementation(() => replaced);
        groups.fetchProxyGroups.mockImplementation(() => {
            replaced = 1;
            return new Promise(() => {});
        });
        try {
            const pending = switchToConfig('b.yaml');
            await vi.advanceTimersByTimeAsync(2000);
            await pending;
        } finally {
            api.coreReplacements.mockImplementation(() => 0);
        }
        expect(memory.saveProxySelection).not.toHaveBeenCalled();
    });

    it('does not save a choice known for another profile', async () => {
        noteKnownSelection('c.yaml', { group: 'Main', node: 'node-3.example.com' });
        await switchWhileCoreBusy('b.yaml');
        expect(memory.saveProxySelection).not.toHaveBeenCalled();
    });

    it('does not save a choice known for another group', async () => {
        noteKnownSelection('a.yaml', { group: 'Other', node: 'node-4.example.com' });
        await switchWhileCoreBusy('b.yaml');
        expect(memory.saveProxySelection).not.toHaveBeenCalled();
    });

    it('does not save a choice whose group is unknown for the current group', async () => {
        noteKnownSelection('a.yaml', { node: 'node-5.example.com' });
        await switchWhileCoreBusy('b.yaml');
        expect(memory.saveProxySelection).not.toHaveBeenCalled();
    });

    it('does not save a known choice when no group is picked in the UI', async () => {
        // The UI group was reset (its group is gone): the known choice may be
        // from a group the profile no longer has.
        appStore.set('uiGroupName', null);
        noteKnownSelection('a.yaml', { group: 'Old', node: 'node-6.example.com' });
        await switchWhileCoreBusy('b.yaml');
        expect(memory.saveProxySelection).not.toHaveBeenCalled();
    });

    it('a late save for another profile does not replace the running profile\'s choice', async () => {
        // b.yaml runs now; a node click on a.yaml saved after the switch lands late.
        api.invoke.mockImplementation(async (cmd) => (cmd === 'get_settings' ? { last_config: 'b.yaml' } : null));
        api.restartCore.mockResolvedValue({ run: { session: 'current', instance: 2, apply: 1 }, active_config: 'c.yaml' });
        noteKnownSelection('b.yaml', { group: 'Main', node: 'node-b.example.com' });
        noteKnownSelection('a.yaml', { group: 'Main', node: 'node-a.example.com' });
        await switchWhileCoreBusy('c.yaml');
        expect(memory.saveProxySelection).toHaveBeenCalledWith('b.yaml', { node: 'node-b.example.com', group: 'Main' });
    });

    it('prefers the live selection when the core answers', async () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'stale.example.com' });
        groups.fetchProxyGroups.mockResolvedValue({ current: 'live.example.com', uiGroupName: 'Main' });
        await switchToConfig('b.yaml');
        expect(memory.saveProxySelection).toHaveBeenCalledWith('a.yaml', { node: 'live.example.com', group: 'Main' });
    });

    it('does not save the live node over a choice made while the settings were read', async () => {
        groups.fetchProxyGroups.mockResolvedValue({ current: 'older.example.com', uiGroupName: 'Main' });
        let first = true;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd !== 'get_settings') return null;
            // The user's newer pick lands while the settings are read.
            if (first) noteKnownSelection('a.yaml', { group: 'Main', node: 'newer.example.com' });
            first = false;
            return { last_config: 'a.yaml' };
        });
        await switchToConfig('b.yaml');
        expect(memory.saveProxySelection).not.toHaveBeenCalledWith('a.yaml', { node: 'older.example.com', group: 'Main' });
    });

    it('does not save the live node while a node switch waits for the core', async () => {
        groups.fetchProxyGroups.mockResolvedValue({ current: 'replaced.example.com', uiGroupName: 'Main' });
        // The user's switch is sent but not answered: its node is not recorded yet.
        api.proxySwitchedSince.mockReturnValue(true);
        try {
            await switchToConfig('b.yaml');
        } finally {
            api.proxySwitchedSince.mockReturnValue(false);
        }
        expect(memory.saveProxySelection).not.toHaveBeenCalledWith('a.yaml', { node: 'replaced.example.com', group: 'Main' });
    });

    it('does not save the known choice while a node switch waits for the core', async () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'replaced.example.com' });
        // The read times out while the user's switch is still on its way:
        // that switch saves its own node once the core takes it.
        api.proxySwitchedSince.mockReturnValue(true);
        try {
            await switchWhileCoreBusy('b.yaml');
        } finally {
            api.proxySwitchedSince.mockReturnValue(false);
        }
        expect(memory.saveProxySelection).not.toHaveBeenCalled();
    });

    it('reads the node again and saves it when a switch lands during the first read', async () => {
        // The restart that follows would make the switch's own save skip
        // (no longer the latest switch of the new core): the node it set is
        // read again and saved here.
        api.proxySwitchedSince.mockReturnValueOnce(true);
        groups.fetchProxyGroups.mockResolvedValue({ current: 'landed.example.com', uiGroupName: 'Main' });
        await switchToConfig('b.yaml');
        expect(groups.fetchProxyGroups).toHaveBeenCalledTimes(2);
        expect(memory.saveProxySelection).toHaveBeenCalledWith('a.yaml', expect.objectContaining({ node: 'landed.example.com' }));
    });

    it('reads again instead of saving the known choice when the read fails right after a switch landed', async () => {
        // The switch's own save may not have run yet: the known choice is stale.
        api.proxySwitchedSince.mockReturnValueOnce(true);
        groups.fetchProxyGroups
            .mockRejectedValueOnce(new Error('busy'))
            .mockResolvedValue({ current: 'landed.example.com', uiGroupName: 'Main' });
        await switchToConfig('b.yaml');
        expect(groups.fetchProxyGroups).toHaveBeenCalledTimes(2);
        expect(memory.saveProxySelection).toHaveBeenCalledTimes(1);
        expect(memory.saveProxySelection).toHaveBeenCalledWith('a.yaml', expect.objectContaining({ node: 'landed.example.com' }));
    });

    it('saves the newest known choice, also one recorded while the settings were read', async () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'older.example.com' });
        let first = true;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd !== 'get_settings') return null;
            if (first) noteKnownSelection('a.yaml', { group: 'Main', node: 'newer.example.com' });
            first = false;
            return { last_config: 'a.yaml' };
        });
        await switchWhileCoreBusy('b.yaml');
        expect(memory.saveProxySelection).not.toHaveBeenCalledWith('a.yaml', { node: 'older.example.com', group: 'Main' });
        expect(memory.saveProxySelection).toHaveBeenCalledWith('a.yaml', expect.objectContaining({ node: 'newer.example.com' }));
    });

    it('saves nothing when the core answers with no selection', async () => {
        // A read that succeeded is not a timeout: the known choice is not
        // what the core runs now, so it does not replace the saved one.
        noteKnownSelection('a.yaml', { group: 'Main', node: 'stale.example.com' });
        groups.fetchProxyGroups.mockResolvedValue({ current: null, uiGroupName: 'Main' });
        await switchToConfig('b.yaml');
        expect(memory.saveProxySelection).not.toHaveBeenCalled();
    });
});

describe('known selection cache', () => {
    beforeEach(() => {
        appStore.set('knownSelections', []);
    });

    it('changes its revision with every record', () => {
        const before = knownSelectionRevision();
        noteKnownSelection('a.yaml', { group: 'Main', node: 'n.example.com' });
        const afterNote = knownSelectionRevision();
        expect(afterNote).not.toBe(before);
        noteKnownSelection('a.yaml', {});
        expect(knownSelectionRevision()).not.toBe(afterNote);
    });

    it('tells a record for this profile from one for another', () => {
        const since = knownSelectionRevision();
        noteKnownSelection('b.yaml', { group: 'Main', node: 'n.example.com' });
        expect(knownSelectionChangedSince(since, 'a.yaml')).toBe(false);
        expect(knownSelectionChangedSince(since, 'b.yaml')).toBe(true);
        renameKnownSelection('b.yaml', 'c.yaml');
        expect(knownSelectionChangedSince(since, 'c.yaml')).toBe(true);
        // The old name no longer names the profile: a save for it is stale.
        expect(knownSelectionChangedSince(since, 'b.yaml')).toBe(true);
    });

    it('a rename counts as a change for the old name, so a save still running for it records nothing', () => {
        noteKnownSelection('old.yaml', { group: 'Main', node: 'node-1.example.com' });
        const since = knownSelectionRevision();
        renameKnownSelection('old.yaml', 'new.yaml');
        expect(knownSelectionChangedSince(since, 'old.yaml')).toBe(true);
        // The moved record keeps its time under the new name.
        expect(knownSelectionChangedSince(since, 'new.yaml')).toBe(false);
    });

    it('a rename onto a name with its own history counts as a change for it, also with an older moved record', () => {
        noteKnownSelection('moved.yaml', { group: 'Main', node: 'moved.example.com' });
        noteKnownSelection('dest.yaml', { group: 'Main', node: 'dest.example.com' });
        // A restore for dest.yaml started here.
        const since = knownSelectionRevision();
        renameKnownSelection('moved.yaml', 'dest.yaml');
        expect(knownSelectionChangedSince(since, 'dest.yaml')).toBe(true);
        expect(knownSelection('dest.yaml', 'Main')?.node).toBe('moved.example.com');
    });

    it('a rename from a profile with no known choice drops the one under the new name', () => {
        noteKnownSelection('target.yaml', { group: 'Main', node: 'old-file.example.com' });
        const since = knownSelectionRevision();
        renameKnownSelection('unknown.yaml', 'target.yaml');
        // The file now called target.yaml is another one: its choice is unknown,
        // and a save still running for the file that had the name counts as older.
        expect(knownSelection('target.yaml')).toBeNull();
        expect(knownSelectionChangedSince(since, 'target.yaml')).toBe(true);
    });

    it('keeps record times for a bounded number of profiles; a dropped one still counts as newer', () => {
        const since = knownSelectionRevision();
        noteKnownSelection('first.yaml', {});
        // Past the recent set and the evicted set both (1124 > 100 + 1024).
        for (let i = 0; i < 1124; i++) noteKnownSelection(`p${i}.yaml`, {});
        // first.yaml's time was dropped, but it may be newer than `since`.
        expect(knownSelectionChangedSince(since, 'first.yaml')).toBe(true);
        // Asked from after the drops, nothing newer was recorded for it.
        expect(knownSelectionChangedSince(knownSelectionRevision(), 'first.yaml')).toBe(false);
        expect(knownSelectionChangedSince(since, 'p1123.yaml')).toBe(true);
    });

    it('does not count records of other profiles leaving the bound as a newer choice', () => {
        const since = knownSelectionRevision();
        for (let i = 0; i < 100; i++) noteKnownSelection(`other${i}.yaml`, {});
        // never.yaml has no record: other profiles' records being dropped
        // from the recent set is no choice made for it.
        expect(knownSelectionChangedSince(since, 'never.yaml')).toBe(false);
        // An evicted record keeps its own time, and moves on a rename.
        expect(knownSelectionChangedSince(since, 'other0.yaml')).toBe(true);
        renameKnownSelection('other0.yaml', 'renamed0.yaml');
        expect(knownSelectionChangedSince(since, 'renamed0.yaml')).toBe(true);
        expect(knownSelectionChangedSince(since, 'other0.yaml')).toBe(true);
    });

    it('is bound to profile and group, and clears on an empty record', () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'n.example.com' });
        expect(knownSelection('a.yaml', 'Main')).toEqual({ profile: 'a.yaml', group: 'Main', node: 'n.example.com' });
        expect(knownSelection('a.yaml')).not.toBeNull();
        expect(knownSelection('b.yaml', 'Main')).toBeNull();
        expect(knownSelection('a.yaml', 'Other')).toBeNull();
        noteKnownSelection('a.yaml', { node: 'n.example.com' });
        expect(knownSelection('a.yaml', 'Main')).toBeNull();
        expect(knownSelection('a.yaml')).toEqual({ profile: 'a.yaml', group: null, node: 'n.example.com' });
        noteKnownSelection('a.yaml', { group: '', node: '' });
        expect(knownSelection('a.yaml')).toBeNull();
    });

    it('follows a renamed profile to its new name', () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'a.example.com' });
        noteKnownSelection('b.yaml', { group: 'Main', node: 'b.example.com' });
        noteKnownSelection('c.yaml', { group: 'Main', node: 'c.example.com' });
        // c.yaml becomes b.yaml: the old b.yaml record belonged to a file that
        // no longer has that name.
        renameKnownSelection('c.yaml', 'b.yaml');
        expect(knownSelection('c.yaml')).toBeNull();
        expect(knownSelection('b.yaml', 'Main')?.node).toBe('c.example.com');
        expect(appStore.get('knownSelections')).toHaveLength(2);
        renameKnownSelection('a.yaml', 'a.yaml');
        renameKnownSelection('missing.yaml', 'd.yaml');
        expect(knownSelection('a.yaml', 'Main')?.node).toBe('a.example.com');
        expect(knownSelection('d.yaml')).toBeNull();
    });

    it('keeps one choice per profile, bounded, dropping the oldest record first', () => {
        noteKnownSelection('a.yaml', { group: 'Main', node: 'a.example.com' });
        noteKnownSelection('b.yaml', { group: 'Main', node: 'b.example.com' });
        expect(knownSelection('a.yaml', 'Main')?.node).toBe('a.example.com');
        expect(knownSelection('b.yaml', 'Main')?.node).toBe('b.example.com');
        // A profile name that is an Object.prototype key is just a name.
        noteKnownSelection('__proto__', { group: 'Main', node: 'p.example.com' });
        expect(knownSelection('__proto__', 'Main')?.node).toBe('p.example.com');
        expect(knownSelection('constructor')).toBeNull();

        // a.yaml recorded again: now the most recent, so it outlives b.yaml.
        noteKnownSelection('a.yaml', { group: 'Main', node: 'a2.example.com' });
        for (let i = 0; i < MAX_KNOWN_PROFILES - 1; i++) {
            noteKnownSelection(`p${i}.yaml`, { group: 'Main', node: `n${i}.example.com` });
        }
        expect(appStore.get('knownSelections')).toHaveLength(MAX_KNOWN_PROFILES);
        expect(knownSelection('b.yaml')).toBeNull();
        expect(knownSelection('__proto__')).toBeNull();
        expect(knownSelection('a.yaml', 'Main')?.node).toBe('a2.example.com');
    });
});
