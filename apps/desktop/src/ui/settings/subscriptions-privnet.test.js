// #284: per-subscription "allow local network addresses" switch in the edit panel.
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

/** @type {Array<Record<string, unknown>>} */
let configs = [];
const settings = { last_config: 'home.yaml', config_order: [], custom_args: [] };

vi.mock('../../api.js', () => ({
    invoke: vi.fn(async (/** @type {string} */ cmd) => {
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
    withPageBusy: (/** @type {() => unknown} */ fn) => fn(),
    restartedProfile: (/** @type {any} */ r, /** @type {string} */ requested) => (r && 'active_config' in r ? r.active_config ?? '' : requested),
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
import { invoke } from '../../api.js';
import { appStore } from '../state.js';
import { translations } from '../../i18n.js';
import { initSubscriptionSettings } from './subscriptions.js';

const LANGS = ['en', 'zh', 'ja', 'ko', 'ru', 'es', 'fa', 'tk', 'my', 'ar', 'ur', 'sw', 'tr', 'vi'];

/** Render one subscription card and open its edit panel. */
async function openEdit(/** @type {Record<string, unknown>} */ info) {
    configs = [info];
    const list = document.createElement('div');
    document.body.appendChild(list);
    const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
    await ctl.renderConfigs(true);
    const editBtn = /** @type {HTMLButtonElement} */ (list.querySelector('.sub-action-btn'));
    editBtn.click();
    const modal = await vi.waitFor(() => {
        const el = document.getElementById('edit-subscription-modal');
        if (!el) throw new Error('edit panel not open');
        return el;
    });
    const toggle = /** @type {HTMLInputElement} */ (modal.querySelector('#edit-private-network'));
    return { ctl, modal, toggle };
}

const privateNetworkCalls = () => vi.mocked(invoke).mock.calls.filter(([cmd]) => cmd === COMMANDS.UPDATE_SUBSCRIPTION_PRIVATE_NETWORK);

describe('edit subscription: allow local network addresses (#284)', () => {
    beforeEach(() => {
        document.body.replaceChildren();
        vi.mocked(invoke).mockClear();
        appStore.set('currentLang', 'zh');
    });
    afterEach(() => {
        document.body.replaceChildren();
        appStore.set('currentLang', 'en');
    });

    it('has a backend command name', () => {
        expect(COMMANDS.UPDATE_SUBSCRIPTION_PRIVATE_NETWORK).toBe('update_subscription_private_network');
    });

    it('shows the stored request policy and saves only a changed policy', async () => {
        const { ctl, modal } = await openEdit({ name: 'home.yaml', fetch_as: 'clashOnly', url_display: 'https://sub.example.com/***' });
        try {
            const select = /** @type {HTMLSelectElement} */ (modal.querySelector('#edit-fetch-as'));
            expect(select.value).toBe('clashOnly');
            expect(select.options[2].textContent).toContain('两次请求');
            select.value = 'clashAndSingBox';
            document.getElementById('edit-modal-save')?.click();
            await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('update_subscription_fetch_as', { name: 'home.yaml', mode: 'clashAndSingBox' }));
            expect(privateNetworkCalls()).toHaveLength(0);
        } finally { ctl.destroy(); }
    });

    it('shows the switch with its label and hint, off by default', async () => {
        const { ctl, modal, toggle } = await openEdit({ name: 'home.yaml', url_display: 'https://sub.example.com/***' });
        try {
            expect(toggle).not.toBeNull();
            expect(toggle.checked).toBe(false);
            expect(toggle.closest('.ios-switch')).not.toBeNull();
            const label = modal.querySelector('#edit-private-network-label');
            const hint = modal.querySelector('#edit-private-network-hint');
            expect(label?.textContent).toBe('允许本地网络地址');
            expect(hint?.textContent).toBe('如果此订阅总是更新失败，可以尝试打开。');
            expect(toggle.getAttribute('aria-labelledby')).toBe('edit-private-network-label');
            expect(toggle.getAttribute('aria-describedby')).toBe('edit-private-network-hint edit-private-network-warning');
            // The risk note shows only while the switch is on.
            const warning = /** @type {HTMLElement} */ (modal.querySelector('#edit-private-network-warning'));
            expect(warning.hidden).toBe(true);
            expect(warning.textContent).toContain('仅对信任的订阅打开');
            toggle.click();
            expect(warning.hidden).toBe(false);
            toggle.click();
            expect(warning.hidden).toBe(true);
            // It sits in the field list, after the auto-update choice.
            const fields = /** @type {HTMLElement} */ (modal.querySelector('.space-y-4'));
            expect(fields.lastElementChild?.classList.contains('edit-switch-row')).toBe(true);
        } finally { ctl.destroy(); }
    });

    it('a removed panel cannot focus a new input with the same id', async () => {
        vi.useFakeTimers();
        try {
            const { ctl, modal } = await openEdit({ name: 'home.yaml', url_display: 'https://sub.example.com/***' });
            ctl.destroy();
            modal.remove();
            const replacement = document.createElement('input');
            replacement.id = 'edit-name';
            document.body.appendChild(replacement);
            const focus = vi.spyOn(replacement, 'focus');
            await vi.advanceTimersByTimeAsync(101);
            expect(focus).not.toHaveBeenCalled();
        } finally {
            vi.useRealTimers();
        }
    });

    it('turning it on saves the opt-in for this subscription', async () => {
        const { ctl, toggle } = await openEdit({ name: 'home.yaml', url_display: 'https://sub.example.com/***' });
        try {
            toggle.click();
            expect(toggle.checked).toBe(true);
            document.getElementById('edit-modal-save')?.click();
            await vi.waitFor(() => expect(privateNetworkCalls()).toHaveLength(1));
            expect(privateNetworkCalls()[0][1]).toEqual({ name: 'home.yaml', allow: true });
        } finally { ctl.destroy(); }
    });

    it('reflects a saved opt-in and can turn it off', async () => {
        const { ctl, toggle } = await openEdit({ name: 'home.yaml', url_display: 'https://sub.example.com/***', allow_private_network: true });
        try {
            expect(toggle.checked).toBe(true);
            toggle.click();
            document.getElementById('edit-modal-save')?.click();
            await vi.waitFor(() => expect(privateNetworkCalls()).toHaveLength(1));
            expect(privateNetworkCalls()[0][1]).toEqual({ name: 'home.yaml', allow: false });
        } finally { ctl.destroy(); }
    });

    it('does not write the setting when it was left unchanged', async () => {
        const { ctl } = await openEdit({ name: 'home.yaml', url_display: 'https://sub.example.com/***', allow_private_network: true });
        try {
            document.getElementById('edit-modal-save')?.click();
            await vi.waitFor(() => expect(document.getElementById('edit-subscription-modal')?.classList.contains('opacity-0')).toBe(true));
            expect(privateNetworkCalls()).toHaveLength(0);
            expect(vi.mocked(invoke).mock.calls.some(([cmd]) => cmd === 'update_subscription_fetch_as')).toBe(false);
        } finally { ctl.destroy(); }
    });

    it('has the label and hint in every language', () => {
        const all = /** @type {Record<string, Record<string, unknown>>} */ (translations);
        for (const lang of LANGS) {
            for (const key of ['editAllowPrivateNetwork', 'editAllowPrivateNetworkHint', 'subscriptionFetchAs', 'subscriptionFetchAuto', 'subscriptionFetchClashOnly', 'subscriptionFetchBoth']) {
                const value = all[lang]?.[key];
                expect(typeof value === 'string' && value.trim().length > 0, `${lang}.${key}`).toBe(true);
            }
            // Translated, not copied from English.
            if (lang !== 'en') expect(all[lang].editAllowPrivateNetwork).not.toBe(all.en.editAllowPrivateNetwork);
        }
    });
});
