import { describe, it, expect, vi, beforeEach } from 'vitest';

const GB = 1024 ** 3;
const settings = { last_config: 'a.yaml', config_order: ['a.yaml'], custom_args: [] };
/** What the backend holds now. */
/** @type {any[]} */
let configs = [];
/** What the profile list cache last read. */
/** @type {any[]} */
let staleConfigs = [];

vi.mock('../../api.js', () => ({
    invoke: vi.fn(async (cmd) => {
        if (String(cmd).includes('settings')) return { ...settings };
        if (String(cmd).includes('list_configs')) return configs;
        return null;
    }),
    restartCore: vi.fn(),
    abortLatencyTests: vi.fn(),
    clearProviderCache: vi.fn(),
}));
vi.mock('../lifecycle.js', () => ({
    switchToConfig: vi.fn(),
    postRestartRecovery: vi.fn(),
    withPageBusy: (fn) => fn(),
    restartedProfile: (r, requested) => (r && 'active_config' in r ? r.active_config ?? '' : requested),
    persistActiveConfig: vi.fn(async () => null),
}));
vi.mock('../tray.js', () => ({ updateTrayMenu: vi.fn().mockResolvedValue(undefined) }));
vi.mock('../cache.js', () => ({
    // A cache that never refreshes on its own: only a forced read sees a save.
    getSettingsCached: vi.fn(async () => ({ ...settings })),
    getConfigsCached: vi.fn(async () => staleConfigs),
    invalidateSettingsCache: vi.fn(),
    invalidateConfigsCache: vi.fn(),
    invalidateProxiesCache: vi.fn(),
    invalidateConfigCache: vi.fn(),
}));
import { invoke } from '../../api.js';
import { Bus, Events } from '../events.js';
import { initSubscriptionSettings } from './subscriptions.js';

const profile = (/** @type {number} */ usedGb) => ({
    name: 'a.yaml',
    url_display: 'https://example.com/sub',
    sub_info: `upload=0; download=${usedGb * GB}; total=${100 * GB}; expire=0`,
});
const usage = (/** @type {HTMLElement} */ list) => list.querySelector('[role="progressbar"]')?.getAttribute('aria-valuenow');

const mount = () => {
    const page = document.createElement('section');
    page.dataset.page = 'settings';
    const list = document.createElement('div');
    page.append(list);
    document.body.append(page);
    const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
    return { page, list, ctl };
};
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
const listReads = () => vi.mocked(invoke).mock.calls.filter(([cmd]) => String(cmd).includes('list_configs')).length;

describe('scheduled subscription update', () => {
    beforeEach(() => {
        document.body.replaceChildren();
        configs = [profile(14)];
        staleConfigs = configs;
        vi.mocked(invoke).mockClear();
    });

    it('redraws the card in view with the saved usage', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        expect(usage(list)).toBe('14');

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        ctl.destroy();
    });

    it('redraws a hidden list when its page is shown again', async () => {
        const { page, list, ctl } = mount();
        await ctl.renderConfigs(true);
        page.classList.add('hidden');
        const reads = listReads();

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await settle();
        expect(listReads()).toBe(reads);

        page.classList.remove('hidden');
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        ctl.destroy();
    });

    it('keeps a scheduled redraw that a config change on a hidden page cut short', async () => {
        const { page, list, ctl } = mount();
        await ctl.renderConfigs(true);
        /** @type {() => void} */
        let release = () => {};
        const held = new Promise((resolve) => { release = () => resolve(undefined); });
        vi.mocked(invoke).mockImplementationOnce(async () => { await held; return { ...settings }; });

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        // The page is left and a profile switch lands while that redraw reads.
        page.classList.add('hidden');
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        release();
        await settle();
        expect(usage(list)).toBe('14');

        page.classList.remove('hidden');
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        ctl.destroy();
    });

    it('waits for a card drag to end before redrawing', async () => {
        configs = [profile(14), { ...profile(5), name: 'b.yaml' }];
        staleConfigs = configs;
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const card = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"]'));
        const handle = /** @type {HTMLElement} */ (card.querySelector('.sub-drag-handle'));
        handle.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0, clientY: 10 }));

        configs = [profile(30), { ...profile(5), name: 'b.yaml' }];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await settle();
        // The held card is still the one in the list.
        expect(list.querySelector('[data-config-name="a.yaml"]')).toBe(card);

        document.dispatchEvent(new MouseEvent('mouseup', { bubbles: true, button: 0, clientY: 10 }));
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        expect(list.querySelectorAll('[data-config-name="a.yaml"]')).toHaveLength(1);
        ctl.destroy();
    });

    it('keeps keyboard focus on the same control through a redraw', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const button = /** @type {HTMLButtonElement} */ (list.querySelector('[data-config-name="a.yaml"] button'));
        const index = [...(list.querySelector('[data-config-name="a.yaml"]')?.querySelectorAll('button') ?? [])].indexOf(button);
        button.focus();

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        const redrawn = list.querySelector('[data-config-name="a.yaml"]')?.querySelectorAll('button')[index];
        expect(redrawn).not.toBe(button);
        expect(document.activeElement).toBe(redrawn);
        ctl.destroy();
    });

    it('stops redrawing once destroyed', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        ctl.destroy();

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await settle();
        expect(usage(list)).toBe('14');
    });
});
