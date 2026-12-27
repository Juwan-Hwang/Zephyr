import { describe, it, expect, vi, beforeEach } from 'vitest';
import { yaml } from '../../test/yaml.js';

const settings = { last_config: 'a.yaml', config_order: ['a.yaml', 'b.yaml', 'c.yaml'], custom_args: [] };
const configs = [{ name: 'a.yaml' }, { name: 'b.yaml' }, { name: 'c.yaml' }];

vi.mock('../../api.js', () => ({
    invoke: vi.fn(async (cmd, args) => {
        if (cmd === 'save_settings') { Object.assign(settings, args.settings); return null; }
        if (String(cmd).includes('settings')) return { ...settings };
        if (String(cmd).includes('list_configs')) return configs;
        return null;
    }),
    restartCore: vi.fn(),
    abortLatencyTests: vi.fn(),
    clearProviderCache: vi.fn(),
}));
/** @type {Promise<void> | null} A slot the test holds back. */
let slotGate = null;
vi.mock('./sub-download-gate.js', async (importOriginal) => ({ ...(await importOriginal()), subDownloadSlot: async () => { if (slotGate) await slotGate; } }));
vi.mock('../lifecycle.js', () => ({
    switchToConfig: vi.fn(),
    postRestartRecovery: vi.fn(),
    withPageBusy: (fn) => fn(),
    restartedProfile: (r, requested) => (r && 'active_config' in r ? r.active_config ?? '' : requested),
    persistActiveConfig: vi.fn(async () => null),
}));
vi.mock('../tray.js', () => ({ updateTrayMenu: vi.fn().mockResolvedValue(undefined) }));
vi.mock('../cache.js', () => ({
    getSettingsCached: vi.fn(async () => ({ ...settings })),
    getConfigsCached: vi.fn(async () => configs),
    invalidateSettingsCache: vi.fn(),
    invalidateConfigsCache: vi.fn(),
    invalidateProxiesCache: vi.fn(), invalidateCoreCaches: vi.fn(),
    invalidateConfigCache: vi.fn(),
}));

import { COMMANDS } from '@zephyr/shared';
import { invoke, restartCore } from '../../api.js';
import { postRestartRecovery, persistActiveConfig, switchToConfig } from '../lifecycle.js';
import { appStore } from '../state.js';
import { translations } from '../../i18n.js';
import { Bus, Events } from '../events.js';
import { initSubscriptionSettings, createDownloadGate, _subUpdateStateForTests, keepFallbackProfile } from './subscriptions.js';

const names = (/** @type {HTMLElement} */ list) => [...list.querySelectorAll('[data-config-name]')].map(c => /** @type {HTMLElement} */ (c).dataset.configName);

describe('subscription card reorder', () => {
    beforeEach(() => { document.body.replaceChildren(); settings.config_order = ['a.yaml', 'b.yaml', 'c.yaml']; });

    it('keeps all filenames visible and flags only unreadable metadata', async () => {
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        for (const all of [false, true]) {
            vi.mocked(invoke).mockResolvedValueOnce(settings).mockResolvedValueOnce(configs.map((entry, i) => ({
                ...entry, metadata_unavailable: all || i === 1,
            })));
            await ctl.renderConfigs(true);
            expect(names(list)).toEqual(['a.yaml', 'b.yaml', 'c.yaml']);
            expect(list.querySelectorAll('.sub-metadata-warning')).toHaveLength(all ? 3 : 1);
            const affected = list.querySelector('[data-config-name="b.yaml"]');
            expect(affected.querySelector('.sub-metadata-warning').textContent).toBeTruthy();
            affected.click();
            expect(switchToConfig).not.toHaveBeenCalled();
        }
        ctl.destroy();
    });

    it('cards are focusable, have a drag handle, and Alt+↓ / Alt+↑ move and save', async () => {
        const list = document.createElement('div');
        list.id = 'configs-list';
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        expect(names(list)).toEqual(['a.yaml', 'b.yaml', 'c.yaml']);

        const a = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"]'));
        expect(a.tabIndex).toBe(0);
        expect(a.querySelector('.sub-drag-handle')).not.toBeNull();

        a.focus();
        a.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', altKey: true, bubbles: true }));
        await vi.waitFor(() => expect(settings.config_order).toEqual(['b.yaml', 'a.yaml', 'c.yaml']));
        expect(names(list)).toEqual(['b.yaml', 'a.yaml', 'c.yaml']);
        expect(document.activeElement).toBe(a);
        expect(vi.mocked(invoke)).toHaveBeenCalledWith(COMMANDS.SAVE_SETTINGS, expect.anything());

        a.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowUp', altKey: true, bubbles: true }));
        await vi.waitFor(() => expect(settings.config_order).toEqual(['a.yaml', 'b.yaml', 'c.yaml']));

        // Already first: nothing moves.
        a.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowUp', altKey: true, bubbles: true }));
        expect(names(list)).toEqual(['a.yaml', 'b.yaml', 'c.yaml']);
        ctl.destroy();
    });

    it('a redraw that read the settings before a move was saved still shows the move', async () => {
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        // A redraw reads the old order, then waits on the profile list.
        /** @type {(v: unknown) => void} */
        let releaseList = () => {};
        const answer = vi.mocked(invoke).getMockImplementation();
        vi.mocked(invoke).mockImplementationOnce(async (cmd, args) => answer?.(cmd, args))
            .mockImplementationOnce(() => new Promise((resolve) => { releaseList = () => resolve(configs); }));
        const redraw = ctl.renderConfigs(true);
        await vi.waitFor(() => expect(vi.mocked(invoke).mock.calls.at(-1)?.[0]).toBe(COMMANDS.LIST_CONFIGS));

        const a = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"]'));
        a.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', altKey: true, bubbles: true }));
        await vi.waitFor(() => expect(settings.config_order).toEqual(['b.yaml', 'a.yaml', 'c.yaml']));
        releaseList(undefined);
        await redraw;
        expect(names(list)).toEqual(['b.yaml', 'a.yaml', 'c.yaml']);
        ctl.destroy();
    });
});

describe('subscription rule binding conflicts', () => {
    it.each([false, true])('keeps a menu only while its profile remains in the refreshed list (removed=%s)', async (removed) => {
        document.body.replaceChildren();
        let profiles = [...configs];
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return profiles;
            if (command === COMMANDS.RULE_LIST) return [];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            const origin = list.querySelector('[data-config-name="a.yaml"]');
            origin.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('.ctx-menu-root')).not.toBeNull());
            const menu = document.querySelector('.ctx-menu-root');
            if (removed) profiles = profiles.filter((profile) => profile.name !== 'a.yaml');
            await ctl.renderConfigs(true);
            expect(origin.isConnected).toBe(false);
            expect(menu.isConnected).toBe(!removed);
        } finally { ctl.destroy(); document.body.replaceChildren(); }
    });

    it.each(['close', 'destroy'])('releases a held Retry focus listener when the menu is %s', async (action) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        let reads = 0;
        let finish;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) {
                if (++reads === 1) throw new Error('Read failed');
                return new Promise((resolve) => { finish = resolve; });
            }
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        const added = vi.spyOn(document, 'addEventListener');
        const removed = vi.spyOn(document, 'removeEventListener');
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('button[aria-label*="mine.prism"]')?.classList.contains('hidden')).toBe(false));
            const retry = document.querySelector('button[aria-label*="mine.prism"]');
            retry.focus();
            added.mockClear();
            retry.click();
            const focusListener = added.mock.calls.find(([event]) => event === 'focusin')?.[1];
            expect(focusListener).toBeTypeOf('function');
            if (action === 'destroy') ctl.destroy();
            else document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
            await vi.waitFor(() => expect(removed).toHaveBeenCalledWith('focusin', focusListener));
        } finally { finish?.('rules: []\n'); ctl.destroy(); added.mockRestore(); removed.mockRestore(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each([false, true])('destroy closes only its mounted subscription menu (replaced=%s)', async (replaced) => {
        document.body.replaceChildren();
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const firstList = document.createElement('div');
        const secondList = document.createElement('div');
        document.body.append(firstList, secondList);
        const first = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: firstList });
        const second = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: secondList });
        try {
            await first.renderConfigs(true);
            firstList.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('.ctx-menu-root')).not.toBeNull());
            const originalMenu = document.querySelector('.ctx-menu-root');
            if (replaced) {
                await second.renderConfigs(true);
                secondList.querySelector('[data-config-name="b.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
                await vi.waitFor(() => expect(document.querySelector('.ctx-menu-root')).not.toBeNull());
                expect(document.querySelector('.ctx-menu-root')).not.toBe(originalMenu);
            }
            first.destroy();
            expect(originalMenu.isConnected).toBe(false);
            expect(document.querySelector('.ctx-menu-root') !== null).toBe(replaced);
        } finally { first.destroy(); second.destroy(); document.body.replaceChildren(); }
    });

    it.each(['Escape', 'superseded', 'destroy'])('disposes pending request listeners immediately when %s', async (cancel) => {
        document.body.replaceChildren();
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return new Promise(() => {});
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        const added = vi.spyOn(document, 'addEventListener');
        const removed = vi.spyOn(document, 'removeEventListener');
        try {
            await ctl.renderConfigs(true);
            added.mockClear();
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            const pending = added.mock.calls.filter(([type]) => type === 'click' || type === 'keydown');
            if (cancel === 'Escape') document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
            else if (cancel === 'destroy') ctl.destroy();
            else list.querySelector('[data-config-name="b.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            expect(pending).toHaveLength(2);
            pending.forEach(([type, listener]) => expect(removed).toHaveBeenCalledWith(type, listener, true));
        } finally { ctl.destroy(); added.mockRestore(); removed.mockRestore(); document.body.replaceChildren(); }
    });

    it.each(['click', 'Escape'])('cancels a pending context menu on %s', async (cancel) => {
        document.body.replaceChildren();
        let finish;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return new Promise((resolve) => { finish = resolve; });
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        const action = document.createElement('button');
        action.addEventListener('click', (event) => event.stopPropagation());
        document.body.append(list, action);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            const card = list.querySelector('[data-config-name="a.yaml"]');
            card.focus();
            card.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 0 }));
            if (cancel === 'click') action.click();
            else document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
            finish([]);
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(document.querySelector('.ctx-menu-root')).toBeNull();
            if (cancel === 'Escape') expect(document.activeElement).toBe(card);
        } finally { ctl.destroy(); document.body.replaceChildren(); }
    });

    it.each(['open', 'closed', 'origin-removed'])('shows a late binding read failure only while its menu is current (%s)', async (state) => {
        document.body.innerHTML = '<div id="notif-container"></div>';
        let fail;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) return new Promise((_resolve, reject) => { fail = reject; });
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')).not.toBeNull());
            const retry = document.querySelector('input[data-filename="mine.prism.yaml"]').closest('div').querySelector('button');
            if (state === 'closed') document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
            if (state === 'origin-removed') list.querySelector('[data-config-name="a.yaml"]').remove();
            fail(new Error('Binding read failed'));
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(document.getElementById('notif-container').textContent.includes('Binding read failed')).toBe(state !== 'closed');
            expect(retry.classList.contains('hidden')).toBe(state === 'closed');
        } finally { ctl.destroy(); document.body.replaceChildren(); }
    });

    it.each(['success', 'failure', 'moved', 'pattern'])('keeps focus owned by a binding Retry after %s', async (outcome) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        let reads = 0;
        let complete;
        let fail;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) {
                if (++reads === 1) throw new Error('Initial read failed');
                return new Promise((resolve, reject) => { complete = resolve; fail = reject; });
            }
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        const other = document.createElement('button');
        document.body.append(list, other);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('button[aria-label*="mine.prism"]')?.classList.contains('hidden')).toBe(false));
            const retry = document.querySelector('button[aria-label*="mine.prism"]');
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            retry.focus();
            retry.click();
            if (outcome === 'moved') other.focus();
            if (outcome === 'failure') fail(new Error('Retry failed'));
            else complete(outcome === 'pattern' ? '__when__: {profile: "Home*"}\nrules: []\n' : 'rules: []\n');
            await vi.waitFor(() => expect(retry.disabled).toBe(false));
            if (outcome === 'pattern') {
                expect(document.activeElement.textContent).toContain('YAML');
                expect(document.activeElement.className).toContain('focus-visible:outline');
                expect(checkbox.disabled).toBe(true);
            } else expect(document.activeElement).toBe(outcome === 'moved' ? other : outcome === 'failure' ? retry : checkbox);
        } finally { complete?.('rules: []\n'); ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each([false, true])('ignores stale menu requests and removed origin cards (removed=%s)', async (removed) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        const replies = [];
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return new Promise((resolve) => { replies.push(resolve); });
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) return 'rules: []\n';
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            list.querySelector('[data-config-name="b.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            expect(replies).toHaveLength(2);
            if (removed) list.querySelector('[data-config-name="b.yaml"]').remove();
            replies[1]([{ filename: 'newest.prism.yaml', rule_count: 1 }]);
            if (!removed) await vi.waitFor(() => expect(document.querySelector('input[data-filename="newest.prism.yaml"]')).not.toBeNull());
            replies[0]([{ filename: 'stale.prism.yaml', rule_count: 1 }]);
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(document.querySelectorAll('.ctx-menu-root')).toHaveLength(removed ? 0 : 1);
            expect(document.querySelector('input[data-filename="stale.prism.yaml"]')).toBeNull();
            if (!removed) expect(document.querySelector('input[data-filename="newest.prism.yaml"]')).not.toBeNull();
        } finally { ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each(['retained', 'removed', 'readded', 'escape', 'moved'])('opens a pending keyboard menu only if its profile survives card replacement: %s', async (state) => {
        const removed = state === 'removed' || state === 'readded';
        document.body.replaceChildren();
        let profiles = [...configs];
        let finish;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return profiles;
            if (command === COMMANDS.RULE_LIST) return new Promise((resolve) => { finish = resolve; });
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            const origin = list.querySelector('[data-config-name="a.yaml"]');
            origin.focus();
            origin.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 0 }));
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            if (removed) profiles = profiles.filter((profile) => profile.name !== 'a.yaml');
            await ctl.renderConfigs(true);
            expect(origin.isConnected).toBe(false);
            if (state === 'readded') {
                profiles = [...profiles, { name: 'a.yaml', auto_update_interval: 43200 }];
                await ctl.renderConfigs(true);
            }
            const other = document.createElement('button');
            document.body.appendChild(other);
            if (state === 'moved') other.focus();
            if (state === 'escape') {
                document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
                expect(document.activeElement).toBe(list.querySelector('[data-config-name="a.yaml"]'));
            }
            finish([]);
            if (removed || state === 'escape' || state === 'moved') {
                await new Promise((resolve) => setTimeout(resolve, 0));
                expect(document.querySelector('.ctx-menu-root')).toBeNull();
            } else {
                await vi.waitFor(() => expect(document.querySelector('.ctx-menu-root')).not.toBeNull());
                expect(document.activeElement).toBe(document.querySelector('.ctx-menu-root button'));
                document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
                expect(document.activeElement).toBe(list.querySelector('[data-config-name="a.yaml"]'));
            }
        } finally { finish?.([]); ctl.destroy(); document.body.replaceChildren(); }
    });

    it.each(['en', 'zh'])('shows localized pattern-binding guidance in %s', async (language) => {
        const priorLanguage = appStore.get('currentLang');
        appStore.set('currentLang', language);
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        let writes = 0;
        let reads = 0;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_READ) { reads++; return '__when__: { profile: ["a*"] }\nrules: []\n'; }
            if (command === COMMANDS.RULE_UPDATE) { writes++; return null; }
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.indeterminate).toBe(true));
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            expect(checkbox.disabled).toBe(true);
            expect(checkbox.title).toBe(translations[language].ruleBindingPatternHint);
            expect(checkbox.closest('label').parentElement.querySelector('span[title]').title).toBe(checkbox.title);
            expect(checkbox.closest('label').parentElement.textContent).toContain(translations[language].ruleBindingPatternHint);
            expect(document.querySelector('button[aria-label*="mine.prism"]').classList.contains('hidden')).toBe(true);
            const readsAtLoad = reads;
            checkbox.dispatchEvent(new Event('change'));
            const { queueRuleWrite } = await import('../rule-library/write-queue.js');
            await queueRuleWrite(async () => {});
            expect(reads).toBe(readsAtLoad);
            expect(writes).toBe(0);
        } finally { ctl.destroy(); appStore.set('currentLang', priorLanguage); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each([{ readFails: false, freshBound: true }, { readFails: false, freshBound: false }, { readFails: true, freshBound: true }])('reloads a conflicting binding before enabling its checkbox: %j', async ({ readFails, freshBound }) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        let reads = 0;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_READ) {
                reads++;
                if (reads >= 3 && readFails) throw new Error('read failed');
                return reads >= 3 ? `# changed by another editor\n__when__: { profile: [${freshBound ? 'a, b' : 'b'}] }\nrules: []\n` : '__when__: { profile: [a] }\nrules: []\n';
            }
            if (command === COMMANDS.RULE_UPDATE) throw new Error('RULE_FILE_CHANGED: Reopen and retry.');
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            expect(checkbox.checked).toBe(true);
            checkbox.checked = false;
            checkbox.dispatchEvent(new Event('change'));
            await vi.waitFor(() => expect(reads).toBe(3));
            if (readFails) {
                await vi.waitFor(() => expect(document.querySelector('button[aria-label*="mine.prism"]')?.classList.contains('hidden')).toBe(false));
                expect(checkbox.disabled).toBe(true);
            } else {
                await vi.waitFor(() => expect(checkbox.disabled).toBe(false));
                expect(checkbox.checked).toBe(freshBound);
            }
        } finally {
            ctl.destroy();
            vi.unstubAllGlobals();
            document.body.replaceChildren();
        }
    });

    it('reads and writes a subscription binding after earlier queued rule edits', async () => {
        vi.stubGlobal('jsyaml', yaml);
        const { queueRuleWrite } = await import('../rule-library/write-queue.js');
        document.body.replaceChildren();
        let file = '__when__: {profile: [a, b]}\nrules: []\n';
        let reads = 0;
        let written;
        const precedingEdit = '__when__: {profile: [a, b]}\nrules: ["DOMAIN,new.com,DIRECT"]\n';
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) { reads++; return file; }
            if (command === COMMANDS.RULE_UPDATE) { written = args; file = args.content; return file; }
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        let release;
        let blocker;
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            blocker = queueRuleWrite(() => new Promise((resolve) => { release = () => {
                file = precedingEdit;
                resolve();
            }; }));
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            checkbox.checked = false;
            checkbox.dispatchEvent(new Event('change'));
            await Promise.resolve();
            expect(reads).toBe(1);
            release();
            await blocker;
            await vi.waitFor(() => expect(written).toBeDefined());
            expect(written.expectedContent).toBe(precedingEdit);
            expect(yaml.load(written.content)).toEqual({ __when__: {profile: ['b']}, rules: ['DOMAIN,new.com,DIRECT'] });
            await vi.waitFor(() => expect(checkbox.disabled).toBe(false));
            expect(checkbox.checked).toBe(false);
        } finally { release?.(); await blocker; await queueRuleWrite(async () => {}); ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each(['saved', 'conflict', 'conflict-read-failed'])('refreshes a reopened binding after an older menu write and ignores its stale initial read: %s', async (outcome) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        const oldFile = '__when__: {profile: [a, b]}\nrules: []\n';
        let file = oldFile;
        let reads = 0;
        let freshReadFails = outcome === 'conflict-read-failed';
        let finishWrite;
        let finishOldRead;
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) {
                if (++reads === 3) return new Promise((resolve) => { finishOldRead = resolve; });
                if (reads >= 4 && freshReadFails) throw new Error('Fresh binding read failed');
                return file;
            }
            if (command === COMMANDS.RULE_UPDATE) return new Promise((resolve, reject) => { finishWrite = () => {
                if (outcome === 'saved') { file = args.content; resolve(file); }
                else {
                    file = '__when__: {profile: [b]}\nrules: ["MATCH,DIRECT"]\n';
                    reject(new Error('RULE_FILE_CHANGED: Reopen and retry.'));
                }
            }; });
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            const card = list.querySelector('[data-config-name="a.yaml"]');
            card.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const first = document.querySelector('input[data-filename="mine.prism.yaml"]');
            first.checked = false;
            first.dispatchEvent(new Event('change'));
            await vi.waitFor(() => expect(finishWrite).toBeTypeOf('function'));
            document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
            card.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(finishOldRead).toBeTypeOf('function'));
            const reopened = document.querySelector('input[data-filename="mine.prism.yaml"]');
            expect(reopened).not.toBe(first);
            finishWrite();
            await vi.waitFor(() => expect(reads).toBeGreaterThanOrEqual(4));
            if (freshReadFails) {
                const retry = document.querySelector('button[aria-label*="mine.prism"]');
                await vi.waitFor(() => expect(retry.classList.contains('hidden')).toBe(false));
                expect(reopened.disabled).toBe(true);
                freshReadFails = false;
                retry.click();
            }
            await vi.waitFor(() => expect(reopened.disabled).toBe(false));
            expect(reopened.checked).toBe(false);
            finishOldRead(oldFile);
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(reopened.checked).toBe(false);
        } finally {
            finishWrite?.(); finishOldRead?.(file);
            const { queueRuleWrite } = await import('../rule-library/write-queue.js');
            await queueRuleWrite(async () => {});
            ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren();
        }
    });

    it('refreshes a reopened row when a queued toggle was already saved by the preceding edit', async () => {
        vi.stubGlobal('jsyaml', yaml);
        const { queueRuleWrite } = await import('../rule-library/write-queue.js');
        document.body.replaceChildren();
        let content = '__when__: {profile: [a, b]}\nrules: []\n';
        let release;
        let blocker;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 0 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) return content;
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            const card = list.querySelector('[data-config-name="a.yaml"]');
            card.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            blocker = queueRuleWrite(() => new Promise((resolve) => { release = () => {
                content = '__when__: {profile: [b]}\nrules: []\n'; resolve();
            }; }));
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            const first = document.querySelector('input[data-filename="mine.prism.yaml"]');
            vi.mocked(invoke).mockClear();
            first.checked = false;
            first.dispatchEvent(new Event('change'));
            document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
            card.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const reopened = document.querySelector('input[data-filename="mine.prism.yaml"]');
            expect(reopened).not.toBe(first);
            expect(reopened.checked).toBe(true);
            release(); await blocker; await queueRuleWrite(async () => {});
            await vi.waitFor(() => expect(reopened.checked).toBe(false));
            expect(vi.mocked(invoke).mock.calls.some(([command]) => command === COMMANDS.RULE_UPDATE || command === COMMANDS.PRISM.REBUILD)).toBe(false);
        } finally { release?.(); await blocker; await queueRuleWrite(async () => {}); ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each(['write', 'preflight', 'pending-preflight'])('refreshes or invalidates a reopened binding row after an older menu failure: %s', async (failure) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        const { queueRuleWrite } = await import('../rule-library/write-queue.js');
        let release;
        const blocker = queueRuleWrite(() => new Promise((resolve) => { release = resolve; }));
        let content = '__when__: {profile: [a, b, c]}\nrules: []\n';
        let reads = 0;
        let finishRead;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 0 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) {
                if (++reads === 2 && failure === 'pending-preflight') return new Promise((resolve) => { finishRead = resolve; });
                return content;
            }
            if (command === COMMANDS.RULE_UPDATE) throw new Error('Disk is full');
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const first = document.querySelector('input[data-filename="mine.prism.yaml"]');
            first.checked = false; first.dispatchEvent(new Event('change'));
            list.querySelector('[data-config-name="b.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            if (failure === 'pending-preflight') await vi.waitFor(() => expect(finishRead).toBeTypeOf('function'));
            else await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const reopened = document.querySelector('input[data-filename="mine.prism.yaml"]');
            if (failure !== 'pending-preflight') expect(reopened.checked).toBe(true);
            content = failure !== 'write' ? '__when__: [invalid]\nrules: []\n'
                : '__when__: {profile: [a, c]}\nrules: []\n';
            release(); await blocker;
            if (failure !== 'write') {
                await vi.waitFor(() => expect(reopened.disabled).toBe(true));
                const retry = document.querySelector('button[aria-label*="mine.prism"]');
                await vi.waitFor(() => expect(retry.classList.contains('hidden')).toBe(false));
                expect(retry.disabled).toBe(false);
                content = '__when__: {profile: [a, c]}\nrules: []\n';
                retry.click();
                await vi.waitFor(() => expect(reopened.disabled).toBe(false));
            }
            await vi.waitFor(() => expect(reopened.checked).toBe(false));
            finishRead?.('__when__: {profile: [a, b, c]}\nrules: []\n');
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(reopened.checked).toBe(false);
        } finally { release?.(); finishRead?.('rules: []\n'); await blocker; await queueRuleWrite(async () => {}); ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it('rereads the current row after rebuilding so a later external binding wins', async () => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        let content = '__when__: {profile: [a, b]}\nrules: []\n';
        let finishRebuild;
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 0 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) return content;
            if (command === COMMANDS.RULE_UPDATE) { content = args.content; return content; }
            if (command === COMMANDS.PRISM.REBUILD) return new Promise((resolve) => { finishRebuild = resolve; });
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            checkbox.checked = false;
            checkbox.dispatchEvent(new Event('change'));
            await vi.waitFor(() => expect(finishRebuild).toBeTypeOf('function'));
            expect(checkbox.disabled).toBe(true);
            content = '__when__: {profile: [a, b]}\nrules: []\n';
            finishRebuild({ hot_reload_success: false });
            await vi.waitFor(() => expect(checkbox.disabled).toBe(false));
            expect(checkbox.checked).toBe(true);
        } finally { finishRebuild?.({ hot_reload_success: false }); ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each(['read', 'parse'])('requires Retry after binding preflight cannot confirm the file: %s', async (failure) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        let reads = 0;
        let writes = 0;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) {
                if (++reads === 2) {
                    if (failure === 'read') throw new Error('Preflight unreadable');
                    return '__when__: [invalid]\nrules: []\n';
                }
                return `__when__: {profile: [${reads > 2 ? 'b' : 'a, b'}]}\nrules: []\n`;
            }
            if (command === COMMANDS.RULE_UPDATE) writes++;
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            checkbox.checked = false;
            checkbox.dispatchEvent(new Event('change'));
            const retry = document.querySelector('button[aria-label*="mine.prism"]');
            await vi.waitFor(() => expect(retry.classList.contains('hidden')).toBe(false));
            expect(checkbox.disabled).toBe(true);
            expect(writes).toBe(0);
            retry.click();
            await vi.waitFor(() => expect(checkbox.disabled).toBe(false));
            expect(checkbox.checked).toBe(false);
        } finally { ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each([false, true])('uses the fresh binding and only writes a real change (alreadySaved=%s)', async (alreadySaved) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        let reads = 0;
        let writes = 0;
        let rebuilds = 0;
        let writeArgs;
        const latest = `__when__: {profile: [${alreadySaved ? 'b' : 'a, b'}]}\nrules: []\n`;
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_READ) return ++reads === 1 ? '__when__: {profile: [a]}\nrules: []\n' : latest;
            if (command === COMMANDS.RULE_UPDATE) { writes++; writeArgs = args; throw new Error('Disk is full'); }
            if (command === COMMANDS.PRISM.REBUILD) { rebuilds++; return null; }
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            checkbox.checked = false;
            checkbox.dispatchEvent(new Event('change'));
            await vi.waitFor(() => expect(checkbox.disabled).toBe(false));
            expect(writes).toBe(alreadySaved ? 0 : 1);
            if (!alreadySaved) {
                expect(writeArgs.expectedContent).toBe(latest);
                expect(yaml.load(writeArgs.content).__when__.profile).toEqual(['b']);
            }
            expect(rebuilds).toBe(0);
            expect(checkbox.checked).toBe(!alreadySaved);
        } finally { ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each([['rules: []\n', false], ['__when__: {profile: [b]}\nrules: []\n', true], ['__when__: {profile: [a, b]}\nrules: []\n', false]])('keeps bindings when their target disappears before the queued write: %s', async (content, target) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        const { queueRuleWrite } = await import('../rule-library/write-queue.js');
        let release;
        const blocker = queueRuleWrite(() => new Promise((resolve) => { release = resolve; }));
        let profiles = [{ name: 'a.yaml' }, { name: 'b.yaml' }];
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return profiles;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 0 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) return content;
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div'); document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            checkbox.checked = target; checkbox.dispatchEvent(new Event('change'));
            profiles = [{ name: 'b.yaml' }];
            vi.mocked(invoke).mockClear();
            release(); await blocker; await queueRuleWrite(async () => {});
            expect(vi.mocked(invoke).mock.calls.some(([command]) => command === COMMANDS.RULE_UPDATE)).toBe(false);
        } finally { release?.(); await blocker; await queueRuleWrite(async () => {}); ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it('enumerates current profiles only when a global rule is unchecked', async () => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.replaceChildren();
        let profiles = [{ name: 'a.yaml' }, { name: 'b.yaml' }];
        let saved;
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.LIST_CONFIGS) return profiles;
            if (command === COMMANDS.RULE_READ) return saved ?? 'rules: []\n';
            if (command === COMMANDS.RULE_UPDATE) { saved = args.content; return null; }
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            profiles = [...profiles, { name: 'c.yaml' }];
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            checkbox.checked = false;
            checkbox.dispatchEvent(new Event('change'));
            await vi.waitFor(() => expect(saved).toBeTypeOf('string'));
            expect(yaml.load(saved).__when__.profile).toEqual(['b', 'c']);
            await vi.waitFor(() => expect(checkbox.disabled).toBe(false));
            expect(checkbox.checked).toBe(false);
        } finally { ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it('lets only the latest controller mount its pending subscription menu', async () => {
        document.body.replaceChildren();
        let releaseOlder;
        let lists = 0;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return ++lists === 1 ? new Promise((resolve) => { releaseOlder = resolve; }) : [];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const firstList = document.createElement('div'); const secondList = document.createElement('div');
        document.body.append(firstList, secondList);
        const first = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: firstList });
        const second = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: secondList });
        try {
            await first.renderConfigs(true); await second.renderConfigs(true);
            firstList.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(releaseOlder).toBeTypeOf('function'));
            secondList.querySelector('[data-config-name="b.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelectorAll('.ctx-menu-root')).toHaveLength(1));
            const current = document.querySelector('.ctx-menu-root');
            releaseOlder([]);
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(document.querySelectorAll('.ctx-menu-root')).toHaveLength(1);
            expect(document.querySelector('.ctx-menu-root')).toBe(current);
            first.destroy();
            expect(current.isConnected).toBe(true);
        } finally { releaseOlder?.([]); first.destroy(); second.destroy(); document.body.replaceChildren(); }
    });

    it.each(['pointer', 'keyboard'])('does not reopen menus after controller disposal: %s', async (input) => {
        document.body.replaceChildren();
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div'); document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        const card = list.querySelector('[data-config-name="a.yaml"]');
        ctl.destroy();
        vi.mocked(invoke).mockClear();
        card.focus();
        card.dispatchEvent(input === 'pointer' ? new MouseEvent('contextmenu', { bubbles: true, button: 2 })
            : new KeyboardEvent('keydown', { key: 'F10', shiftKey: true, bubbles: true, cancelable: true }));
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(document.querySelector('.ctx-menu-root')).toBeNull();
        expect(vi.mocked(invoke).mock.calls.some(([command]) => command === COMMANDS.RULE_LIST)).toBe(false);
        document.body.replaceChildren();
    });

    it.each([false, true])('only opens the pending keyboard menu if focus stayed with its replaced anchor (%s)', async (moved) => {
        document.body.replaceChildren();
        let release;
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return new Promise((resolve) => { release = resolve; });
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            const origin = list.querySelector('[data-config-name="a.yaml"]');
            origin.focus();
            origin.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            if (moved) list.querySelector('[data-config-name="b.yaml"]').focus();
            await ctl.renderConfigs(true);
            expect(origin.isConnected).toBe(false);
            release([]);
            await new Promise((resolve) => setTimeout(resolve, 0));
            await vi.waitFor(() => {
                if (!moved) expect(document.querySelector('.ctx-menu-root button')).not.toBeNull();
                else expect(document.activeElement).toBe(document.body);
            });
            if (moved) expect(document.querySelector('.ctx-menu-root')).toBeNull();
        } finally { release?.([]); ctl.destroy(); document.body.replaceChildren(); }
    });

    it.each([['escape', true, 0], ['edit', true, 0], ['extract', true, 0], ['escape', false, 0], ['escape', true, 2], ['edit', true, 2], ['extract', true, 2]])('restores keyboard focus after %s (replaced=%s, button=%s)', async (action, replaced, button) => {
        document.body.replaceChildren();
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            const card = list.querySelector('[data-config-name="a.yaml"]');
            const origin = replaced ? card : card.querySelector('button');
            origin.focus();
            origin.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button }));
            await vi.waitFor(() => expect(document.querySelector('.ctx-menu-root button')).not.toBeNull());
            if (replaced) await ctl.renderConfigs(true);
            const replacement = replaced ? list.querySelector('[data-config-name="a.yaml"]') : origin;
            if (replaced) expect(replacement).not.toBe(card);
            if (action === 'escape') document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
            else document.querySelectorAll('.ctx-menu-root button')[action === 'edit' ? 0 : 1].click();
            expect(document.activeElement).toBe(replacement);
            if (action === 'edit') {
                document.getElementById('edit-modal-cancel').click();
                await vi.waitFor(() => expect(document.getElementById('edit-modal-cancel')).toBeNull());
            }
        } finally { ctl.destroy(); document.body.replaceChildren(); }
    });

    it('opens retained-menu Edit with the latest subscription metadata', async () => {
        document.body.replaceChildren();
        let profiles = [{ name: 'a.yaml', auto_update_interval: 43200 }];
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return profiles;
            if (command === COMMANDS.RULE_LIST) return [];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('.ctx-menu-root button')).not.toBeNull());
            profiles = [{ name: 'a.yaml', auto_update_interval: 86400 }];
            await ctl.renderConfigs(true);
            document.querySelector('.ctx-menu-root button').click();
            expect(document.getElementById('edit-auto-update').dataset.value).toBe('86400');
            document.getElementById('edit-modal-cancel').click();
            await vi.waitFor(() => expect(document.getElementById('edit-modal-cancel')).toBeNull());
        } finally { ctl.destroy(); document.body.replaceChildren(); }
    });

    it.each(['dns', 'uncertain'])('keeps the saved binding and reports incomplete reload details: %s', async (outcome) => {
        vi.stubGlobal('jsyaml', yaml);
        document.body.innerHTML = '<div id="notif-container"></div>';
        const writeOrder = [];
        let savedBinding;
        let bindingContent = '__when__: {profile: [a, b]}\nrules: []\n';
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [{ filename: 'mine.prism.yaml', rule_count: 1 }];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (command === COMMANDS.RULE_READ) return bindingContent;
            if (command === COMMANDS.RULE_UPDATE) { bindingContent = args.content; savedBinding = yaml.load(args.content); writeOrder.push('save'); return args.content; }
            if (command === COMMANDS.PRISM.REBUILD) { writeOrder.push('rebuild'); return { hot_reload_success: outcome === 'dns', hot_reload_uncertain: outcome === 'uncertain' }; }
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        const restoreDns = vi.fn((event) => { if (event.restoreRuntime) event.waitFor(Promise.resolve(false)); });
        const stopRestoration = Bus.on(Events.CONFIG_UPDATED, restoreDns);
        try {
            await ctl.renderConfigs(true);
            list.querySelector('[data-config-name="a.yaml"]').dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 2 }));
            await vi.waitFor(() => expect(document.querySelector('input[data-filename="mine.prism.yaml"]')?.disabled).toBe(false));
            const checkbox = document.querySelector('input[data-filename="mine.prism.yaml"]');
            checkbox.checked = false;
            checkbox.dispatchEvent(new Event('change'));
            const text = translations[appStore.get('currentLang')];
            const expected = outcome === 'dns' ? text.rulesLoadedDnsRestoreFailed : text.connRuleActivationUnconfirmed;
            await vi.waitFor(() => expect(document.getElementById('notif-container').textContent).toContain(expected));
            expect(checkbox.checked).toBe(false);
            expect(savedBinding.__when__.profile).toEqual(['b']);
            expect(writeOrder).toEqual(['save', 'rebuild']);
            expect(restoreDns).toHaveBeenCalledWith(expect.objectContaining({ reloaded: outcome === 'dns', restoreRuntime: true }));
        } finally { stopRestoration(); ctl.destroy(); vi.unstubAllGlobals(); document.body.replaceChildren(); }
    });

    it.each([0, 2, 'ContextMenu', 'F10'])('focuses keyboard-opened rule menu actions and returns focus on Escape (request=%s)', async (request) => {
        const { initTablistKeys } = await import('../tablist-keys.js');
        const cleanupKeys = initTablistKeys();
        document.body.replaceChildren();
        vi.mocked(invoke).mockImplementation(async (command) => {
            if (command === COMMANDS.LIST_CONFIGS) return configs;
            if (command === COMMANDS.RULE_LIST) return [];
            if (command === COMMANDS.RULE_GROUP_LIST) return { groups: [] };
            if (String(command).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        try {
            await ctl.renderConfigs(true);
            const card = list.querySelector('[data-config-name="a.yaml"]');
            card.focus();
            if (typeof request === 'number') card.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: request }));
            else card.dispatchEvent(new KeyboardEvent('keydown', { key: request, shiftKey: request === 'F10', bubbles: true, cancelable: true }));
            await vi.waitFor(() => expect(document.querySelector('.ctx-menu-root button')).not.toBeNull());
            expect(document.activeElement).toBe(document.querySelector('.ctx-menu-root button'));
            expect(document.querySelectorAll('.ctx-menu-root button')).toHaveLength(2);
            document.activeElement.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
            expect(document.querySelector('.ctx-menu-root')).toBeNull();
            expect(document.activeElement).toBe(card);
            card.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, button: 0 }));
            await vi.waitFor(() => expect(document.querySelector('.ctx-menu-root button')).not.toBeNull());
            document.querySelector('.ctx-menu-root button').click();
            await vi.waitFor(() => expect(document.getElementById('edit-auto-update')).not.toBeNull());
            const interval = document.getElementById('edit-auto-update');
            const choices = interval.querySelectorAll('.choice-card');
            expect(choices[0].tabIndex).toBe(0);
            expect(choices[1].tabIndex).toBe(-1);
            choices[0].focus();
            choices[0].dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true, cancelable: true }));
            expect(interval.dataset.value).toBe('43200');
            expect(document.activeElement).toBe(choices[1]);
            expect(choices[1].getAttribute('aria-checked')).toBe('true');
            document.getElementById('edit-modal-close').click();
            await new Promise((resolve) => setTimeout(resolve, 350));
        } finally { cleanupKeys(); ctl.destroy(); document.body.replaceChildren(); }
    });
});

describe('subscription download gate', () => {
    it('spaces downloads past the backend limit and lets the first go at once', async () => {
        let now = 1_000_000;
        // The wall clock jumping ahead must not open a slot early.
        const spy = vi.spyOn(Date, 'now').mockImplementation(() => now + 3_600_000);
        /** @type {number[]} */
        const waits = [];
        const gate = createDownloadGate(5000, async (ms) => { waits.push(ms); now += ms; }, () => now);
        await gate();
        expect(waits).toEqual([]);
        now += 1000;
        // Two follow-ups queued together: each waits for its own slot.
        await Promise.all([gate(), gate()]);
        expect(waits).toEqual([4000, 5000]);
        now += 6000;
        await gate();
        expect(waits).toEqual([4000, 5000]);
        spy.mockRestore();
    });
});

describe('subscription update guards', () => {
    it('refuses a second update after a redraw, runs a queued link once, and clears busy', async () => {
        const subs = [{ name: 'b.yaml', url_display: 'https://x/sub' }];
        const saved = configs.splice(0, configs.length, ...subs);
        /** @type {Array<{ resolve: (v: any) => void, reject: (e: any) => void }>} */
        const pending = [];
        /** @type {any[]} */
        const downloads = [];
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd, /** @type {any} */ args) => {
            if (cmd === COMMANDS.DOWNLOAD_SUB) {
                downloads.push(args);
                return new Promise((resolve, reject) => { pending.push({ resolve, reject }); });
            }
            if (String(cmd).includes('list_configs')) return subs;
            if (String(cmd).includes('settings')) return { ...settings };
            return null;
        });
        const list = document.createElement('div');
        list.id = 'configs-list';
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        const updateBtn = () => /** @type {HTMLButtonElement} */ ([...list.querySelectorAll('[data-config-name="b.yaml"] .sub-action-btn')]
            .find((b) => b.querySelector('svg') && b.innerHTML.includes('animate-spin') === false && /update/i.test(b.getAttribute('aria-label') || '')) || list.querySelector('[data-config-name="b.yaml"] .sub-action-btn[aria-busy]'));
        await ctl.renderConfigs(true);
        updateBtn().click();
        await vi.waitFor(() => expect(downloads).toHaveLength(1));
        // A new link saved meanwhile waits for this download.
        _subUpdateStateForTests.followUp.set('b.yaml', 'UA/2');
        await ctl.renderConfigs(true);
        updateBtn().click();
        await new Promise((r) => setTimeout(r, 0));
        expect(downloads).toHaveLength(1);
        // The first download fails: the queued link is fetched once, still busy.
        pending[0].reject(new Error('timeout'));
        await vi.waitFor(() => expect(downloads).toHaveLength(2));
        expect(downloads[1]).toMatchObject({ name: 'b.yaml', userAgent: 'UA/2' });
        expect(_subUpdateStateForTests.updating.has('b.yaml')).toBe(true);
        pending[1].resolve({ name: 'b.yaml' });
        await vi.waitFor(() => expect(_subUpdateStateForTests.updating.has('b.yaml')).toBe(false));
        expect(_subUpdateStateForTests.followUp.size).toBe(0);
        expect(downloads).toHaveLength(2);
        configs.splice(0, configs.length, ...saved);
        ctl.destroy();
    });

    it('restarts the core for the updated current profile only once the network lock is free, and holds it meanwhile', async () => {
        const subs = [{ name: 'a.yaml', url_display: 'https://x/sub' }];
        const saved = configs.splice(0, configs.length, ...subs);
        let downloaded = false;
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.DOWNLOAD_SUB) { downloaded = true; return null; }
            if (String(cmd).includes('list_configs')) return subs;
            if (String(cmd).includes('settings')) return { ...settings };
            return null;
        });
        /** @type {boolean[]} */
        const lockDuringRestart = [];
        vi.mocked(restartCore).mockReset().mockImplementation(async () => { lockDuringRestart.push(appStore.get('isNetworkUpdating')); return /** @type {any} */ ({}); });
        const list = document.createElement('div');
        list.id = 'configs-list';
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        // A core update holds the lock while this download finishes.
        appStore.set('isNetworkUpdating', true);
        const btn = /** @type {HTMLButtonElement} */ ([...list.querySelectorAll('[data-config-name="a.yaml"] .sub-action-btn')]
            .find((b) => /update/i.test(b.getAttribute('aria-label') || '')));
        btn.click();
        await vi.waitFor(() => expect(downloaded).toBe(true));
        await new Promise((r) => setTimeout(r, 300));
        expect(restartCore).not.toHaveBeenCalled();
        appStore.set('isNetworkUpdating', false);
        await vi.waitFor(() => expect(restartCore).toHaveBeenCalledTimes(1), { timeout: 2000 });
        expect(lockDuringRestart).toEqual([true]);
        await vi.waitFor(() => expect(appStore.get('isNetworkUpdating')).toBe(false));
        configs.splice(0, configs.length, ...saved);
        ctl.destroy();
    });

    it('skips the restart when a switch to another profile finished while it waited for the lock', async () => {
        const subs = [{ name: 'a.yaml', url_display: 'https://x/sub' }];
        const saved = configs.splice(0, configs.length, ...subs);
        let downloaded = false;
        let lastConfig = 'a.yaml';
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.DOWNLOAD_SUB) { downloaded = true; return null; }
            if (String(cmd).includes('list_configs')) return subs;
            if (String(cmd).includes('settings')) return { ...settings, last_config: lastConfig };
            return null;
        });
        vi.mocked(restartCore).mockReset().mockResolvedValue(/** @type {any} */ ({}));
        const list = document.createElement('div');
        list.id = 'configs-list';
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        appStore.set('isNetworkUpdating', true);
        const btn = /** @type {HTMLButtonElement} */ ([...list.querySelectorAll('[data-config-name="a.yaml"] .sub-action-btn')]
            .find((b) => /update/i.test(b.getAttribute('aria-label') || '')));
        btn.click();
        await vi.waitFor(() => expect(downloaded).toBe(true));
        await new Promise((r) => setTimeout(r, 300));
        // The switch holding the lock moves to b.yaml, then lets go.
        lastConfig = 'b.yaml';
        appStore.set('isNetworkUpdating', false);
        await new Promise((r) => setTimeout(r, 500));
        expect(restartCore).not.toHaveBeenCalled();
        await vi.waitFor(() => expect(appStore.get('isNetworkUpdating')).toBe(false));
        configs.splice(0, configs.length, ...saved);
        ctl.destroy();
    });

    it('restarts the updated profile when a switch to it finished while it waited for the lock', async () => {
        const subs = [{ name: 'a.yaml', url_display: 'https://x/sub' }, { name: 'b.yaml', url_display: 'https://x/b' }];
        const saved = configs.splice(0, configs.length, ...subs);
        let downloaded = false;
        let lastConfig = 'a.yaml';
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.DOWNLOAD_SUB) { downloaded = true; return null; }
            if (String(cmd).includes('list_configs')) return subs;
            if (String(cmd).includes('settings')) return { ...settings, last_config: lastConfig };
            return null;
        });
        vi.mocked(restartCore).mockReset().mockResolvedValue(/** @type {any} */ ({}));
        const list = document.createElement('div');
        list.id = 'configs-list';
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        // A switch from a.yaml to b.yaml holds the lock; settings still name a.yaml.
        appStore.set('isNetworkUpdating', true);
        const btn = /** @type {HTMLButtonElement} */ ([...list.querySelectorAll('[data-config-name="b.yaml"] .sub-action-btn')]
            .find((b) => /update/i.test(b.getAttribute('aria-label') || '')));
        btn.click();
        await vi.waitFor(() => expect(downloaded).toBe(true));
        await new Promise((r) => setTimeout(r, 300));
        expect(restartCore).not.toHaveBeenCalled();
        lastConfig = 'b.yaml';
        appStore.set('isNetworkUpdating', false);
        await vi.waitFor(() => expect(restartCore).toHaveBeenCalledTimes(1), { timeout: 2000 });
        expect(vi.mocked(restartCore).mock.calls[0][0]).toBe('b.yaml');
        await vi.waitFor(() => expect(appStore.get('isNetworkUpdating')).toBe(false));
        configs.splice(0, configs.length, ...saved);
        ctl.destroy();
    });

    it('after updating all, restarts an updated profile a switch finished loading while it waited for the lock', async () => {
        const subs = [{ name: 'a.yaml', url_display: 'https://x/sub' }, { name: 'b.yaml', url_display: 'https://x/b' }];
        const saved = configs.splice(0, configs.length, ...subs);
        let batched = false;
        let lastConfig = 'a.yaml';
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.DOWNLOAD_SUB_BATCH) { batched = true; return [{ name: 'a.yaml', success: false, error: 'x' }, { name: 'b.yaml', success: true }]; }
            if (String(cmd).includes('list_configs')) return subs;
            if (String(cmd).includes('settings')) return { ...settings, last_config: lastConfig };
            return null;
        });
        vi.mocked(restartCore).mockReset().mockResolvedValue(/** @type {any} */ ({}));
        const list = document.createElement('div');
        list.id = 'configs-list';
        const allBtn = document.createElement('button');
        allBtn.innerHTML = '<svg></svg>';
        document.body.append(list, allBtn);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: allBtn, configsList: list });
        await ctl.renderConfigs(true);
        // A switch from a.yaml to b.yaml holds the lock; settings still name a.yaml.
        appStore.set('isNetworkUpdating', true);
        allBtn.click();
        await vi.waitFor(() => expect(batched).toBe(true));
        await new Promise((r) => setTimeout(r, 300));
        expect(restartCore).not.toHaveBeenCalled();
        lastConfig = 'b.yaml';
        appStore.set('isNetworkUpdating', false);
        await vi.waitFor(() => expect(restartCore).toHaveBeenCalledTimes(1), { timeout: 2000 });
        expect(vi.mocked(restartCore).mock.calls[0][0]).toBe('b.yaml');
        await vi.waitFor(() => expect(appStore.get('isNetworkUpdating')).toBe(false));
        configs.splice(0, configs.length, ...saved);
        ctl.destroy();
    });

    it('runs recovery for the profile the restart actually loaded', async () => {
        const subs = [{ name: 'a.yaml', url_display: 'https://x/sub' }];
        const saved = configs.splice(0, configs.length, ...subs);
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.DOWNLOAD_SUB) return null;
            if (String(cmd).includes('list_configs')) return subs;
            if (String(cmd).includes('settings')) return { ...settings, last_config: 'a.yaml' };
            return null;
        });
        // The fresh file fails to load: the core falls back to the minimal config.
        vi.mocked(restartCore).mockReset().mockResolvedValue(/** @type {any} */ ({ active_config: null }));
        vi.mocked(postRestartRecovery).mockReset().mockResolvedValue(/** @type {any} */ ({ failed: 0 }));
        const list = document.createElement('div');
        list.id = 'configs-list';
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        const btn = /** @type {HTMLButtonElement} */ ([...list.querySelectorAll('[data-config-name="a.yaml"] .sub-action-btn')]
            .find((b) => /update/i.test(b.getAttribute('aria-label') || '')));
        btn.click();
        await vi.waitFor(() => expect(postRestartRecovery).toHaveBeenCalledWith(''));
        await vi.waitFor(() => expect(appStore.get('isNetworkUpdating')).toBe(false));
        expect(appStore.get('noSubscription')).toBe(true);
        appStore.set('noSubscription', false);
        configs.splice(0, configs.length, ...saved);
        ctl.destroy();
    });

    it('lets a download still waiting for its slot take a link saved meanwhile, without a second download', async () => {
        const subs = [{ name: 'b.yaml', url_display: 'https://x/sub' }];
        const saved = configs.splice(0, configs.length, ...subs);
        /** @type {any[]} */
        const downloads = [];
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd, /** @type {any} */ args) => {
            if (cmd === COMMANDS.DOWNLOAD_SUB) { downloads.push(args); return { name: 'b.yaml' }; }
            if (String(cmd).includes('list_configs')) return subs;
            if (String(cmd).includes('settings')) return { ...settings };
            return null;
        });
        /** @type {() => void} */
        let openSlot = () => {};
        slotGate = new Promise((r) => { openSlot = r; });
        const list = document.createElement('div');
        list.id = 'configs-list';
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        const btn = /** @type {HTMLButtonElement} */ ([...list.querySelectorAll('[data-config-name="b.yaml"] .sub-action-btn')]
            .find((b) => /update/i.test(b.getAttribute('aria-label') || '')));
        btn.click();
        await new Promise((r) => setTimeout(r, 0));
        expect(_subUpdateStateForTests.updating.has('b.yaml')).toBe(true);
        // The edit panel saved a new link while the download waited for its slot.
        _subUpdateStateForTests.followUp.set('b.yaml', 'UA/3');
        openSlot();
        slotGate = null;
        await vi.waitFor(() => expect(_subUpdateStateForTests.updating.has('b.yaml')).toBe(false));
        expect(downloads).toHaveLength(1);
        expect(downloads[0]).toMatchObject({ name: 'b.yaml', userAgent: 'UA/3' });
        expect(_subUpdateStateForTests.followUp.size).toBe(0);
        configs.splice(0, configs.length, ...saved);
        ctl.destroy();
    });

    it('sends a user agent saved while the download waited for its slot', async () => {
        const subs = [{ name: 'b.yaml', url_display: 'https://x/sub', user_agent: 'UA/old' }];
        const saved = configs.splice(0, configs.length, ...subs);
        /** @type {any[]} */
        const downloads = [];
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd, /** @type {any} */ args) => {
            if (cmd === COMMANDS.DOWNLOAD_SUB) { downloads.push(args); return { name: 'b.yaml' }; }
            if (String(cmd).includes('list_configs')) return subs;
            if (String(cmd).includes('settings')) return { ...settings };
            return null;
        });
        /** @type {() => void} */
        let openSlot = () => {};
        slotGate = new Promise((r) => { openSlot = r; });
        const list = document.createElement('div');
        list.id = 'configs-list';
        document.body.appendChild(list);
        const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
        await ctl.renderConfigs(true);
        const btn = /** @type {HTMLButtonElement} */ ([...list.querySelectorAll('[data-config-name="b.yaml"] .sub-action-btn')]
            .find((b) => /update/i.test(b.getAttribute('aria-label') || '')));
        btn.click();
        await new Promise((r) => setTimeout(r, 0));
        expect(_subUpdateStateForTests.waitingUa.get('b.yaml')).toBe('UA/old');
        // The edit panel saved only a new user agent meanwhile.
        _subUpdateStateForTests.waitingUa.set('b.yaml', 'UA/new');
        openSlot();
        slotGate = null;
        await vi.waitFor(() => expect(_subUpdateStateForTests.updating.has('b.yaml')).toBe(false));
        expect(downloads).toHaveLength(1);
        expect(downloads[0]).toMatchObject({ name: 'b.yaml', userAgent: 'UA/new' });
        expect(_subUpdateStateForTests.waitingUa.size).toBe(0);
        configs.splice(0, configs.length, ...saved);
        ctl.destroy();
    });
});

describe('restart after a subscription update', () => {
    it('saves the profile the core fell back to, and nothing otherwise', async () => {
        vi.mocked(persistActiveConfig).mockClear();
        await keepFallbackProfile({ active_config: 'b.yaml' }, 'a.yaml');
        expect(persistActiveConfig).toHaveBeenCalledWith('b.yaml');

        vi.mocked(persistActiveConfig).mockClear();
        await keepFallbackProfile({ active_config: 'a' }, 'a.yaml');
        await keepFallbackProfile({ active_config: null }, 'a.yaml');
        await keepFallbackProfile({}, 'a.yaml');
        expect(persistActiveConfig).not.toHaveBeenCalled();
    });

    it('treats a.yml and a.yaml, or A.yaml and a.yaml, as two profiles', async () => {
        vi.mocked(persistActiveConfig).mockClear();
        expect(await keepFallbackProfile({ active_config: 'a.yml' }, 'a.yaml')).toBe(true);
        expect(persistActiveConfig).toHaveBeenCalledWith('a.yml');

        // The core reports the name it was given; Linux keeps both cases.
        vi.mocked(persistActiveConfig).mockClear();
        expect(await keepFallbackProfile({ active_config: 'A.yaml' }, 'a.yaml')).toBe(true);
        expect(persistActiveConfig).toHaveBeenCalledWith('A.yaml');

        // Without an extension the case still has to match.
        vi.mocked(persistActiveConfig).mockClear();
        expect(await keepFallbackProfile({ active_config: 'A.yaml' }, 'a')).toBe(true);
        expect(persistActiveConfig).toHaveBeenCalledWith('A.yaml');

        vi.mocked(persistActiveConfig).mockClear();
        expect(await keepFallbackProfile({ active_config: 'a.yaml' }, 'a.yaml')).toBe(false);
        expect(await keepFallbackProfile({ active_config: 'a.yaml' }, 'a')).toBe(false);
        expect(persistActiveConfig).not.toHaveBeenCalled();
    });

    it('marks the minimal config as no subscription and keeps the saved profile', async () => {
        vi.mocked(persistActiveConfig).mockClear();
        appStore.set('noSubscription', false);
        await keepFallbackProfile({ active_config: null }, 'a.yaml');
        expect(appStore.get('noSubscription')).toBe(true);
        expect(persistActiveConfig).not.toHaveBeenCalled();
        appStore.set('noSubscription', false);
    });

    it('does not warn of a broken profile when there was none to load', async () => {
        // The returned flag says whether the user was warned. config.yaml is
        // not in the list: the core had nothing to load, rejected nothing.
        vi.mocked(invoke).mockImplementation(async (/** @type {string} */ cmd) => (cmd === COMMANDS.LIST_CONFIGS ? [{ name: 'a.yaml' }] : null));
        appStore.set('noSubscription', false);
        expect(await keepFallbackProfile({ active_config: null }, 'config.yaml')).toBe(false);
        expect(appStore.get('noSubscription')).toBe(true);

        appStore.set('noSubscription', false);
        expect(await keepFallbackProfile({ active_config: null }, 'a.yaml')).toBe(true);
        appStore.set('noSubscription', false);
    });
});
