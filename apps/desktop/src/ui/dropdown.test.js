// @vitest-environment happy-dom
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { initCustomDropdown } from './dropdown.js';
import { initSmoothScroll } from './smooth-scroll.js';
import { createFocusTrap } from '../utils/focus-trap.js';

function mount() {
    document.body.innerHTML = `
        <div id="wrap">
            <select id="sel"><option value="a">A</option><option value="b">B</option><option value="c">C</option></select>
            <input id="before" type="text">
            <button id="trig" type="button"><span id="lbl"></span></button>
            <input id="after" type="text">
            <div id="menu" class="hidden">
                <button type="button" data-value="a">A</button>
                <button type="button" data-value="b" disabled>B</button>
                <button type="button" data-value="c">C</button>
            </div>
        </div>`;
    /** @type {string[]} */
    const changes = [];
    const dd = initCustomDropdown({
        wrapId: 'wrap', triggerId: 'trig', menuId: 'menu', labelId: 'lbl', selectId: 'sel',
        onChange: (/** @type {string} */ v) => changes.push(v),
    });
    return { dd, changes };
}

const key = (/** @type {Element|null} */ el, /** @type {string} */ k) =>
    el?.dispatchEvent(new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true }));

describe('custom dropdown keyboard', () => {
    beforeEach(() => { document.body.innerHTML = ''; });

    it('arrow keys open the menu and move between enabled options, Enter selects and refocuses the trigger', () => {
        const { dd, changes } = mount();
        const trig = document.getElementById('trig');
        const menu = document.getElementById('menu');
        trig?.focus();
        key(trig, 'ArrowDown');
        expect(menu?.classList.contains('hidden')).toBe(false);
        expect(document.activeElement?.getAttribute('data-value')).toBe('a');
        key(document.activeElement, 'ArrowDown');
        expect(document.activeElement?.getAttribute('data-value')).toBe('c');
        /** @type {HTMLElement} */ (document.activeElement).click();
        expect(changes).toEqual(['c']);
        expect(menu?.classList.contains('hidden')).toBe(true);
        expect(document.activeElement).toBe(trig);
        dd?.dispose();
    });

    it('Tab closes the menu and moves on from the trigger, like a native select', () => {
        const { dd } = mount();
        const trig = document.getElementById('trig');
        const menu = document.getElementById('menu');
        trig?.focus();
        key(trig, 'ArrowUp');
        key(document.activeElement, 'Tab');
        expect(menu?.classList.contains('hidden')).toBe(true);
        expect(document.activeElement?.id).toBe('after');
        trig?.focus();
        key(trig, 'ArrowDown');
        document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true, cancelable: true }));
        expect(menu?.classList.contains('hidden')).toBe(true);
        expect(document.activeElement?.id).toBe('before');
        dd?.dispose();
    });

    it('Tab from the menu skips controls in rows hidden with an inline display:none', () => {
        const { dd } = mount();
        const trig = document.getElementById('trig');
        const after = document.getElementById('after');
        const before = document.getElementById('before');
        const hiddenRow = document.createElement('div');
        hiddenRow.style.display = 'none';
        hiddenRow.innerHTML = '<button id="gone-after" type="button">x</button>';
        trig?.after(hiddenRow);
        const hiddenSelf = document.createElement('button');
        hiddenSelf.id = 'gone-before';
        hiddenSelf.style.visibility = 'hidden';
        trig?.before(hiddenSelf);
        trig?.focus();
        key(trig, 'ArrowDown');
        key(document.activeElement, 'Tab');
        expect(document.activeElement).toBe(after);
        trig?.focus();
        key(trig, 'ArrowDown');
        document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', shiftKey: true, bubbles: true, cancelable: true }));
        expect(document.activeElement).toBe(before);
        dd?.dispose();
    });

    it('Escape closes the menu and returns focus to the trigger', () => {
        const { dd } = mount();
        const trig = document.getElementById('trig');
        const menu = document.getElementById('menu');
        trig?.focus();
        key(trig, 'ArrowDown');
        key(document.activeElement, 'Escape');
        expect(menu?.classList.contains('hidden')).toBe(true);
        expect(document.activeElement).toBe(trig);
        dd?.dispose();
    });

    it('Escape inside a dialog closes the menu, not the dialog', () => {
        const { dd } = mount();
        const trig = document.getElementById('trig');
        const menu = document.getElementById('menu');
        const wrap = /** @type {HTMLElement} */ (document.getElementById('wrap'));
        let dialogClosed = false;
        const trap = createFocusTrap(wrap, { onEscape: () => { dialogClosed = true; } });
        trap.activate();
        trig?.focus();
        key(trig, 'ArrowDown');
        expect(menu?.parentElement).toBe(document.body);
        key(document.activeElement, 'Escape');
        expect(menu?.classList.contains('hidden')).toBe(true);
        expect(document.activeElement).toBe(trig);
        expect(dialogClosed).toBe(false);
        // With the menu closed, Escape goes to the dialog again.
        key(trig, 'Escape');
        expect(dialogClosed).toBe(true);
        trap.deactivate();
        dd?.dispose();
    });

    it('Escape after a pointer click (focus still on the trigger) closes the menu, not the dialog', () => {
        const { dd } = mount();
        const trig = /** @type {HTMLElement} */ (document.getElementById('trig'));
        const menu = document.getElementById('menu');
        const wrap = /** @type {HTMLElement} */ (document.getElementById('wrap'));
        let dialogClosed = false;
        const trap = createFocusTrap(wrap, { onEscape: () => { dialogClosed = true; } });
        trap.activate();
        trig.focus();
        trig.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, detail: 1 }));
        expect(menu?.classList.contains('hidden')).toBe(false);
        expect(document.activeElement).toBe(trig);
        key(trig, 'Escape');
        expect(menu?.classList.contains('hidden')).toBe(true);
        expect(document.activeElement).toBe(trig);
        expect(dialogClosed).toBe(false);
        key(trig, 'Escape');
        expect(dialogClosed).toBe(true);
        trap.deactivate();
        dd?.dispose();
    });
});

describe('custom dropdown wheel passthrough', () => {
    /** A short (non-scrolling) menu over a scrolling page: the wheel goes to the page. */
    function mountInPage() {
        document.body.innerHTML = `
            <div data-page="settings" data-smooth-scroll id="page" style="overflow-y:auto">
                <div id="wrap">
                    <select id="sel"><option value="a">A</option></select>
                    <button id="trig" type="button"><span id="lbl"></span></button>
                    <div id="menu" class="hidden"><div class="menu-scroll"><button type="button" data-value="a">A</button></div></div>
                </div>
            </div>`;
        const page = /** @type {HTMLElement} */ (document.getElementById('page'));
        Object.defineProperty(page, 'scrollHeight', { configurable: true, get: () => 2000 });
        Object.defineProperty(page, 'clientHeight', { configurable: true, get: () => 500 });
        return page;
    }
    /** Open the menu so the wheel lands on it where it really is: portaled into <body>. */
    const openMenu = () => {
        document.getElementById('trig')?.click();
        expect(document.getElementById('menu')?.parentElement).toBe(document.body);
    };
    /** @param {number} dy */
    const wheelOn = (dy) => {
        const e = new WheelEvent('wheel', { deltaY: dy, deltaMode: 0, bubbles: true, cancelable: true });
        Object.defineProperty(e, 'wheelDeltaY', { value: -1.2 * dy });
        document.getElementById('menu')?.dispatchEvent(e);
        return e;
    };

    it('scrolls the page behind with scrollBy when the page does not glide', () => {
        const page = mountInPage();
        page.scrollBy = vi.fn();
        const dd = initCustomDropdown({ wrapId: 'wrap', triggerId: 'trig', menuId: 'menu', labelId: 'lbl', selectId: 'sel' });
        openMenu();
        const e = wheelOn(100);
        expect(e.defaultPrevented).toBe(true);
        expect(page.scrollBy).toHaveBeenCalledWith({ top: 100 });
        dd?.dispose();
    });

    it('hands the delta to the page\'s Lenis so it follows the same curve, adding up successive notches', () => {
        const page = mountInPage();
        page.scrollBy = vi.fn();
        /** @type {any[]} */
        const calls = [];
        class FakeLenis {
            /** @param {any} o */
            constructor(o) { this.options = o; this.targetScroll = 0; this.dimensions = { resize() {} }; }
            /** @param {number} to @param {any} opts */
            scrollTo(to, opts) { calls.push([to, opts]); if (opts?.programmatic === false) this.targetScroll = to; }
            reset() {}
            destroy() {}
        }
        vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: false, media: q, addEventListener() {}, removeEventListener() {} }));
        const stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: { platform: 'Win32' } });
        const dd = initCustomDropdown({ wrapId: 'wrap', triggerId: 'trig', menuId: 'menu', labelId: 'lbl', selectId: 'sel' });
        openMenu();
        const now = vi.spyOn(performance, 'now').mockReturnValue(5e9);
        wheelOn(100);
        now.mockReturnValue(5e9 + 30);
        wheelOn(100);
        expect(page.scrollBy).not.toHaveBeenCalled();
        expect(calls.map((c) => c[0])).toEqual([100, 200]);
        expect(calls[0][1]).toMatchObject({ programmatic: false });
        dd?.dispose();
        stop();
        vi.restoreAllMocks();
        vi.unstubAllGlobals();
    });
    it('a scrollable menu keeps its wheel and stops the page gliding behind it', () => {
        const page = mountInPage();
        const scroller = /** @type {HTMLElement} */ (document.querySelector('#menu .menu-scroll'));
        Object.defineProperty(scroller, 'scrollHeight', { configurable: true, get: () => 600 });
        Object.defineProperty(scroller, 'clientHeight', { configurable: true, get: () => 300 });
        page.scrollBy = vi.fn();
        let resets = 0;
        class FakeLenis {
            /** @param {any} o */
            constructor(o) { this.options = o; this.targetScroll = 0; this.isScrolling = 'smooth'; this.dimensions = { resize() {} }; }
            scrollTo() {}
            reset() { resets++; this.isScrolling = false; }
            destroy() {}
        }
        vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: false, media: q, addEventListener() {}, removeEventListener() {} }));
        const stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: { platform: 'Win32' } });
        const dd = initCustomDropdown({ wrapId: 'wrap', triggerId: 'trig', menuId: 'menu', labelId: 'lbl', selectId: 'sel' });
        openMenu();
        // The page is mid-glide (mounted by an earlier wheel on it).
        const pageWheel = new WheelEvent('wheel', { deltaY: 100, deltaMode: 0, bubbles: true, cancelable: true });
        Object.defineProperty(pageWheel, 'wheelDeltaY', { value: -120 });
        page.dispatchEvent(pageWheel);
        const before = resets;
        const e = wheelOn(100);
        expect(e.defaultPrevented).toBe(false);
        expect(page.scrollBy).not.toHaveBeenCalled();
        expect(resets).toBe(before + 1);
        dd?.dispose();
        stop();
        vi.restoreAllMocks();
        vi.unstubAllGlobals();
    });
});
