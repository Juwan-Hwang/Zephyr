import { describe, it, expect, vi, beforeEach } from 'vitest';

const settings = { last_config: 'a.yaml', config_order: ['a.yaml'], custom_args: [] };
/** @type {{ name: string }[]} */
const profiles = [];

vi.mock('../../api.js', () => ({
    invoke: vi.fn(async (cmd) => {
        if (String(cmd).includes('settings')) return { ...settings };
        if (String(cmd).includes('list_configs')) return [...profiles];
        return null;
    }),
    getConfig: vi.fn(async () => ({ 'mixed-port': 7890 })),
    restartCore: vi.fn(),
    abortLatencyTests: vi.fn(),
    clearProviderCache: vi.fn(),
    closeAllConnections: vi.fn(),
}));
vi.mock('../prism.js', () => ({ rebuildWithOverrides: vi.fn() }));
vi.mock('../lifecycle.js', () => ({
    switchToConfig: vi.fn(),
    postRestartRecovery: vi.fn(),
    withPageBusy: (fn) => fn(),
    restartedProfile: vi.fn(),
    persistActiveConfig: vi.fn(async () => null),
}));
vi.mock('../tray.js', () => ({ updateTrayMenu: vi.fn().mockResolvedValue(undefined) }));
vi.mock('../notifications.js', () => ({ showNotification: vi.fn(), showConfirmModal: vi.fn() }));
vi.mock('../sysproxy.js', () => ({ followCoreHttpListener: vi.fn(async () => 'followed') }));
vi.mock('../proxies.js', () => ({ syncCoreConfig: vi.fn(async () => undefined) }));

import { invoke, getConfig, restartCore, closeAllConnections } from '../../api.js';
import { followCoreHttpListener } from '../sysproxy.js';
import { updateTrayMenu } from '../tray.js';
import { rebuildWithOverrides } from '../prism.js';
import { syncCoreConfig } from '../proxies.js';
import { switchToConfig } from '../lifecycle.js';
import { appStore } from '../state.js';
import { Bus, Events } from '../events.js';
import { showNotification } from '../notifications.js';
import { beginProfileRename, followProfileName, noteProfileRenamed, noteRunningProfile } from '../active-profile.js';
import { reloadScheduledProfile, trackHttpListener } from './subscriptions.js';

describe('scheduled update of the running profile', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        // Answers a test queued and did not use go too.
        vi.mocked(getConfig).mockReset().mockResolvedValue({ 'mixed-port': 7890 });
        settings.last_config = 'a.yaml';
        profiles.splice(0, profiles.length, { name: 'a.yaml' }, { name: 'b.yaml' });
        // No running profile noted: the stored one is current.
        noteRunningProfile('');
        appStore.set('isNetworkUpdating', false);
    });

    it('reloads the running core in place, without a restart', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true, status: { hot_reload_success: true } });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
        expect(restartCore).not.toHaveBeenCalled();
        expect(switchToConfig).not.toHaveBeenCalled();
        expect(closeAllConnections).not.toHaveBeenCalled();
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('points the system proxy at a listener the update moved', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'mixed-port': 7891 });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);

        // Same port: the system proxy is left as it is.
        vi.mocked(followCoreHttpListener).mockClear();
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).not.toHaveBeenCalled();

        // A refused reload moved nothing.
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false });
        vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'mixed-port': 7891 });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(followCoreHttpListener).not.toHaveBeenCalled();
    });

    it('turns off its system proxy when the update removed the HTTP listener', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'socks-port': 7891 });
        vi.mocked(followCoreHttpListener).mockResolvedValueOnce('disabled');
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
        expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
    });

    it('follows the listener when the port before the reload could not be read', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        vi.mocked(getConfig).mockRejectedValueOnce(new Error('core busy')).mockResolvedValueOnce({ 'mixed-port': 7891 });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);

        // Nor read after, through every retry: nothing is known to follow yet.
        vi.mocked(followCoreHttpListener).mockClear();
        const busy = () => Promise.reject(new Error('core busy'));
        vi.mocked(getConfig).mockImplementationOnce(busy).mockImplementationOnce(busy).mockImplementationOnce(busy).mockImplementationOnce(busy);
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).not.toHaveBeenCalled();

        // Kept for the next reload, which follows though its port did not move.
        vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7891 }).mockResolvedValueOnce({ 'mixed-port': 7891 });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
    });

    it('follows a listener it could not read later on its own, without waiting for another reload', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
            const busy = () => Promise.reject(new Error('core busy'));
            vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockImplementationOnce(busy).mockImplementationOnce(busy).mockImplementationOnce(busy);
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(1000);
            await expect(reload).resolves.toBe(true);
            expect(followCoreHttpListener).not.toHaveBeenCalled();

            // The core answers again a little later.
            vi.mocked(getConfig).mockResolvedValue({ 'mixed-port': 7891 });
            await vi.advanceTimersByTimeAsync(5000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);

            // Followed: no further tries.
            await vi.advanceTimersByTimeAsync(60000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
        } finally {
            vi.useRealTimers();
        }
    });

    it('tries again on its own when its system proxy could not be told apart from another program\'s', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
            vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValue({ 'mixed-port': 7891 });
            // The ownership read failed once, then answers.
            vi.mocked(followCoreHttpListener).mockResolvedValueOnce('unchanged');
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
            await vi.advanceTimersByTimeAsync(5000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(2);
            // Followed: no further tries.
            await vi.advanceTimersByTimeAsync(60000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(2);
        } finally {
            vi.useRealTimers();
        }
    });

    it('tries the rebuild again while another download holds the temporary route', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides)
                .mockRejectedValueOnce('Subscription fallback is active; retry the runtime update')
                .mockRejectedValueOnce(new Error('Proxy mode is changing; retry the runtime update'))
                .mockResolvedValue({ hot_reload_success: true });
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(4000);
            await expect(reload).resolves.toBe(true);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(3);
            expect(showNotification).not.toHaveBeenCalled();
            expect(appStore.get('isNetworkUpdating')).toBe(false);
        } finally {
            vi.useRealTimers();
        }
    });

    it('gives up a refused rebuild after a bounded wait and asks for a restart', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockRejectedValue('Subscription fallback is active; retry the runtime update');
            /** @type {any[]} */
            const updates = [];
            const off = Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => { updates.push(data); });
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(120000);
            await expect(reload).resolves.toBe(false);
            off();
            // Refused before anything was written: the DNS rewrite still holds.
            expect(updates).toEqual([]);
            const calls = vi.mocked(rebuildWithOverrides).mock.calls.length;
            expect(calls).toBeGreaterThan(2);
            expect(calls).toBeLessThan(60);
            expect(showNotification).toHaveBeenCalled();
            expect(appStore.get('isNetworkUpdating')).toBe(false);
            // Nothing was written, and the lock may be another change's:
            // the core's state is left to it.
            expect(syncCoreConfig).not.toHaveBeenCalled();
            expect(followCoreHttpListener).not.toHaveBeenCalled();
            await vi.advanceTimersByTimeAsync(120000);
        } finally {
            vi.mocked(rebuildWithOverrides).mockReset();
            vi.useRealTimers();
        }
    });

    it('leaves the network lock to other changes while a refused rebuild waits', async () => {
        vi.useFakeTimers();
        try {
            /** @type {boolean[]} */
            const heldAtCall = [];
            vi.mocked(rebuildWithOverrides).mockImplementation(async () => {
                heldAtCall.push(appStore.get('isNetworkUpdating'));
                if (heldAtCall.length === 1) throw new Error('Subscription fallback is active; retry the runtime update');
                return { hot_reload_success: true };
            });
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(500);
            // Waiting: a node or profile switch may take the lock meanwhile.
            expect(appStore.get('isNetworkUpdating')).toBe(false);
            await vi.advanceTimersByTimeAsync(4000);
            await expect(reload).resolves.toBe(true);
            // Each attempt runs with the lock held again.
            expect(heldAtCall).toEqual([true, true]);
            expect(appStore.get('isNetworkUpdating')).toBe(false);
        } finally {
            vi.mocked(rebuildWithOverrides).mockReset();
            vi.useRealTimers();
        }
    });

    it('does not rebuild after a switch to another profile made while it waited', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockRejectedValueOnce('Proxy mode is changing; retry the runtime update')
                .mockResolvedValue({ hot_reload_success: true });
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(500);
            settings.last_config = 'b.yaml';
            await vi.advanceTimersByTimeAsync(4000);
            await expect(reload).resolves.toBe(false);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
            expect(showNotification).not.toHaveBeenCalled();
            expect(appStore.get('isNetworkUpdating')).toBe(false);
        } finally {
            vi.mocked(rebuildWithOverrides).mockReset();
            vi.useRealTimers();
        }
    });

    it('keeps a lock another change took while it waited when the window closes', async () => {
        vi.useFakeTimers();
        try {
            let wanted = true;
            vi.mocked(rebuildWithOverrides).mockRejectedValueOnce('Proxy mode is changing; retry the runtime update');
            const reload = reloadScheduledProfile('a.yaml', null, () => wanted);
            await vi.advanceTimersByTimeAsync(500);
            // A profile switch holds the lock now.
            appStore.set('isNetworkUpdating', true);
            wanted = false;
            await vi.advanceTimersByTimeAsync(20000);
            await expect(reload).resolves.toBe(false);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
            expect(appStore.get('isNetworkUpdating')).toBe(true);
        } finally {
            appStore.set('isNetworkUpdating', false);
            vi.mocked(rebuildWithOverrides).mockReset();
            vi.useRealTimers();
        }
    });

    it('stops waiting for a lock another change keeps once the retry window ends', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockRejectedValueOnce('Proxy mode is changing; retry the runtime update');
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(500);
            // An update of every subscription holds the lock from now on.
            appStore.set('isNetworkUpdating', true);
            let settled = false;
            void reload.then(() => { settled = true; });
            await vi.advanceTimersByTimeAsync(95000);
            expect(settled).toBe(true);
            await expect(reload).resolves.toBe(false);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
            // Not loaded: a restart does it.
            expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
            // The lock stays with the change that holds it.
            expect(appStore.get('isNetworkUpdating')).toBe(true);
        } finally {
            appStore.set('isNetworkUpdating', false);
            vi.mocked(rebuildWithOverrides).mockReset();
            vi.useRealTimers();
        }
    });

    it('asks for no restart when the retry window ends after another change switched profiles', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockRejectedValueOnce('Proxy mode is changing; retry the runtime update');
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(500);
            // Another change takes the lock and switches to b.yaml.
            appStore.set('isNetworkUpdating', true);
            settings.last_config = 'b.yaml';
            await vi.advanceTimersByTimeAsync(95000);
            await expect(reload).resolves.toBe(false);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
            // a.yaml no longer runs: nothing of this update needs loading.
            expect(showNotification).not.toHaveBeenCalled();
            expect(appStore.get('isNetworkUpdating')).toBe(true);
        } finally {
            appStore.set('isNetworkUpdating', false);
            vi.mocked(rebuildWithOverrides).mockReset();
            vi.useRealTimers();
        }
    });

    it('does not rebuild again when the window closes while it checks the profile', async () => {
        const original = vi.mocked(invoke).getMockImplementation();
        vi.useFakeTimers();
        try {
            let wanted = true;
            vi.mocked(rebuildWithOverrides).mockRejectedValueOnce('Proxy mode is changing; retry the runtime update')
                .mockResolvedValue({ hot_reload_success: true });
            const reload = reloadScheduledProfile('a.yaml', null, () => wanted);
            await vi.advanceTimersByTimeAsync(500);
            // The window starts closing during the settings read after the wait.
            vi.mocked(invoke).mockImplementation(async (cmd, args) => {
                if (String(cmd).includes('settings')) wanted = false;
                return original?.(cmd, args);
            });
            await vi.advanceTimersByTimeAsync(4000);
            await expect(reload).resolves.toBe(false);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
        } finally {
            if (original) vi.mocked(invoke).mockImplementation(original);
            vi.mocked(rebuildWithOverrides).mockReset();
            vi.useRealTimers();
        }
    });

    it('tries the rebuild again while a settings reload or core start is under way', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides)
                .mockRejectedValueOnce('Hot reload refused: a core start or configuration reload is in progress')
                .mockResolvedValue({ hot_reload_success: true });
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(4000);
            await expect(reload).resolves.toBe(true);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(2);
        } finally {
            vi.mocked(rebuildWithOverrides).mockReset();
            vi.useRealTimers();
        }
    });

    it('asks for a restart when the core refuses the new content', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
    });

    it('shows the mode the reloaded core runs', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(syncCoreConfig).toHaveBeenCalledWith(undefined, { owningNetworkChange: true });
    });

    it('opens GLOBAL for the tray when the reloaded profile switches rule to global', async () => {
        appStore.set('currentOutboundMode', 'rule');
        appStore.set('uiGroupName', 'Proxy');
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        vi.mocked(syncCoreConfig).mockImplementationOnce(async () => { appStore.set('currentOutboundMode', 'global'); });
        try {
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            expect(appStore.get('uiGroupName')).toBe('GLOBAL');
            await vi.waitFor(() => expect(updateTrayMenu).toHaveBeenCalledWith(true));
        } finally {
            appStore.set('uiGroupName', null);
        }
    });

    it('leaves GLOBAL, or a group opened meanwhile, as a mode switch does', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        try {
            appStore.set('currentOutboundMode', 'global');
            appStore.set('uiGroupName', 'GLOBAL');
            vi.mocked(syncCoreConfig).mockImplementationOnce(async () => { appStore.set('currentOutboundMode', 'rule'); });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            expect(appStore.get('uiGroupName')).toBe(null);

            appStore.set('currentOutboundMode', 'rule');
            appStore.set('uiGroupName', 'Proxy');
            vi.mocked(syncCoreConfig).mockImplementationOnce(async () => {
                appStore.set('currentOutboundMode', 'global');
                appStore.set('uiGroupName', 'Streaming');
            });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            expect(appStore.get('uiGroupName')).toBe('Streaming');
        } finally {
            appStore.set('currentOutboundMode', 'rule');
            appStore.set('uiGroupName', null);
        }
    });

    it('does not try again a rebuild that failed for another reason', async () => {
        vi.mocked(rebuildWithOverrides).mockRejectedValueOnce(new Error('compile failed'));
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
    });

    it('looks at the listener again when an unconfirmed reload lands after its first read', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: true });
            // Still the old port right after the timed-out reload, the new one later.
            vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValue({ 'mixed-port': 7891 });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
            expect(followCoreHttpListener).not.toHaveBeenCalled();
            await vi.advanceTimersByTimeAsync(5000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
            await vi.advanceTimersByTimeAsync(60000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
        } finally {
            vi.useRealTimers();
        }
    });

    it('keeps looking after an unconfirmed reload whose first follow found the old listener', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: true });
            // Port before not read; the old port right after; the new one once the reload lands.
            vi.mocked(getConfig).mockRejectedValueOnce(new Error('busy')).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValue({ 'mixed-port': 7891 });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
            await vi.advanceTimersByTimeAsync(5000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(2);
            // Settled on the new port: left alone.
            await vi.advanceTimersByTimeAsync(60000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(2);
        } finally {
            vi.useRealTimers();
        }
    });

    it('stops trying on its own after a few failed follows', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
            vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValue({ 'mixed-port': 7891 });
            vi.mocked(followCoreHttpListener).mockRejectedValue(new Error('backend busy'));
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            await vi.advanceTimersByTimeAsync(10 * 60 * 1000);
            // The reload's follow and three later tries.
            expect(followCoreHttpListener).toHaveBeenCalledTimes(4);
        } finally {
            vi.mocked(followCoreHttpListener).mockReset().mockResolvedValue('followed');
            vi.useRealTimers();
            // Leave nothing pending for the next test.
            vi.mocked(getConfig).mockResolvedValue({ 'mixed-port': 7891 });
            await reloadScheduledProfile('a.yaml');
        }
    });

    it('reads the new listener again when the first read after the reload fails', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockRejectedValueOnce(new Error('core busy')).mockResolvedValueOnce({ 'mixed-port': 7891 });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
    });

    it('retries a failed settings read instead of dropping the reload', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        vi.mocked(invoke).mockRejectedValueOnce(new Error('IPC busy'));
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
    });

    it('asks for a restart when every settings read fails', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(invoke).mockImplementation(async (cmd) => {
                if (String(cmd).includes('settings')) throw new Error('IPC down');
                return null;
            });
            const reload = reloadScheduledProfile('a.yaml');
            const settled = expect(reload).resolves.toBe(false);
            await vi.advanceTimersByTimeAsync(60000);
            await settled;
            expect(rebuildWithOverrides).not.toHaveBeenCalled();
            expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
            expect(appStore.get('isNetworkUpdating')).toBe(false);
        } finally {
            vi.mocked(invoke).mockImplementation(async (cmd) => {
                if (String(cmd).includes('settings')) return { ...settings };
                if (String(cmd).includes('list_configs')) return [...profiles];
                return null;
            });
            vi.useRealTimers();
        }
    });

    it('does not rebuild when the window shut down while the port was read', async () => {
        let open = true;
        vi.mocked(getConfig).mockImplementationOnce(async () => {
            open = false;
            return { 'mixed-port': 7890 };
        });
        await expect(reloadScheduledProfile('a.yaml', null, () => open)).resolves.toBe(false);
        expect(rebuildWithOverrides).not.toHaveBeenCalled();
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('redraws the tray, which lists the reloaded nodes', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        await vi.waitFor(() => expect(updateTrayMenu).toHaveBeenCalledWith(true));
    });

    it('warns when the reload command failed without confirming the old content', async () => {
        vi.mocked(rebuildWithOverrides).mockRejectedValue(new Error('IPC reply lost'));
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
        expect(appStore.get('isNetworkUpdating')).toBe(false);
        vi.mocked(showNotification).mockClear();
        vi.mocked(rebuildWithOverrides).mockRejectedValue(new Error('BASE_RUNTIME_CONFIRMED: override script failed'));
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        // The old content still runs: says why the new one does not, with no restart asked.
        expect(showNotification).toHaveBeenCalledTimes(1);
        const [text, level] = vi.mocked(showNotification).mock.calls[0];
        expect(text).toContain('override script failed');
        expect(text).not.toContain('BASE_RUNTIME_CONFIRMED');
        expect(level).toBe('warning');
        expect(followCoreHttpListener).not.toHaveBeenCalled();
    });

    it('has the DNS rewrite wait for a confirmed reload when the reload reply was lost', async () => {
        /** @type {any[]} */
        const updates = [];
        const off = Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => { updates.push(data); });
        try {
            vi.mocked(rebuildWithOverrides).mockRejectedValue(new Error('IPC reply lost'));
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
            expect(updates).toEqual([{ reloaded: false, restoreRuntime: true }]);

            // The old content was kept, or nothing was written: nothing to recover.
            updates.length = 0;
            vi.mocked(rebuildWithOverrides).mockRejectedValue(new Error('BASE_RUNTIME_CONFIRMED: rejected'));
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
            expect(updates).toEqual([]);
        } finally {
            off();
        }
    });

    it('keeps watching an unconfirmed reload when a later reload finds the listener unmoved', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(rebuildWithOverrides).mockResolvedValueOnce({ hot_reload_success: false, hot_reload_uncertain: true });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
            // Another update reloads, confirmed, before the first is looked at again.
            vi.mocked(rebuildWithOverrides).mockResolvedValueOnce({ hot_reload_success: true });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            expect(followCoreHttpListener).not.toHaveBeenCalled();
            // The first one lands now and moves the listener.
            vi.mocked(getConfig).mockResolvedValue({ 'mixed-port': 7891 });
            await vi.advanceTimersByTimeAsync(5000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
        } finally {
            vi.useRealTimers();
        }
    });

    it('leaves the core alone when the window shut down while it waited', async () => {
        appStore.set('isNetworkUpdating', true);
        let open = true;
        const reload = reloadScheduledProfile('a.yaml', null, () => open);
        await new Promise((resolve) => setTimeout(resolve, 50));
        open = false;
        appStore.set('isNetworkUpdating', false);
        await expect(reload).resolves.toBe(false);
        expect(rebuildWithOverrides).not.toHaveBeenCalled();
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('leaves the core alone when another profile is running', async () => {
        settings.last_config = 'b.yaml';
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(rebuildWithOverrides).not.toHaveBeenCalled();
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('does not hold the network lock for a profile no one runs', async () => {
        settings.last_config = 'b.yaml';
        const { noNetworkChangeSince } = await import('../network-change.js');
        const canSend = noNetworkChangeSince();
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        // A node switch queued meanwhile still goes out.
        expect(canSend()).toBe(true);
    });

    it('waits for a network change in progress before reading which profile runs', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        appStore.set('isNetworkUpdating', true);
        const reload = reloadScheduledProfile('a.yaml');
        await new Promise((resolve) => setTimeout(resolve, 50));
        expect(rebuildWithOverrides).not.toHaveBeenCalled();
        // The switch in progress moved to another profile.
        settings.last_config = 'b.yaml';
        appStore.set('isNetworkUpdating', false);
        await expect(reload).resolves.toBe(false);
        expect(rebuildWithOverrides).not.toHaveBeenCalled();
    });

    it('still reloads the running profile when it was renamed while waiting', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        appStore.set('isNetworkUpdating', true);
        const reload = reloadScheduledProfile('a.yaml');
        await new Promise((resolve) => setTimeout(resolve, 50));
        // Edit renames it without the network lock: the saved content is now c.yaml.
        settings.last_config = 'c.yaml';
        noteProfileRenamed('a.yaml', 'c.yaml');
        appStore.set('isNetworkUpdating', false);
        await expect(reload).resolves.toBe(true);
        expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
    });

    it('reloads a profile renamed after its notice arrived but before this call', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        // The listener follows the name from the notice on.
        const savedAs = followProfileName('a.yaml');
        settings.last_config = 'c.yaml';
        noteProfileRenamed('a.yaml', 'c.yaml');
        await expect(reloadScheduledProfile('a.yaml', savedAs)).resolves.toBe(true);
        expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
    });

    it('reloads when the settings name a rename not yet noted', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        // The backend saved the rename; Edit notes it once its reply arrives.
        const renameNoted = beginProfileRename();
        settings.last_config = 'c.yaml';
        const reload = reloadScheduledProfile('a.yaml');
        await new Promise((resolve) => setTimeout(resolve, 20));
        noteProfileRenamed('a.yaml', 'c.yaml');
        renameNoted();
        await expect(reload).resolves.toBe(true);
        expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
    });

    it('reloads when the settings were read before a rename now noted', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        const { invoke } = await import('../../api.js');
        const read = vi.mocked(invoke).getMockImplementation();
        // The first settings read answers with a.yaml, then the rename lands.
        let renamed = false;
        vi.mocked(invoke).mockImplementation(async (cmd, args) => {
            const answer = await read?.(cmd, args);
            if (String(cmd).includes('settings') && !renamed) {
                renamed = true;
                settings.last_config = 'c.yaml';
                noteProfileRenamed('a.yaml', 'c.yaml');
            }
            return answer;
        });
        try {
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
        } finally {
            vi.mocked(invoke).mockImplementation(read ?? (async () => null));
        }
    });

    it('reloads config.yaml in place when no profile was ever stored', async () => {
        // @ts-ignore: the stored settings may lack last_config.
        settings.last_config = null;
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        try {
            await expect(reloadScheduledProfile('config.yaml')).resolves.toBe(true);
            expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
            expect(restartCore).not.toHaveBeenCalled();
        } finally {
            settings.last_config = 'a.yaml';
        }
    });

    it('gives up when another network operation never lets go', async () => {
        vi.useFakeTimers();
        try {
            appStore.set('isNetworkUpdating', true);
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(10 * 60 * 1000);
            await expect(reload).resolves.toBe(false);
            expect(rebuildWithOverrides).not.toHaveBeenCalled();
            // The lock still belongs to whoever holds it.
            expect(appStore.get('isNetworkUpdating')).toBe(true);
            // A later identical download reloads nothing: a restart is asked for.
            expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
        } finally {
            vi.useRealTimers();
            appStore.set('isNetworkUpdating', false);
        }
    });

    it('asks for no restart when the lock never came free and another profile now runs', async () => {
        vi.useFakeTimers();
        try {
            appStore.set('isNetworkUpdating', true);
            const reload = reloadScheduledProfile('a.yaml');
            await vi.advanceTimersByTimeAsync(60 * 1000);
            settings.last_config = 'b.yaml';
            await vi.advanceTimersByTimeAsync(10 * 60 * 1000);
            await expect(reload).resolves.toBe(false);
            expect(showNotification).not.toHaveBeenCalled();
        } finally {
            vi.useRealTimers();
            appStore.set('isNetworkUpdating', false);
        }
    });

    it('redraws the tray only after reading the group the reloaded core resolves', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        /** @type {string[]} */
        const order = [];
        vi.mocked(syncCoreConfig).mockImplementationOnce(async () => { order.push('sync'); });
        vi.mocked(updateTrayMenu).mockImplementationOnce(async () => { order.push('tray'); });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        await vi.waitFor(() => expect(order).toEqual(['sync', 'tray']));

        // Also when the reload reply was lost: the core may run the new groups.
        order.length = 0;
        vi.mocked(rebuildWithOverrides).mockRejectedValue(new Error('IPC reply lost'));
        vi.mocked(syncCoreConfig).mockImplementationOnce(async () => { order.push('sync'); });
        vi.mocked(updateTrayMenu).mockImplementationOnce(async () => { order.push('tray'); });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        await vi.waitFor(() => expect(order).toEqual(['sync', 'tray']));
    });

    it('replaces a later try when two follows overlap, so none is left that nothing can cancel', async () => {
        vi.useFakeTimers();
        try {
            vi.mocked(followCoreHttpListener).mockResolvedValue('unchanged');
            const follow = trackHttpListener();
            await follow(false);
            // Its later try (15 s next) and a new follow (5 s) read the
            // listener together; the later try schedules first.
            /** @type {(v: any) => void} */
            let release = () => {};
            const gate = new Promise((resolve) => { release = resolve; });
            vi.mocked(getConfig).mockImplementation(() => gate);
            await vi.advanceTimersByTimeAsync(5000);
            const overlapping = follow(false);
            release({ 'mixed-port': 7891 });
            await overlapping;
            await vi.advanceTimersByTimeAsync(0);
            vi.mocked(getConfig).mockResolvedValue({ 'mixed-port': 7891 });
            vi.mocked(followCoreHttpListener).mockClear();
            // Still not followed: one chain of later tries runs (5, 15 and
            // 45 s), not a second one from the replaced timer.
            await vi.advanceTimersByTimeAsync(10 * 60 * 1000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(3);
        } finally {
            vi.useRealTimers();
            vi.mocked(followCoreHttpListener).mockReset().mockResolvedValue('followed');
        }
    });

    it('keeps the profile the core runs when the reload is refused', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(restartCore).not.toHaveBeenCalled();
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('warns when the new content runs without the DNS rewrite', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false, core_reload_confirmed: true, runtime_restore_success: false });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
        expect(restartCore).not.toHaveBeenCalled();
    });

    it('warns when the reload could not be confirmed', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: true });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
    });

    it('follows the listener when the reload could not be confirmed', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: true });
        vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'mixed-port': 7891 });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
    });

    it('redraws the tray when the reload could not be confirmed, since the core may run the new nodes', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false, hot_reload_uncertain: true });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        await vi.waitFor(() => expect(updateTrayMenu).toHaveBeenCalledWith(true));
    });

    it('keeps following the listener while its system proxy could not be told apart from another program\'s', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'mixed-port': 7891 });
        vi.mocked(followCoreHttpListener).mockResolvedValueOnce('unchanged');
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);

        // Same port next time: followed again, as the proxy may still name the old one.
        vi.mocked(getConfig).mockResolvedValue({ 'mixed-port': 7891 });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(2);

        // Once followed, an unchanged port is left alone.
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(2);
    });

    it('waits for a rename saved during the port read before rebuilding', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        /** @type {() => void} */
        let renameNoted = () => {};
        vi.mocked(getConfig).mockImplementationOnce(async () => {
            renameNoted = beginProfileRename();
            return { 'mixed-port': 7890 };
        });
        const reload = reloadScheduledProfile('a.yaml');
        await new Promise((resolve) => setTimeout(resolve, 20));
        expect(rebuildWithOverrides).not.toHaveBeenCalled();
        settings.last_config = 'e.yaml';
        noteProfileRenamed('a.yaml', 'e.yaml');
        renameNoted();
        await expect(reload).resolves.toBe(true);
        expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
    });

    it('follows the listener when the reload reply was lost', async () => {
        vi.mocked(rebuildWithOverrides).mockRejectedValue(new Error('IPC reply lost'));
        vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'mixed-port': 7891 });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
    });

    it('loads the stored profile under the name a rename gave it during the port read, when given none', async () => {
        vi.mocked(getConfig).mockImplementationOnce(async () => {
            settings.last_config = 'c.yaml';
            noteProfileRenamed('a.yaml', 'c.yaml');
            return { 'mixed-port': 7890 };
        });
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'c.yaml' });
            await expect(reloadScheduledProfile(null)).resolves.toBe(true);
            expect(restartCore).toHaveBeenCalledWith('c.yaml', []);
        } finally {
            noteRunningProfile('');
        }
    });

    it('loads the repaired profile when the core fell back to the minimal config', async () => {
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'a.yaml' });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            expect(rebuildWithOverrides).not.toHaveBeenCalled();
            expect(restartCore).toHaveBeenCalledWith('a.yaml', []);
            expect(appStore.get('isNetworkUpdating')).toBe(false);
        } finally {
            noteRunningProfile('');
        }
    });

    it('warns when loading the repaired profile over the minimal config failed before the core answered', async () => {
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockRejectedValueOnce(new Error('IPC unavailable'));
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
            expect(showNotification).toHaveBeenCalledWith('IPC unavailable', 'warning');
            expect(appStore.get('isNetworkUpdating')).toBe(false);
        } finally {
            noteRunningProfile('');
        }
    });

    it('points the system proxy at the repaired profile when it listens elsewhere', async () => {
        noteRunningProfile(null);
        try {
            vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'mixed-port': 7892 });
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'a.yaml' });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
        } finally {
            noteRunningProfile('');
        }
    });

    it('loads the name a rename gave the profile while the port was read', async () => {
        const savedAs = followProfileName('a.yaml');
        vi.mocked(getConfig).mockImplementationOnce(async () => {
            settings.last_config = 'c.yaml';
            noteProfileRenamed('a.yaml', 'c.yaml');
            return { 'mixed-port': 7890 };
        });
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'c.yaml' });
            await expect(reloadScheduledProfile('a.yaml', savedAs)).resolves.toBe(true);
            expect(restartCore).toHaveBeenCalledWith('c.yaml', []);
        } finally {
            noteRunningProfile('');
        }
    });

    it('waits for a rename saved during the port read before choosing the profile to load', async () => {
        const savedAs = followProfileName('a.yaml');
        vi.mocked(getConfig).mockImplementationOnce(async () => {
            // Edit renamed the file; its reply has not come back yet.
            const noted = beginProfileRename();
            settings.last_config = 'c.yaml';
            setTimeout(() => { noteProfileRenamed('a.yaml', 'c.yaml'); noted(); }, 20);
            return { 'mixed-port': 7890 };
        });
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'c.yaml' });
            await expect(reloadScheduledProfile('a.yaml', savedAs)).resolves.toBe(true);
            expect(restartCore).toHaveBeenCalledWith('c.yaml', []);
        } finally {
            noteRunningProfile('');
        }
    });

    it('follows the listener of a fallback the backend loaded over the minimal config', async () => {
        noteRunningProfile(null);
        try {
            vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValueOnce({ 'mixed-port': 7893 });
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'b.yaml' });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
        } finally {
            noteRunningProfile('');
        }
    });

    it('loads the stored profile on the minimal config when given none', async () => {
        settings.last_config = 'b.yaml';
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'b.yaml' });
            await expect(reloadScheduledProfile(null)).resolves.toBe(true);
            expect(rebuildWithOverrides).not.toHaveBeenCalled();
            expect(restartCore).toHaveBeenCalledWith('b.yaml', []);
        } finally {
            noteRunningProfile('');
        }
    });

    it('redraws the tray after loading the repaired profile over the minimal config', async () => {
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'a.yaml' });
            await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(true);
            await vi.waitFor(() => expect(updateTrayMenu).toHaveBeenCalledWith(true));
        } finally {
            noteRunningProfile('');
        }
    });

    it('reads the stored profile again when a rename moved its file during the read', async () => {
        // The first read names the file the rename already moved away.
        settings.last_config = 'old.yaml';
        profiles.splice(0, profiles.length, { name: 'a.yaml' }, { name: 'c.yaml' });
        const answer = vi.mocked(invoke).getMockImplementation();
        let renamed = false;
        vi.mocked(invoke).mockImplementation(async (cmd, ...rest) => {
            if (!renamed && String(cmd).includes('settings')) {
                renamed = true;
                const stale = { ...settings };
                settings.last_config = 'c.yaml';
                return stale;
            }
            return answer?.(cmd, ...rest);
        });
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'c.yaml' });
            await expect(reloadScheduledProfile(null)).resolves.toBe(true);
            expect(restartCore).toHaveBeenCalledWith('c.yaml', []);
        } finally {
            vi.mocked(invoke).mockImplementation(answer);
            noteRunningProfile('');
        }
    });

    it('loads the followed name when the minimal config and the settings were read before a rename', async () => {
        // The first read (before the lock) sees a.yaml; the second answers
        // with the pre-rename name while the rename lands, so the file is
        // already c.yaml.
        settings.last_config = 'a.yaml';
        const answer = vi.mocked(invoke).getMockImplementation();
        let reads = 0;
        vi.mocked(invoke).mockImplementation(async (cmd, ...rest) => {
            if (String(cmd).includes('settings') && ++reads === 2) {
                const stale = { ...settings };
                settings.last_config = 'c.yaml';
                noteProfileRenamed('a.yaml', 'c.yaml');
                return stale;
            }
            return answer?.(cmd, ...rest);
        });
        const savedAs = followProfileName('a.yaml');
        noteRunningProfile(null);
        try {
            vi.mocked(restartCore).mockResolvedValue({ active_config: 'c.yaml' });
            await expect(reloadScheduledProfile('a.yaml', savedAs)).resolves.toBe(true);
            expect(restartCore).toHaveBeenCalledWith('c.yaml', []);
        } finally {
            vi.mocked(invoke).mockImplementation(answer);
            noteRunningProfile('');
        }
    });

    it('asks for a restart when the settings cannot be read again on the minimal config', async () => {
        // The stored file is gone (a rename moved it) and every later
        // settings read fails.
        settings.last_config = 'old.yaml';
        const answer = vi.mocked(invoke).getMockImplementation();
        let listed = false;
        vi.mocked(invoke).mockImplementation(async (cmd, ...rest) => {
            if (String(cmd).includes('list_configs')) listed = true;
            else if (listed && String(cmd).includes('settings')) throw new Error('settings unreadable');
            return answer?.(cmd, ...rest);
        });
        noteRunningProfile(null);
        try {
            await expect(reloadScheduledProfile(null)).resolves.toBe(false);
            expect(restartCore).not.toHaveBeenCalled();
            expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
            expect(appStore.get('isNetworkUpdating')).toBe(false);
        } finally {
            vi.mocked(invoke).mockImplementation(answer);
            noteRunningProfile('');
        }
    });

    it('stays on the minimal config when the stored profile is gone', async () => {
        settings.last_config = 'b.yaml';
        profiles.splice(0, profiles.length, { name: 'a.yaml' });
        noteRunningProfile(null);
        try {
            await expect(reloadScheduledProfile(null)).resolves.toBe(false);
            expect(restartCore).not.toHaveBeenCalled();
        } finally {
            noteRunningProfile('');
        }
    });

    it('reloads whichever profile is current when given none', async () => {
        settings.last_config = 'b.yaml';
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: true });
        await expect(reloadScheduledProfile(null)).resolves.toBe(true);
        expect(rebuildWithOverrides).toHaveBeenCalledTimes(1);
    });
});

describe('following the listener across a reload run elsewhere', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        vi.mocked(getConfig).mockReset().mockResolvedValue({ 'mixed-port': 7890 });
    });

    it('points the system proxy at a listener the startup rebuild moved', async () => {
        vi.mocked(getConfig).mockResolvedValue({ 'mixed-port': 7891 });
        const follow = trackHttpListener();
        await follow();
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
    });

    it('re-points the system proxy on reopen even when the port did not move', async () => {
        // A follow the closed window still had pending went with it: the
        // proxy may name an older port than the one the core kept.
        const follow = trackHttpListener();
        await follow();
        expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
    });

    it('keeps looking after a reopen rebuild whose outcome is unknown', async () => {
        vi.useFakeTimers();
        try {
            // The old listener first; the timed-out rebuild lands a little later.
            vi.mocked(getConfig).mockResolvedValueOnce({ 'mixed-port': 7890 }).mockResolvedValue({ 'mixed-port': 7891 });
            await trackHttpListener()(true);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(1);
            await vi.advanceTimersByTimeAsync(5000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(2);
            await vi.advanceTimersByTimeAsync(60000);
            expect(followCoreHttpListener).toHaveBeenCalledTimes(2);
        } finally {
            vi.useRealTimers();
        }
    });
});
