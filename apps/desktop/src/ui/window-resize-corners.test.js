// @vitest-environment happy-dom
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const { startResizeDragging, warn } = vi.hoisted(() => ({
    startResizeDragging: vi.fn(async (/** @type {string} */ _direction) => {}),
    warn: vi.fn(),
}));
vi.mock('../api.js', () => ({
    getCurrentWindow: () => ({ startResizeDragging, label: 'main' }),
}));
vi.mock('../utils/logger.js', () => ({ uiLogger: { warn } }));

import { initResizeCorners, RESIZE_CORNERS } from './window-resize-corners.js';

const zones = () => /** @type {HTMLElement[]} */ ([...document.documentElement.querySelectorAll(':scope > .window-resize-corner')]);
/** @param {string} key */
const zone = (key) => /** @type {HTMLElement} */ (zones().find((z) => z.dataset.corner === key));
/**
 * @param {HTMLElement} el
 * @param {number} [button]
 */
const press = (el, button = 0) => {
    const e = new PointerEvent('pointerdown', { button, bubbles: true, cancelable: true });
    el.dispatchEvent(e);
    return e;
};
const flush = () => new Promise((r) => setTimeout(r, 0));

/** @type {string} */
let platform;
beforeEach(() => {
    platform = 'Win32';
    vi.spyOn(navigator, 'platform', 'get').mockImplementation(() => platform);
    startResizeDragging.mockClear();
    startResizeDragging.mockImplementation(async () => {});
    warn.mockClear();
    document.documentElement.className = '';
});
afterEach(() => {
    for (const z of zones()) z.remove();
    vi.restoreAllMocks();
});

describe('window resize corners', () => {
    it('creates four transparent hot zones on <html>, outside the scaled body', () => {
        initResizeCorners();
        expect(zones().map((z) => z.dataset.corner)).toEqual(['nw', 'ne', 'sw', 'se']);
        expect(document.body.querySelector('.window-resize-corner')).toBeNull();
        for (const z of zones()) expect(z.getAttribute('aria-hidden')).toBe('true');
    });

    it('starts an OS resize in the matching direction on a primary press', async () => {
        initResizeCorners();
        for (const [key, direction] of RESIZE_CORNERS) {
            startResizeDragging.mockClear();
            const e = press(zone(key));
            await flush();
            expect(e.defaultPrevented).toBe(true);
            expect(startResizeDragging).toHaveBeenCalledTimes(1);
            expect(startResizeDragging).toHaveBeenCalledWith(direction);
        }
        expect(RESIZE_CORNERS.map(([, d]) => d)).toEqual(['NorthWest', 'NorthEast', 'SouthWest', 'SouthEast']);
    });

    it('ignores secondary and middle buttons', async () => {
        initResizeCorners();
        press(zone('se'), 2);
        press(zone('se'), 1);
        await flush();
        expect(startResizeDragging).not.toHaveBeenCalled();
    });

    it('does nothing while the window is maximized', async () => {
        initResizeCorners();
        document.documentElement.classList.add('is-maximized');
        press(zone('nw'));
        await flush();
        expect(startResizeDragging).not.toHaveBeenCalled();
    });

    it('logs instead of throwing when the resize call fails', async () => {
        startResizeDragging.mockImplementation(() => { throw new Error('no IPC'); });
        initResizeCorners();
        press(zone('ne'));
        await flush();
        expect(warn).toHaveBeenCalledTimes(1);
    });

    it('is not created on macOS, where the OS resizes borderless windows itself', () => {
        platform = 'MacIntel';
        const dispose = initResizeCorners();
        expect(zones()).toEqual([]);
        expect(() => dispose()).not.toThrow();
    });

    it('re-init replaces the zones instead of doubling them, and dispose removes them', () => {
        initResizeCorners();
        const dispose = initResizeCorners();
        expect(zones()).toHaveLength(4);
        dispose();
        expect(zones()).toHaveLength(0);
    });
});

describe('window resize corner styles', () => {
    const css = fs.readFileSync(path.join(path.dirname(fileURLToPath(import.meta.url)), '../styles.css'), 'utf8');

    it('are 12 × 12, fixed, topmost and transparent', () => {
        const rule = css.match(/\.window-resize-corner\s*\{([^}]*)\}/)?.[1] ?? '';
        expect(rule).toMatch(/position:\s*fixed/);
        expect(rule).toMatch(/width:\s*12px/);
        expect(rule).toMatch(/height:\s*12px/);
        expect(rule).toMatch(/z-index:\s*2147483647/);
        expect(rule).toMatch(/background:\s*transparent/);
    });

    it('use diagonal resize cursors and hide when maximized', () => {
        for (const [key, cursor] of [['nw', 'nwse'], ['ne', 'nesw'], ['sw', 'nesw'], ['se', 'nwse']]) {
            expect(css).toMatch(new RegExp(`\\.window-resize-corner\\[data-corner="${key}"\\][^{]*\\{[^}]*cursor:\\s*${cursor}-resize`));
        }
        expect(css).toMatch(/html\.is-maximized \.window-resize-corner\s*\{\s*display:\s*none;?\s*\}/);
    });
});
