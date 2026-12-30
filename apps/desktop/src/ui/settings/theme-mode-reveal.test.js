import { describe, it, expect, beforeEach, vi } from 'vitest';

const { saveSetting } = vi.hoisted(() => ({ saveSetting: vi.fn(() => Promise.resolve()) }));
vi.mock('../settings-helpers.js', () => ({ saveSetting, saveSettings: vi.fn(() => Promise.resolve()) }));

/** @type {Array<() => void>} */
const queued = [];
const { skipThemeReveal } = vi.hoisted(() => ({ skipThemeReveal: vi.fn() }));
vi.mock('../theme-transition.js', () => ({
    skipThemeReveal,
    revealOrigin: () => ({ x: 0, y: 0 }),
    // Hold the update callback, as a View Transition does until its snapshot.
    revealThemeChange: (/** @type {() => void} */ update) => { queued.push(update); return Promise.resolve(); },
}));

/** @param {typeof import('./theme.js').initThemeSettings} init */
function mount(init) {
    const container = document.createElement('div');
    const buttons = ['light', 'dark', 'auto'].map((mode) => {
        const btn = document.createElement('button');
        btn.setAttribute('data-theme-mode', mode);
        container.appendChild(btn);
        return btn;
    });
    document.body.appendChild(container);
    const api = init({
        savedTheme: 'blue',
        savedThemeMode: 'light',
        savedOpacity: null,
        appMainContainer: null,
        appTitleIcon: null,
        themeCircles: /** @type {any} */ (document.querySelectorAll('[data-theme]')),
        customColorInput: null,
        opacitySlider: null,
        opacityValText: null,
        themeModeContainer: container,
        themeModeButtons: buttons,
        save: async () => {},
    });
    return { api, buttons };
}

describe('theme mode reveal', () => {
    beforeEach(() => {
        vi.resetModules();
        queued.length = 0;
        saveSetting.mockClear();
        skipThemeReveal.mockClear();
        localStorage.clear();
        document.documentElement.className = '';
        document.body.innerHTML = '';
        globalThis.matchMedia = /** @type {any} */ (vi.fn(() => ({ matches: false, addEventListener: vi.fn() })));
    });

    it('a direct change replaces the choice a queued reveal would apply (Restore Defaults)', async () => {
        const { initThemeSettings } = await import('./theme.js');
        const { api, buttons } = mount(initThemeSettings);
        buttons[1].click(); // Dark: flips, so it waits on the reveal
        expect(queued).toHaveLength(1);
        expect(document.documentElement.classList.contains('dark')).toBe(false);
        // Start-up already went through setThemeMode; count only this call.
        skipThemeReveal.mockClear();
        await api.setThemeMode('auto', false);
        // The direct change also ended the reveal on screen.
        expect(skipThemeReveal).toHaveBeenCalledTimes(1);
        queued[0]();
        await Promise.resolve();
        expect(document.documentElement.classList.contains('dark')).toBe(false);
        expect(saveSetting).not.toHaveBeenCalledWith('theme_mode', 'dark');
        // persist=false holds: the obsolete reveal does not save Auto either.
        expect(saveSetting).not.toHaveBeenCalledWith('theme_mode', 'auto');
    });

    it('a choice that changes nothing on screen is applied once, not again by a queued reveal', async () => {
        const { initThemeSettings } = await import('./theme.js');
        const { buttons } = mount(initThemeSettings);
        saveSetting.mockClear();
        buttons[1].click(); // Dark: queued behind the reveal
        buttons[0].click(); // Light: what is already on screen, applied at once
        await Promise.resolve();
        expect(saveSetting).toHaveBeenCalledTimes(1);
        expect(saveSetting).toHaveBeenLastCalledWith('theme_mode', 'light');
        queued[0]();
        await Promise.resolve();
        expect(document.documentElement.classList.contains('dark')).toBe(false);
        expect(saveSetting).toHaveBeenCalledTimes(1);
    });
    it('a button with an unknown mode leaves a queued reveal\'s choice in place', async () => {
        const { initThemeSettings } = await import('./theme.js');
        const { buttons } = mount(initThemeSettings);
        saveSetting.mockClear();
        buttons[1].click(); // Dark: queued behind the reveal
        buttons[0].setAttribute('data-theme-mode', 'sepia');
        buttons[0].click();
        queued[0]();
        await Promise.resolve();
        expect(document.documentElement.classList.contains('dark')).toBe(true);
        expect(saveSetting).toHaveBeenCalledWith('theme_mode', 'dark');
    });

    it('a second switch during a reveal is applied by its own reveal, not the skipped one', async () => {
        // System dark, so Auto also flips away from the saved Light.
        globalThis.matchMedia = /** @type {any} */ (vi.fn(() => ({ matches: true, addEventListener: vi.fn() })));
        const { initThemeSettings } = await import('./theme.js');
        const { buttons } = mount(initThemeSettings);
        document.documentElement.classList.remove('dark');
        saveSetting.mockClear();
        buttons[1].click(); // Dark: waits on the first reveal
        buttons[2].click(); // Auto (dark): skips the first reveal, waits on its own
        expect(queued).toHaveLength(2);
        // The skipped reveal's update runs first: it leaves the page as it
        // was, so the second reveal's old snapshot still shows Light.
        queued[0]();
        await Promise.resolve();
        expect(document.documentElement.classList.contains('dark')).toBe(false);
        expect(saveSetting).not.toHaveBeenCalled();
        queued[1]();
        await Promise.resolve();
        expect(document.documentElement.classList.contains('dark')).toBe(true);
        expect(saveSetting).toHaveBeenCalledWith('theme_mode', 'auto');
        expect(saveSetting).not.toHaveBeenCalledWith('theme_mode', 'dark');
    });
});
