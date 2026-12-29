// @vitest-environment happy-dom
import { describe, it, expect, afterEach, vi } from 'vitest';
import { revealRadius, revealOrigin, canRevealTheme, revealThemeChange, skipThemeReveal } from './theme-transition.js';

afterEach(() => {
    vi.unstubAllGlobals();
    delete (/** @type {any} */ (document)).startViewTransition;
    document.documentElement.className = '';
    document.documentElement.removeAttribute('style');
});

const noMotionPref = () => vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: false, media: q }));

describe('geometry', () => {
    it('covers the farthest corner', () => {
        expect(revealRadius(0, 0, 300, 400)).toBe(500);
        expect(revealRadius(300, 400, 300, 400)).toBe(500);
        expect(revealRadius(150, 200, 300, 400)).toBe(250);
    });

    it('starts from the pointer, the control for a keyboard press, or the centre', () => {
        expect(revealOrigin(/** @type {any} */ ({ detail: 1, clientX: 40, clientY: 60 }))).toEqual({ x: 40, y: 60 });
        const btn = { getBoundingClientRect: () => ({ left: 100, top: 20, width: 40, height: 20 }) };
        expect(revealOrigin(/** @type {any} */ ({ detail: 0, clientX: 0, clientY: 0 }), /** @type {any} */ (btn))).toEqual({ x: 120, y: 30 });
        expect(revealOrigin(null)).toEqual({ x: window.innerWidth / 2, y: window.innerHeight / 2 });
    });
});

describe('revealThemeChange', () => {
    it('switches at once without View Transitions (older webkit2gtk)', async () => {
        noMotionPref();
        expect(canRevealTheme()).toBe(false);
        const update = vi.fn();
        await revealThemeChange(update, { x: 1, y: 1 });
        expect(update).toHaveBeenCalledTimes(1);
        expect(document.documentElement.classList.contains('theme-revealing')).toBe(false);
    });

    it('switches at once under reduced motion', async () => {
        vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: q.includes('reduce'), media: q }));
        const start = vi.fn();
        /** @type {any} */ (document).startViewTransition = start;
        const update = vi.fn();
        await revealThemeChange(update, { x: 1, y: 1 });
        expect(start).not.toHaveBeenCalled();
        expect(update).toHaveBeenCalledTimes(1);
    });

    it('runs the update inside a view transition from the origin, then cleans up', async () => {
        noMotionPref();
        /** @type {() => void} */
        let resolveFinished = () => {};
        /** @type {any} */ (document).startViewTransition = vi.fn((/** @type {() => void} */ cb) => {
            cb();
            return { finished: new Promise((r) => { resolveFinished = () => r(undefined); }) };
        });
        const root = document.documentElement;
        const update = vi.fn(() => {
            // The flip happens with CSS transitions paused and the origin set.
            expect(root.classList.contains('theme-revealing')).toBe(true);
            expect(root.style.getPropertyValue('--theme-reveal-x')).toBe('10px');
            expect(root.style.getPropertyValue('--theme-reveal-y')).toBe('20px');
            expect(parseFloat(root.style.getPropertyValue('--theme-reveal-r'))).toBeGreaterThan(0);
        });
        const done = revealThemeChange(update, { x: 10, y: 20 });
        expect(update).toHaveBeenCalledTimes(1);
        resolveFinished();
        await done;
        expect(root.classList.contains('theme-revealing')).toBe(false);
        expect(root.style.getPropertyValue('--theme-reveal-x')).toBe('');
    });

    it('an earlier reveal finishing late leaves the newer reveal\'s state alone', async () => {
        noMotionPref();
        /** @type {Array<() => void>} */
        const finish = [];
        /** @type {any} */ (document).startViewTransition = (/** @type {() => void} */ cb) => {
            cb();
            return { finished: new Promise((r) => { finish.push(() => r(undefined)); }) };
        };
        const root = document.documentElement;
        const first = revealThemeChange(() => {}, { x: 1, y: 1 });
        const second = revealThemeChange(() => {}, { x: 50, y: 60 });
        finish[0]();
        await first;
        expect(root.classList.contains('theme-revealing')).toBe(true);
        expect(root.style.getPropertyValue('--theme-reveal-x')).toBe('50px');
        finish[1]();
        await second;
        expect(root.classList.contains('theme-revealing')).toBe(false);
    });

    it('a skipped transition\'s rejected ready promise is handled', async () => {
        noMotionPref();
        // An unhandled rejection here fails the run (vitest reports it).
        /** @type {any} */ (document).startViewTransition = (/** @type {() => void} */ cb) => {
            cb();
            return { ready: Promise.reject(new Error('skipped')), finished: Promise.resolve() };
        };
        const update = vi.fn();
        await revealThemeChange(update, { x: 0, y: 0 });
        await new Promise((r) => setTimeout(r, 0));
        expect(update).toHaveBeenCalledTimes(1);
    });

    it('still switches when the transition is refused', async () => {
        noMotionPref();
        /** @type {any} */ (document).startViewTransition = () => { throw new Error('busy'); };
        const update = vi.fn();
        await revealThemeChange(update, { x: 0, y: 0 });
        expect(update).toHaveBeenCalledTimes(1);
        expect(document.documentElement.classList.contains('theme-revealing')).toBe(false);
    });
    it('a refused reveal ends an earlier running reveal, which then clears the root state', async () => {
        noMotionPref();
        /** @type {() => void} */
        let finishFirst = () => {};
        const skip = vi.fn(() => finishFirst());
        /** @type {any} */ (document).startViewTransition = (/** @type {() => void} */ cb) => {
            cb();
            return { finished: new Promise((r) => { finishFirst = () => r(undefined); }), skipTransition: skip };
        };
        const root = document.documentElement;
        const first = revealThemeChange(() => {}, { x: 5, y: 6 });
        /** @type {any} */ (document).startViewTransition = () => { throw new Error('busy'); };
        const update = vi.fn(() => {
            // The earlier snapshot is gone before the new theme is applied.
            expect(skip).toHaveBeenCalledTimes(1);
        });
        await revealThemeChange(update, { x: 70, y: 80 });
        expect(update).toHaveBeenCalledTimes(1);
        await first;
        expect(root.classList.contains('theme-revealing')).toBe(false);
        expect(root.style.getPropertyValue('--theme-reveal-x')).toBe('');
    });

    it('a switch under reduced motion turned on mid-reveal ends that reveal first', async () => {
        noMotionPref();
        /** @type {() => void} */
        let finish = () => {};
        const skip = vi.fn(() => finish());
        /** @type {any} */ (document).startViewTransition = (/** @type {() => void} */ cb) => {
            cb();
            return { finished: new Promise((r) => { finish = () => r(undefined); }), skipTransition: skip };
        };
        const first = revealThemeChange(() => {}, { x: 0, y: 0 });
        vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: q.includes('reduce'), media: q }));
        const update = vi.fn(() => expect(skip).toHaveBeenCalledTimes(1));
        await revealThemeChange(update, { x: 0, y: 0 });
        expect(update).toHaveBeenCalledTimes(1);
        await first;
        expect(document.documentElement.classList.contains('theme-revealing')).toBe(false);
    });

    it('skipThemeReveal ends the reveal on screen, and only while it runs', async () => {
        noMotionPref();
        /** @type {() => void} */
        let finish = () => {};
        const skip = vi.fn(() => finish());
        /** @type {any} */ (document).startViewTransition = (/** @type {() => void} */ cb) => {
            cb();
            return { finished: new Promise((r) => { finish = () => r(undefined); }), skipTransition: skip };
        };
        const done = revealThemeChange(() => {}, { x: 0, y: 0 });
        skipThemeReveal();
        expect(skip).toHaveBeenCalledTimes(1);
        await done;
        expect(document.documentElement.classList.contains('theme-revealing')).toBe(false);
        skipThemeReveal();
        expect(skip).toHaveBeenCalledTimes(1);
    });
});
