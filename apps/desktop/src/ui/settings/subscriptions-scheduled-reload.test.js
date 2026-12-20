import { describe, it, expect, vi, beforeEach } from 'vitest';

const settings = { last_config: 'a.yaml', config_order: ['a.yaml'], custom_args: [] };

vi.mock('../../api.js', () => ({
    invoke: vi.fn(async (cmd) => (String(cmd).includes('settings') ? { ...settings } : null)),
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

import { restartCore, closeAllConnections } from '../../api.js';
import { rebuildWithOverrides } from '../prism.js';
import { switchToConfig } from '../lifecycle.js';
import { appStore } from '../state.js';
import { reloadScheduledProfile } from './subscriptions.js';

describe('scheduled update of the running profile', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        settings.last_config = 'a.yaml';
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

    it('leaves the core alone when another profile is running', async () => {
        settings.last_config = 'b.yaml';
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(rebuildWithOverrides).not.toHaveBeenCalled();
        expect(appStore.get('isNetworkUpdating')).toBe(false);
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

    it('keeps the profile the core runs when the reload is refused', async () => {
        vi.mocked(rebuildWithOverrides).mockResolvedValue({ hot_reload_success: false });
        await expect(reloadScheduledProfile('a.yaml')).resolves.toBe(false);
        expect(restartCore).not.toHaveBeenCalled();
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });
});
