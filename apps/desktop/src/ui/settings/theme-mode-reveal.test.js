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
        const container = document.createElement('div');
        const buttons = ['light', 'dark', 'auto'].map((mode) => {
            const btn = document.createElement('button');
            btn.setAttribute('data-theme-mode', mode);
            container.appendChild(btn);
            return btn;
        });
        document.body.appendChild(container);
        const api = initThemeSettings({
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
        buttons[1].click(); // Dark: flips, so it waits on the reveal
        expect(queued).toHaveLength(1);
        expect(document.documentElement.classList.contains('dark')).toBe(false);
        await api.setThemeMode('auto', false);
        queued[0]();
        await Promise.resolve();
        expect(document.documentElement.classList.contains('dark')).toBe(false);
        expect(saveSetting).not.toHaveBeenCalledWith('theme_mode', 'dark');
        // The direct change also ended the reveal on screen.
        expect(skipThemeReveal).toHaveBeenCalled();
    });
});
