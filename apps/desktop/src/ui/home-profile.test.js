import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

vi.mock('./cache.js', () => ({
    getConfigsCached: vi.fn(async () => [
        { name: 'config.yaml', is_active: true, sub_info: `upload=0; download=${5 * 1073741824}; total=${50 * 1073741824}` },
        { name: 'work.yml' },
    ]),
    getSettingsCached: vi.fn(async () => ({ last_config: 'config.yaml' })),
    invalidateConfigsCache: vi.fn(),
}));
vi.mock('../i18n.js', () => ({ t: (/** @type {string} */ k) => k }));
vi.mock('./tray.js', () => ({ switchProfile: vi.fn(async () => {}) }));
vi.mock('./running-profile.js', () => ({ readRunningProfile: vi.fn(async () => 'config.yaml') }));
vi.mock('./network-change.js', () => ({ networkChangesBegun: vi.fn(() => 0) }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
const store = { noSubscription: false, isNetworkUpdating: false };
vi.mock('./state.js', () => ({ appStore: { get: (/** @type {string} */ k) => /** @type {any} */ (store)[k] } }));

const { initHomeProfile: mountHomeProfile, profileLabel } = await import('./home-profile.js');
const { getSettingsCached, getConfigsCached } = await import('./cache.js');
const { Bus, Events } = await import('./events.js');
const { readRunningProfile } = await import('./running-profile.js');
const { networkChangesBegun } = await import('./network-change.js');
const { showNotification } = await import('./notifications.js');

const flush = async () => { for (let i = 0; i < 8; i++) await Promise.resolve(); };

/** @type {Set<() => void>} */
const cleanups = new Set();
/** @param {Parameters<typeof mountHomeProfile>[0]} [options] */
function initHomeProfile(options) {
    const dispose = mountHomeProfile(options);
    const stop = () => {
        if (!cleanups.delete(stop)) return;
        dispose();
    };
    cleanups.add(stop);
    return stop;
}

describe('home profile menu', () => {
    beforeEach(() => {
        document.body.innerHTML = '<div id="home-profile"></div>';
        vi.mocked(showNotification).mockClear();
        vi.mocked(getConfigsCached).mockReset().mockImplementation(async () => [
            { name: 'config.yaml', is_active: true, sub_info: `upload=0; download=${5 * 1073741824}; total=${50 * 1073741824}` },
            { name: 'work.yml' },
        ]);
        vi.mocked(getSettingsCached).mockReset().mockResolvedValue({ last_config: 'config.yaml' });
    });
    afterEach(() => { for (const stop of cleanups) stop(); });

    it('drops the file extension', () => {
        expect(profileLabel('a.yaml')).toBe('a');
        expect(profileLabel('b.YML')).toBe('b');
        expect(profileLabel('c')).toBe('c');
    });

    it('opens the latest catalog when a background refresh supersedes the click read', async () => {
        const stop = initHomeProfile();
        await flush();
        let finishOld;
        let finishNew;
        vi.mocked(getConfigsCached)
            .mockReturnValueOnce(new Promise((resolve) => { finishOld = resolve; }))
            .mockReturnValueOnce(new Promise((resolve) => { finishNew = resolve; }));
        document.getElementById('home-profile-btn').click();
        Bus.emit(Events.CONFIG_UPDATED);
        try {
            finishOld([{ name: 'old.yaml' }]);
            await flush();
            expect(document.querySelector('[role="menu"]')).toBeNull();
            finishNew([{ name: 'new.yaml' }]);
            await flush();
            expect(document.querySelectorAll('[role="menuitemradio"]')).toHaveLength(1);
            expect(document.querySelector('[role="menuitemradio"]').textContent).toContain('new');
        } finally { finishOld?.([]); finishNew?.([]); stop(); }
    });

    it('shows the current profile and switches to another', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        expect(btn.textContent).toContain('config');
        btn.click();
        await flush();
        const items = document.querySelectorAll('[role="menuitemradio"]');
        expect(items).toHaveLength(2);
        expect(items[0].getAttribute('aria-checked')).toBe('true');
        // Usage under each name; none reported reads as such.
        expect(items[0].querySelector('.home-profile-usage')?.textContent).toBe('5 GB / 50 GB');
        expect(items[1].querySelector('.home-profile-usage')?.textContent).toBe('homeProfileNoUsage');
        expect(btn.getAttribute('aria-expanded')).toBe('true');
        /** @type {HTMLElement} */ (items[1]).click();
        await flush();
        expect(switchTo).toHaveBeenCalledWith('work.yml');
        expect(document.querySelector('[role="menu"]')).toBeNull();
        stop();
    });

    it('keeps the switching label when an older catalog refresh completes', async () => {
        let finishSwitch;
        const switchTo = vi.fn(() => new Promise((resolve) => { finishSwitch = resolve; }));
        const stop = initHomeProfile({ switchTo });
        await flush();
        const btn = document.getElementById('home-profile-btn');
        btn.click();
        await flush();
        let finishRead;
        vi.mocked(getConfigsCached).mockReturnValueOnce(new Promise((resolve) => { finishRead = resolve; }));
        Bus.emit(Events.CONFIG_UPDATED);
        document.querySelectorAll('[role="menuitemradio"]')[1].click();
        try {
            await vi.waitFor(() => expect(switchTo).toHaveBeenCalledWith('work.yml'));
            finishRead([{ name: 'config.yaml', is_active: true }, { name: 'work.yml' }]);
            await flush();
            expect(btn.textContent).toContain('switching');
            finishSwitch();
            await vi.waitFor(() => expect(btn.textContent).not.toContain('switching'));
        } finally { finishRead?.([]); finishSwitch?.(); stop(); }
    });

    it('switches to the active profile again only while the minimal config runs instead', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        const pickActive = async () => {
            btn.click();
            await flush();
            /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[0]).click();
            await flush();
        };
        await pickActive();
        expect(switchTo).not.toHaveBeenCalled();
        store.noSubscription = true;
        try {
            await pickActive();
            expect(switchTo).toHaveBeenCalledWith('config.yaml');
        } finally {
            store.noSubscription = false;
            stop();
        }
    });

    it('does not dispatch a profile switch when the running identity cannot be read', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        document.getElementById('home-profile-btn')?.click();
        await flush();
        vi.mocked(readRunningProfile).mockResolvedValueOnce(null);
        /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[0]).click();
        await flush();
        expect(switchTo).not.toHaveBeenCalled();
        expect(showNotification).toHaveBeenCalledWith('failedToConnect', 'warning');
        stop();
    });

    it('closes on Escape without switching', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        expect(document.querySelector('[role="menu"]')).not.toBeNull();
        expect(btn.getAttribute('aria-expanded')).toBe('true');
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        expect(document.querySelector('[role="menu"]')).toBeNull();
        expect(switchTo).not.toHaveBeenCalled();
        stop();
    });

    it('can open again before a cancelled settings read finishes', async () => {
        const stop = initHomeProfile();
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        /** @type {(settings: any) => void} */
        let release = () => {};
        vi.mocked(getSettingsCached).mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }));
        btn.click();
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        btn.click();
        await flush();
        expect(btn.getAttribute('aria-expanded')).toBe('true');
        release({ last_config: 'obsolete.yaml' });
        await flush();
        expect(btn.textContent).toContain('config');
        expect(btn.getAttribute('aria-expanded')).toBe('true');
        stop();
    });

    it('a second click cancels a menu still waiting for settings', async () => {
        const stop = initHomeProfile();
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        /** @type {(settings: any) => void} */
        let release = () => {};
        vi.mocked(getSettingsCached).mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }));
        btn.click();
        btn.click();
        release({ last_config: 'config.yaml' });
        await flush();
        expect(document.querySelector('[role="menu"]')).toBeNull();
        btn.click();
        await flush();
        expect(btn.getAttribute('aria-expanded')).toBe('true');
        stop();
    });

    it('does not let the finalizer of an Escape-cancelled open cancel the next open', async () => {
        const stop = initHomeProfile();
        await flush();
        let first;
        let second;
        vi.mocked(getConfigsCached).mockImplementationOnce(() => new Promise((resolve) => { first = resolve; }))
            .mockImplementationOnce(() => new Promise((resolve) => { second = resolve; }));
        const btn = document.getElementById('home-profile-btn');
        btn.click();
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        btn.click();
        try {
            await flush();
            expect(document.querySelector('[role="menu"]')).toBeNull();
            first([{ name: 'old.yaml' }]);
            await flush();
            expect(document.querySelector('[role="menu"]')).toBeNull();
            second([{ name: 'new.yaml' }]);
            await flush();
            expect(document.querySelector('[role="menuitemradio"]')?.textContent).toContain('new');
            expect(document.querySelector('[role="menu"]')?.textContent).not.toContain('old');
        } finally { first?.([]); second?.([]); stop(); }
    });

    it('does not label an unconfirmed profile when the post-switch read fails', async () => {
        const stop = initHomeProfile({ switchTo: async () => {} });
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        vi.mocked(getSettingsCached).mockRejectedValueOnce(new Error('settings unavailable'));
        /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[1]).click();
        await flush();
        expect(btn.textContent).toContain('homeProfile');
        expect(btn.textContent).not.toContain('work');
        stop();
    });

    it('closes stale checked menu items when a refresh cannot read the current profile', async () => {
        const stop = initHomeProfile();
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        expect(document.querySelector('[role="menu"]')).not.toBeNull();
        vi.mocked(getSettingsCached).mockRejectedValueOnce(new Error('settings unavailable'));
        Bus.emit(Events.CONFIG_UPDATED);
        await flush();
        expect(document.querySelector('[role="menu"]')).toBeNull();
        expect(document.activeElement).toBe(btn);
        expect(btn.textContent).toContain('homeProfile');
        stop();
    });

    it('closes an open menu when its profile choices change without changing the current profile', async () => {
        const stop = initHomeProfile();
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        vi.mocked(getConfigsCached).mockResolvedValueOnce([{ name: 'config.yaml', is_active: true }, { name: 'new.yaml' }]);
        Bus.emit(Events.CONFIG_UPDATED);
        await flush();
        expect(document.querySelector('[role="menu"]')).toBeNull();
        expect(document.activeElement).toBe(btn);
        expect(btn.textContent).toContain('config');
        stop();
    });

    it('keeps an open menu through a scheduled usage update and re-reads once it closes', async () => {
        const stop = initHomeProfile();
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        const menu = document.querySelector('[role="menu"]');
        expect(menu).not.toBeNull();
        const reads = vi.mocked(getConfigsCached).mock.calls.length;
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'config.yaml' });
        await flush();
        // Only figures changed: the menu under the user's hand stays.
        expect(document.querySelector('[role="menu"]')).toBe(menu);
        expect(vi.mocked(getConfigsCached).mock.calls.length).toBe(reads);

        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        await flush();
        expect(document.querySelector('[role="menu"]')).toBeNull();
        expect(vi.mocked(getConfigsCached).mock.calls.length).toBe(reads + 1);
        stop();
    });

    it('keeps an open menu when the reload after a scheduled update changes only usage', async () => {
        const stop = initHomeProfile();
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        const menu = document.querySelector('[role="menu"]');
        expect(menu).not.toBeNull();
        const used = `upload=0; download=${6 * 1073741824}; total=${50 * 1073741824}`;
        vi.mocked(getConfigsCached).mockImplementation(async () => [
            { name: 'config.yaml', is_active: true, sub_info: used },
            { name: 'work.yml' },
        ]);
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'config.yaml' });
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        await flush();
        expect(document.querySelector('[role="menu"]')).toBe(menu);

        const reads = vi.mocked(getConfigsCached).mock.calls.length;
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        await flush();
        expect(vi.mocked(getConfigsCached).mock.calls.length).toBe(reads + 1);
        btn.click();
        await flush();
        expect(document.querySelector('.home-profile-usage')?.textContent).toBe('6 GB / 50 GB');
        stop();
    });

    it('re-reads at once on a scheduled usage update while the menu is closed', async () => {
        const stop = initHomeProfile();
        await flush();
        const reads = vi.mocked(getConfigsCached).mock.calls.length;
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'config.yaml' });
        await flush();
        expect(vi.mocked(getConfigsCached).mock.calls.length).toBe(reads + 1);
        stop();
    });

    it('does not open a pending menu after its page is hidden', async () => {
        document.body.innerHTML = '<section data-page="home"><div id="home-profile"></div></section>';
        const stop = initHomeProfile();
        await flush();
        let finish;
        vi.mocked(getConfigsCached).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
        const btn = document.getElementById('home-profile-btn');
        btn.click();
        await flush();
        document.querySelector('[data-page="home"]').classList.add('hidden');
        finish([{ name: 'config.yaml', is_active: true }]);
        await flush();
        expect(document.querySelector('[role="menu"]')).toBeNull();
        document.querySelector('[data-page="home"]').classList.remove('hidden');
        expect(btn.getAttribute('aria-expanded')).toBe('false');
        stop();
    });

    it('opens the completed newer catalog instead of an old pending catalog', async () => {
        const stop = initHomeProfile();
        await flush();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        /** @type {(value: any[]) => void} */
        let finishOld = () => {};
        /** @type {Promise<any[]>} */
        const oldCatalog = new Promise((resolve) => { finishOld = resolve; });
        vi.mocked(getSettingsCached).mockResolvedValueOnce({ last_config: 'config.yaml' });
        vi.mocked(getConfigsCached).mockReturnValueOnce(oldCatalog);
        btn.click();
        await flush();
        vi.mocked(getSettingsCached).mockResolvedValueOnce({ last_config: 'work.yml' });
        vi.mocked(getConfigsCached).mockResolvedValueOnce([{ name: 'work.yml', is_active: true }, { name: 'new.yaml' }]);
        Bus.emit(Events.CONFIG_UPDATED);
        await flush();
        expect(btn.textContent).toContain('work');
        const items = [...document.querySelectorAll('[role="menuitemradio"]')];
        expect(items).toHaveLength(2);
        expect(items.map((item) => item.querySelector('.proxy-sort-title').textContent)).toEqual(['work', 'new']);
        expect(items[0].getAttribute('aria-checked')).toBe('true');
        finishOld([{ name: 'removed.yaml' }]);
        await flush();
        expect(btn.textContent).toContain('work');
        stop();
    });

    it('returns focus to a visible control when the last profile disappears', async () => {
        document.body.innerHTML = '<div id="home-profile"></div><button id="home-conn-link">Connections</button>';
        const stop = initHomeProfile();
        await flush();
        document.getElementById('home-profile-btn')?.click();
        await flush();
        expect(document.querySelector('[role="menu"]')?.contains(document.activeElement)).toBe(true);
        vi.mocked(getConfigsCached).mockResolvedValueOnce([]);
        Bus.emit(Events.CONFIG_UPDATED);
        await flush();
        expect(document.querySelector('[role="menu"]')).toBeNull();
        expect(document.getElementById('home-profile')?.classList.contains('hidden')).toBe(true);
        expect(document.activeElement).toBe(document.getElementById('home-conn-link'));
        stop();
    });

    it('keeps the menu closed after a catalog failure and retries the full refresh on the next click', async () => {
        const stop = initHomeProfile();
        await flush();
        const button = /** @type {HTMLButtonElement} */ (document.getElementById('home-profile-btn'));
        vi.mocked(getConfigsCached).mockClear();
        vi.mocked(getConfigsCached).mockRejectedValueOnce(new Error('catalog unavailable'));
        button.click();
        await flush();
        expect(getConfigsCached).toHaveBeenCalledTimes(1);
        expect(document.querySelector('[role="menu"]')).toBeNull();
        vi.mocked(getConfigsCached).mockResolvedValueOnce([{ name: 'new-catalog.yaml' }]);
        button.click();
        await flush();
        expect(getConfigsCached).toHaveBeenCalledTimes(2);
        expect(document.querySelector('[role="menuitemradio"]')?.textContent).toContain('new-catalog');
        stop();
    });

    it('uses the live running profile when a menu checkmark is stale', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        /** @type {HTMLElement} */ (document.getElementById('home-profile-btn')).click();
        await flush();
        vi.mocked(readRunningProfile).mockResolvedValueOnce('work.yml');
        /** @type {HTMLElement} */ (document.querySelector('[role="menuitemradio"][aria-checked="true"]')).click();
        await flush();
        expect(switchTo).toHaveBeenCalledWith('config.yaml');
        stop();
    });

    it('does not queue a profile click made during an existing network change', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        /** @type {HTMLElement} */ (document.getElementById('home-profile-btn')).click();
        await flush();
        store.isNetworkUpdating = true;
        try {
            /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[1]).click();
            store.isNetworkUpdating = false;
            await flush();
            expect(switchTo).not.toHaveBeenCalled();
            expect(showNotification).toHaveBeenCalledWith('updNetworkBusy', 'warning');
        } finally {
            store.isNetworkUpdating = false;
            stop();
        }
    });

    it('does not switch a profile deleted while the runtime read waits', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        const btn = /** @type {HTMLElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        /** @type {(value: string) => void} */
        let finishRead = () => {};
        vi.mocked(readRunningProfile).mockReturnValueOnce(new Promise((resolve) => { finishRead = resolve; }));
        /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[1]).click();
        vi.mocked(getConfigsCached).mockResolvedValueOnce([{ name: 'config.yaml', is_active: true }]);
        finishRead('config.yaml');
        await flush();
        expect(switchTo).not.toHaveBeenCalled();
        stop();
    });

    it('reports a failed catalog revalidation and allows another selection attempt', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        const btn = /** @type {HTMLElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        vi.mocked(getConfigsCached).mockRejectedValueOnce(new Error('catalog unavailable'));
        /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[1]).click();
        await flush();
        expect(switchTo).not.toHaveBeenCalled();
        expect(showNotification).toHaveBeenCalledWith('failedToConnect', 'warning');
        btn.click();
        await flush();
        /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[1]).click();
        await flush();
        expect(switchTo).toHaveBeenCalledWith('work.yml');
        stop();
    });

    it.each([false, true])('does not apply an older profile selection after a newer click (another menu=%s)', async (anotherMenu) => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        if (anotherMenu) {
            const second = document.createElement('div');
            second.id = 'second-profile';
            document.body.append(second);
            initHomeProfile({ switchTo, hostId: 'second-profile', btnId: 'second-profile-btn' });
        }
        await flush();
        const btn = /** @type {HTMLElement} */ (document.getElementById('home-profile-btn'));
        btn.click();
        await flush();
        /** @type {(value: string) => void} */
        let oldRead = () => {};
        vi.mocked(readRunningProfile).mockReturnValueOnce(new Promise((resolve) => { oldRead = resolve; }));
        /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[1]).click();
        (anotherMenu ? document.getElementById('second-profile-btn') : btn)?.click();
        await flush();
        /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[0]).click();
        await flush();
        oldRead('config.yaml');
        await flush();
        expect(switchTo).not.toHaveBeenCalled();
        stop();
    });

    it('dismisses the menu when another field receives focus and leaves its arrow keys alone', async () => {
        const input = document.createElement('input');
        document.body.append(input);
        const stop = initHomeProfile();
        await flush();
        /** @type {HTMLElement} */ (document.getElementById('home-profile-btn')).click();
        await flush();
        input.focus();
        expect(document.querySelector('[role="menu"]')).toBeNull();
        const event = new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true });
        input.dispatchEvent(event);
        expect(event.defaultPrevented).toBe(false);
        expect(document.activeElement).toBe(input);
        stop();
    });

    it('does not dispatch a home selection after a newer tray network change', async () => {
        const switchTo = vi.fn(async () => {});
        const stop = initHomeProfile({ switchTo });
        await flush();
        /** @type {HTMLElement} */ (document.getElementById('home-profile-btn')).click();
        await flush();
        /** @type {(value: string) => void} */
        let finish = () => {};
        vi.mocked(readRunningProfile).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
        /** @type {HTMLElement} */ (document.querySelectorAll('[role="menuitemradio"]')[1]).click();
        vi.mocked(networkChangesBegun).mockReturnValue(1);
        finish('config.yaml');
        await flush();
        expect(switchTo).not.toHaveBeenCalled();
        vi.mocked(networkChangesBegun).mockReturnValue(0);
        stop();
    });
});
