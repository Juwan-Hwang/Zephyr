// @vitest-environment happy-dom
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import {
    initSmoothScroll,
    ensureSmoothScroll,
    getSmoothScroll,
    releaseSmoothScroll,
    releaseHiddenSmoothScroll,
    smoothScrollTo,
    scrollByDelta,
    jumpScrollTo,
    scrollPageToTop,
    stopSmoothScrollAround,
    isLikelyTrackpad,
    createWheelGesture,
    isSmoothScrollPlatform,
    shouldPreventSmooth,
    smoothScrollEasing,
    SMOOTH_SCROLL_DURATION,
} from './smooth-scroll.js';

/** A stand-in for Lenis recording what the module asks of it. */
class FakeLenis {
    /** @type {FakeLenis[]} */
    static created = [];
    /** @param {any} options */
    constructor(options) {
        this.options = options;
        this.targetScroll = options.wrapper.scrollTop;
        this.isScrolling = false;
        this.destroyed = false;
        /** @type {any[]} */
        this.scrollToCalls = [];
        this.resets = 0;
        this.dimensions = { scrollHeight: 0, resize: vi.fn() };
        this.limit = Infinity;
        FakeLenis.created.push(this);
    }
    /** @param {number} target @param {any} [opts] */
    scrollTo(target, opts) {
        this.scrollToCalls.push([target, opts]);
        if (opts?.programmatic === false) this.targetScroll = target;
    }
    reset() { this.resets++; this.isScrolling = false; this.targetScroll = this.options.wrapper.scrollTop; }
    destroy() { this.destroyed = true; }
}

const WIN = { platform: 'Win32' };

/** @param {Partial<WheelEventInit> & { wheelDeltaY?: number }} init */
function wheel(init) {
    const e = new WheelEvent('wheel', { deltaMode: 0, deltaX: 0, deltaY: 0, ...init });
    if (init.wheelDeltaY !== undefined) Object.defineProperty(e, 'wheelDeltaY', { value: init.wheelDeltaY });
    return e;
}

/** @type {(() => void) | null} */
let stop = null;

function mountPages() {
    document.body.innerHTML = `
        <div data-page="home" data-smooth-scroll id="home"><div id="home-inner">x</div></div>
        <div data-page="proxies" class="hidden"><div id="plist" data-smooth-scroll></div></div>
        <div id="plain"></div>`;
}

beforeEach(() => {
    FakeLenis.created = [];
    mountPages();
    vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: false, media: q, addEventListener() {}, removeEventListener() {} }));
});
afterEach(() => {
    stop?.();
    stop = null;
    vi.unstubAllGlobals();
});

describe('platform and motion gating', () => {
    it('runs on Windows and Linux, never on macOS', () => {
        expect(isSmoothScrollPlatform({ platform: 'Win32' })).toBe(true);
        expect(isSmoothScrollPlatform({ platform: 'Linux x86_64' })).toBe(true);
        expect(isSmoothScrollPlatform({ platform: 'MacIntel' })).toBe(false);
        expect(isSmoothScrollPlatform({ userAgentData: { platform: 'macOS' } })).toBe(false);
    });

    it('mounts nothing on macOS', () => {
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: { platform: 'MacIntel' } });
        expect(ensureSmoothScroll(document.getElementById('home'))).toBeNull();
        expect(FakeLenis.created).toHaveLength(0);
    });

    it('mounts nothing under prefers-reduced-motion, and native scrollTo is instant', () => {
        vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: q.includes('reduce'), media: q, addEventListener() {}, removeEventListener() {} }));
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        home.scrollTo = vi.fn();
        smoothScrollTo(home, 120);
        expect(FakeLenis.created).toHaveLength(0);
        expect(home.scrollTo).toHaveBeenCalledWith({ top: 120, behavior: 'auto' });
    });
});

describe('instance lifecycle', () => {
    beforeEach(() => {
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
    });

    it('mounts lazily on the first wheel over a [data-smooth-scroll] container, with the shared curve', () => {
        const inner = /** @type {HTMLElement} */ (document.getElementById('home-inner'));
        inner.dispatchEvent(wheel({ deltaY: 100, bubbles: true }));
        expect(FakeLenis.created).toHaveLength(1);
        const { options } = FakeLenis.created[0];
        expect(options.wrapper).toBe(document.getElementById('home'));
        expect(options.duration).toBe(SMOOTH_SCROLL_DURATION);
        expect(options.duration).toBe(1.15);
        expect(options.smoothWheel).toBe(true);
        expect(options.syncTouch).toBe(false);
        expect(options.autoRaf).toBe(true);
        expect(options.allowNestedScroll).toBe(true);
        // A second wheel reuses the instance.
        inner.dispatchEvent(wheel({ deltaY: 100, bubbles: true }));
        expect(FakeLenis.created).toHaveLength(1);
    });

    it('does not mount for a wheel over a nested node it would hand back (field, menu, virtual list)', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        for (const make of [
            () => document.createElement('textarea'),
            () => { const m = document.createElement('div'); m.className = 'menu-scroll'; return m; },
            () => { const v = document.createElement('div'); v.setAttribute('data-virtual-scroll', ''); return v; },
            () => { const p = document.createElement('div'); p.setAttribute('data-lenis-prevent', ''); return p; },
        ]) {
            const outer = make();
            const leaf = document.createElement('span');
            outer.appendChild(leaf);
            home.appendChild(outer);
            leaf.dispatchEvent(wheel({ deltaY: 100, bubbles: true }));
            outer.remove();
        }
        expect(FakeLenis.created).toHaveLength(0);
        // A wheel over the container itself still mounts it.
        document.getElementById('home-inner')?.dispatchEvent(wheel({ deltaY: 100, bubbles: true }));
        expect(FakeLenis.created).toHaveLength(1);
    });

    it('uses the website easing curve', () => {
        expect(smoothScrollEasing(0)).toBeCloseTo(0.001, 6);
        expect(smoothScrollEasing(1)).toBe(1);
        expect(smoothScrollEasing(0.5)).toBeCloseTo(1.001 - 2 ** -5, 6);
    });

    it('never mounts on a hidden page, an unmarked element or a virtual list', () => {
        expect(ensureSmoothScroll(document.getElementById('plist'))).toBeNull();
        expect(ensureSmoothScroll(document.getElementById('plain'))).toBeNull();
        const vs = document.createElement('div');
        vs.setAttribute('data-smooth-scroll', '');
        vs.setAttribute('data-virtual-scroll', '');
        document.body.appendChild(vs);
        expect(ensureSmoothScroll(vs)).toBeNull();
        expect(FakeLenis.created).toHaveLength(0);
    });

    it('releases instances whose page was hidden and keeps the visible one', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = ensureSmoothScroll(home);
        expect(lenis).not.toBeNull();
        releaseHiddenSmoothScroll();
        expect(getSmoothScroll(home)).toBe(lenis);
        home.classList.add('hidden');
        releaseHiddenSmoothScroll();
        expect(/** @type {any} */ (lenis).destroyed).toBe(true);
        expect(getSmoothScroll(home)).toBeNull();
    });

    it('treats a container under any hidden ancestor as hidden (closed panel)', () => {
        document.body.innerHTML = `
            <div data-page="plugins"><div id="panel"><div id="olist" data-smooth-scroll></div></div></div>`;
        const list = /** @type {HTMLElement} */ (document.getElementById('olist'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(list));
        expect(lenis).not.toBeNull();
        document.getElementById('panel')?.classList.add('hidden');
        expect(ensureSmoothScroll(document.createElement('div'))).toBeNull();
        releaseHiddenSmoothScroll();
        expect(lenis.destroyed).toBe(true);
        expect(ensureSmoothScroll(list)).toBeNull();
    });

    it('drops an instance whose container was hidden without a sweep, so callers go native', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        home.classList.add('hidden');
        home.scrollTo = vi.fn();
        smoothScrollTo(home, 40);
        expect(lenis.destroyed).toBe(true);
        expect(lenis.scrollToCalls).toEqual([]);
        expect(getSmoothScroll(home)).toBeNull();
        expect(home.scrollTo).toHaveBeenCalledWith({ top: 40, behavior: 'smooth' });
    });

    it('destroys instances of detached containers before mounting new ones, and on release', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const first = /** @type {any} */ (ensureSmoothScroll(home));
        home.remove();
        const other = document.createElement('div');
        other.setAttribute('data-smooth-scroll', '');
        document.body.appendChild(other);
        const second = /** @type {any} */ (ensureSmoothScroll(other));
        expect(first.destroyed).toBe(true);
        releaseSmoothScroll();
        expect(second.destroyed).toBe(true);
        expect(getSmoothScroll(other)).toBeNull();
    });

    it('cleanup removes the wheel listener and every instance', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        stop?.();
        stop = null;
        expect(lenis.destroyed).toBe(true);
        home.dispatchEvent(wheel({ deltaY: 100, bubbles: true }));
        expect(FakeLenis.created).toHaveLength(1);
    });
});

describe('what stays native', () => {
    it('prevents smoothing through virtual lists, editors, menus, dialogs and form fields', () => {
        for (const html of [
            '<div data-virtual-scroll></div>', '<div class="cm-editor"></div>', '<div class="menu-scroll"></div>',
            '<dialog></dialog>', '<div role="dialog"></div>', '<textarea></textarea>', '<select></select>',
        ]) {
            const host = document.createElement('div');
            // eslint-disable-next-line no-unsanitized/property -- test fixture
            host.innerHTML = html;
            expect(shouldPreventSmooth(/** @type {HTMLElement} */ (host.firstElementChild))).toBe(true);
        }
        expect(shouldPreventSmooth(document.createElement('div'))).toBe(false);
    });

    it('keeps a focused number field native, but not an unfocused one or a text field', () => {
        const num = document.createElement('input');
        num.type = 'number';
        const text = document.createElement('input');
        document.body.append(num, text);
        expect(shouldPreventSmooth(num)).toBe(false);
        num.focus();
        expect(shouldPreventSmooth(num)).toBe(true);
        text.focus();
        expect(shouldPreventSmooth(text)).toBe(false);
        num.remove();
        text.remove();
    });

    it('classifies notched mouse wheels and trackpads', () => {
        expect(isLikelyTrackpad(wheel({ deltaY: 100, wheelDeltaY: -120 }))).toBe(false);
        expect(isLikelyTrackpad(wheel({ deltaY: 3, deltaMode: 1 }))).toBe(false);
        expect(isLikelyTrackpad(wheel({ deltaY: 4.5 }))).toBe(true);
        // A notch at a fractional display scale: fractional pixels, whole notch.
        expect(isLikelyTrackpad(wheel({ deltaY: 133.33333, wheelDeltaY: -120 }))).toBe(false);
        expect(isLikelyTrackpad(wheel({ deltaY: 4.5, wheelDeltaY: -5 }))).toBe(true);
        expect(isLikelyTrackpad(wheel({ deltaY: 10, deltaX: 2 }))).toBe(true);
        expect(isLikelyTrackpad(wheel({ deltaY: 8, wheelDeltaY: -10 }))).toBe(true);
        expect(isLikelyTrackpad(wheel({ deltaY: 100 }))).toBe(false);
    });

    it('decides once per gesture: a trackpad momentum tail with whole deltas stays a trackpad', () => {
        const g = createWheelGesture(160);
        expect(g(wheel({ deltaY: 2.5 }), 0)).toEqual({ start: true, trackpad: true });
        expect(g(wheel({ deltaY: 100, wheelDeltaY: -120 }), 50)).toEqual({ start: false, trackpad: true });
        expect(g(wheel({ deltaY: 100, wheelDeltaY: -120 }), 400)).toEqual({ start: true, trackpad: false });
        const same = wheel({ deltaY: 3.3 });
        const first = g(same, 410);
        expect(g(same, 420)).toBe(first);
    });

    it('starts a fresh gesture tracker on every init: a re-init never inherits the last device', () => {
        const nowSpy = vi.spyOn(performance, 'now').mockReturnValue(9e9);
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        home.dispatchEvent(wheel({ deltaY: 2.5, bubbles: true }));
        expect(FakeLenis.created).toHaveLength(0);
        stop();
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
        // Within the gesture gap of the trackpad event, but after a re-init.
        nowSpy.mockReturnValue(9e9 + 20);
        home.dispatchEvent(wheel({ deltaY: 100, wheelDeltaY: -120, bubbles: true }));
        expect(FakeLenis.created).toHaveLength(1);
        nowSpy.mockRestore();
    });

    it('hands trackpad gestures back to the browser and stops a glide in progress', () => {
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
        const lenis = /** @type {any} */ (ensureSmoothScroll(document.getElementById('home')));
        const vs = lenis.options.virtualScroll;
        const nowSpy = vi.spyOn(performance, 'now').mockReturnValue(1e9);
        // Mouse wheel: Lenis smooths it, re-measuring once at gesture start.
        expect(vs({ event: wheel({ deltaY: 100, wheelDeltaY: -120 }) })).toBe(true);
        expect(lenis.dimensions.resize).toHaveBeenCalledTimes(1);
        // Same gesture, unchanged content: no second measurement.
        nowSpy.mockReturnValue(1e9 + 50);
        expect(vs({ event: wheel({ deltaY: 100, wheelDeltaY: -120 }) })).toBe(true);
        expect(lenis.dimensions.resize).toHaveBeenCalledTimes(1);
        // Same gesture, rows added: the limit is refreshed at once.
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        Object.defineProperty(home, 'scrollHeight', { configurable: true, value: 600 });
        nowSpy.mockReturnValue(1e9 + 100);
        expect(vs({ event: wheel({ deltaY: 100, wheelDeltaY: -120 }) })).toBe(true);
        expect(lenis.dimensions.resize).toHaveBeenCalledTimes(2);
        delete (/** @type {any} */ (home)).scrollHeight;
        lenis.isScrolling = 'smooth';
        // A trackpad right after (new gesture).
        nowSpy.mockReturnValue(1e9 + 1000);
        expect(vs({ event: wheel({ deltaY: 2.25 }) })).toBe(false);
        expect(lenis.resets).toBe(1);
        // Touch and keyboard are left to Lenis' own options.
        expect(vs({ event: new Event('touchmove') })).toBe(true);
        vi.restoreAllMocks();
    });

    it('restarts a glide whose target fell past the end when rows were removed', () => {
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        const vs = lenis.options.virtualScroll;
        const nowSpy = vi.spyOn(performance, 'now').mockReturnValue(3e9);
        lenis.limit = 1500;
        lenis.dimensions.scrollHeight = 2000;
        Object.defineProperty(home, 'scrollHeight', { configurable: true, value: 2000 });
        expect(vs({ event: wheel({ deltaY: 100, wheelDeltaY: -120 }) })).toBe(true);
        lenis.targetScroll = 1000;
        lenis.isScrolling = 'smooth';
        // Rows added mid-gesture: the queued target is still reachable.
        Object.defineProperty(home, 'scrollHeight', { configurable: true, value: 2400 });
        lenis.dimensions.resize.mockImplementation(() => { lenis.dimensions.scrollHeight = home.scrollHeight; lenis.limit = home.scrollHeight - 500; });
        nowSpy.mockReturnValue(3e9 + 50);
        expect(vs({ event: wheel({ deltaY: 100, wheelDeltaY: -120 }) })).toBe(true);
        expect(lenis.resets).toBe(0);
        // Rows removed: the new end (700) is short of the target (1000).
        Object.defineProperty(home, 'scrollHeight', { configurable: true, value: 1200 });
        nowSpy.mockReturnValue(3e9 + 100);
        expect(vs({ event: wheel({ deltaY: -100, wheelDeltaY: 120 }) })).toBe(true);
        expect(lenis.limit).toBe(700);
        expect(lenis.resets).toBe(1);
        delete (/** @type {any} */ (home)).scrollHeight;
        vi.restoreAllMocks();
    });

    it('stops a glide when a sideways wheel moves onto a horizontal scroller', () => {
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        const vs = lenis.options.virtualScroll;
        const strip = document.createElement('div');
        /** @type {HTMLElement} */ (document.getElementById('home-inner')).appendChild(strip);
        lenis.hasNestedScroll = (/** @type {HTMLElement} */ node, /** @type {{ deltaX: number }} */ d) => node === strip && d.deltaX !== 0;
        vi.spyOn(performance, 'now').mockReturnValue(4e9);
        /** @type {boolean[]} */
        const results = [];
        const onWheel = (/** @type {Event} */ e) => {
            const w = /** @type {WheelEvent} */ (e);
            results.push(vs({ event: e, deltaX: w.deltaX, deltaY: w.deltaY }));
        };
        home.addEventListener('wheel', onWheel);
        // A mouse-wheel gesture starts the page gliding...
        strip.dispatchEvent(wheel({ deltaY: 100, wheelDeltaY: -120, bubbles: true }));
        expect(lenis.resets).toBe(0);
        lenis.isScrolling = 'smooth';
        // ...then the wheel tilts sideways over the strip, in the same gesture.
        strip.dispatchEvent(wheel({ deltaX: 100, bubbles: true }));
        expect(lenis.resets).toBe(1);
        expect(results).toEqual([true, true]);
        home.removeEventListener('wheel', onWheel);
        vi.restoreAllMocks();
    });

    it('stops a glide when the wheel moves onto a scroller Lenis leaves native', () => {
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        const vs = lenis.options.virtualScroll;
        const area = document.createElement('textarea');
        const inner = /** @type {HTMLElement} */ (document.getElementById('home-inner'));
        inner.appendChild(area);
        vi.spyOn(performance, 'now').mockReturnValue(2e9);
        /** @type {boolean[]} */
        const results = [];
        // composedPath() is only filled while the event is dispatched.
        const onWheel = (/** @type {Event} */ e) => { results.push(vs({ event: e, deltaX: 0, deltaY: 100 })); };
        home.addEventListener('wheel', onWheel);
        // At rest: nothing to stop.
        area.dispatchEvent(wheel({ deltaY: 100, wheelDeltaY: -120, bubbles: true }));
        expect(lenis.resets).toBe(0);
        // Mid-glide over the textarea: the glide stops, the wheel stays native.
        lenis.isScrolling = 'smooth';
        area.dispatchEvent(wheel({ deltaY: 100, wheelDeltaY: -120, bubbles: true }));
        expect(lenis.resets).toBe(1);
        // Mid-glide over plain content: the page keeps gliding.
        lenis.isScrolling = 'smooth';
        inner.dispatchEvent(wheel({ deltaY: 100, wheelDeltaY: -120, bubbles: true }));
        expect(lenis.resets).toBe(1);
        expect(results).toEqual([true, true, true]);
        home.removeEventListener('wheel', onWheel);
        vi.restoreAllMocks();
    });
});

describe('programmatic scrolling', () => {
    beforeEach(() => {
        stop = initSmoothScroll({ LenisClass: /** @type {any} */ (FakeLenis), navigator: WIN });
    });

    it('smoothScrollTo glides through Lenis (clamped at 0)', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        smoothScrollTo(home, -20);
        const lenis = /** @type {any} */ (getSmoothScroll(home));
        expect(lenis.scrollToCalls).toEqual([[0, undefined]]);
        expect(lenis.dimensions.resize).toHaveBeenCalled();
    });

    it('smoothScrollTo falls back to native smooth scrolling where Lenis does not apply', () => {
        const plain = /** @type {HTMLElement} */ (document.getElementById('plain'));
        plain.scrollTo = vi.fn();
        smoothScrollTo(plain, 50);
        expect(plain.scrollTo).toHaveBeenCalledWith({ top: 50, behavior: 'smooth' });
    });

    it('scrollByDelta adds successive deltas up on the target, as one glide on the shared curve', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const nowSpy = vi.spyOn(performance, 'now').mockReturnValue(3e9);
        scrollByDelta(home, 100, wheel({ deltaY: 100, wheelDeltaY: -120 }));
        nowSpy.mockReturnValue(3e9 + 50);
        scrollByDelta(home, 100, wheel({ deltaY: 100, wheelDeltaY: -120 }));
        vi.restoreAllMocks();
        const lenis = /** @type {any} */ (getSmoothScroll(home));
        expect(lenis.scrollToCalls.map((/** @type {any[]} */ c) => c[0])).toEqual([100, 200]);
        expect(lenis.scrollToCalls[0][1]).toMatchObject({ programmatic: false, duration: SMOOTH_SCROLL_DURATION, easing: smoothScrollEasing });
    });

    it('scrollByDelta restarts from the real position when the page shrank below the queued target', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const nowSpy = vi.spyOn(performance, 'now').mockReturnValue(5e9);
        scrollByDelta(home, 100, wheel({ deltaY: 100, wheelDeltaY: -120 }));
        const lenis = /** @type {any} */ (getSmoothScroll(home));
        lenis.targetScroll = 700;
        home.scrollTop = 400;
        lenis.dimensions.resize.mockImplementation(() => { lenis.limit = 500; });
        nowSpy.mockReturnValue(5e9 + 50);
        scrollByDelta(home, -100, wheel({ deltaY: -100, wheelDeltaY: 120 }));
        vi.restoreAllMocks();
        expect(lenis.resets).toBe(1);
        expect(lenis.scrollToCalls.at(-1)[0]).toBe(300);

        // Still in range (content grew): the queued turns are kept.
        lenis.limit = 2000;
        scrollByDelta(home, 100, wheel({ deltaY: 100, wheelDeltaY: -120 }));
        expect(lenis.resets).toBe(1);
        expect(lenis.scrollToCalls.at(-1)[0]).toBe(400);
    });

    it('scrollByDelta scrolls natively for a trackpad or without Lenis', () => {
        const plain = /** @type {HTMLElement} */ (document.getElementById('plain'));
        plain.scrollBy = vi.fn();
        scrollByDelta(plain, 40);
        expect(plain.scrollBy).toHaveBeenCalledWith({ top: 40 });

        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        home.scrollBy = vi.fn();
        vi.spyOn(performance, 'now').mockReturnValue(4e9);
        scrollByDelta(home, 7, wheel({ deltaY: 6.5 }));
        vi.restoreAllMocks();
        expect(home.scrollBy).toHaveBeenCalledWith({ top: 7 });
        expect(FakeLenis.created).toHaveLength(0);
    });

    it('a press inside a gliding container stops the glide (scrollbar drag, click)', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        document.getElementById('home-inner')?.dispatchEvent(new Event('pointerdown', { bubbles: true }));
        expect(lenis.resets).toBe(0);
        lenis.isScrolling = 'smooth';
        document.getElementById('home-inner')?.dispatchEvent(new Event('pointerdown', { bubbles: true }));
        expect(lenis.resets).toBe(1);
    });

    it('jumpScrollTo stops a glide before writing scrollTop', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        jumpScrollTo(home, 0);
        expect(lenis.resets).toBe(1);
        expect(home.scrollTop).toBe(0);
    });

    it('scrollPageToTop glides every scrolled container of the page back up', () => {
        const page = /** @type {HTMLElement} */ (document.getElementById('home'));
        expect(scrollPageToTop(page)).toBe(false);
        Object.defineProperty(page, 'scrollTop', { configurable: true, get: () => 300, set() {} });
        expect(scrollPageToTop(page)).toBe(true);
        expect(/** @type {any} */ (getSmoothScroll(page)).scrollToCalls).toEqual([[0, undefined]]);
        expect(scrollPageToTop(null)).toBe(false);
    });

    it('scrollPageToTop cancels a glide queued while the page is still at the top', () => {
        const page = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(page));
        // A wheel queued a downward glide; its first frame has not run yet.
        lenis.targetScroll = 100;
        lenis.isScrolling = 'smooth';
        expect(scrollPageToTop(page)).toBe(true);
        expect(lenis.resets).toBe(1);
        expect(lenis.scrollToCalls).toEqual([]);
        expect(page.scrollTop).toBe(0);
        // At rest at the top: nothing to do.
        lenis.targetScroll = 0;
        expect(scrollPageToTop(page)).toBe(false);
        expect(lenis.resets).toBe(1);
    });

    it('scrollPageToTop cancels a programmatic glide started at the top, before its first frame', () => {
        const page = /** @type {HTMLElement} */ (document.getElementById('home'));
        smoothScrollTo(page, 500);
        const lenis = /** @type {any} */ (getSmoothScroll(page));
        // Lenis keeps a programmatic glide's target at 0 until its first
        // frame, but marks it running at once.
        expect(lenis.targetScroll).toBe(0);
        lenis.isScrolling = 'smooth';
        expect(scrollPageToTop(page)).toBe(true);
        expect(lenis.resets).toBe(1);
        expect(lenis.scrollToCalls).toEqual([[500, undefined]]);
        expect(page.scrollTop).toBe(0);
    });

    it('a trackpad gesture does not mount Lenis', () => {
        const inner = /** @type {HTMLElement} */ (document.getElementById('home-inner'));
        const nowSpy = vi.spyOn(performance, 'now').mockReturnValue(3e9);
        inner.dispatchEvent(wheel({ deltaY: 2.5, bubbles: true }));
        expect(FakeLenis.created).toHaveLength(0);
        // A mouse wheel after a pause mounts it.
        nowSpy.mockReturnValue(3e9 + 1000);
        inner.dispatchEvent(wheel({ deltaY: 100, wheelDeltaY: -120, bubbles: true }));
        vi.restoreAllMocks();
        expect(FakeLenis.created).toHaveLength(1);
    });

    it('scrollPageToTop also brings native page scrollers back, but not virtual lists', () => {
        document.body.innerHTML = `
            <div data-page="connections" id="conn">
                <div id="clist" data-edge-fade></div>
                <div id="dz" data-scroll-top></div>
                <div id="vlist" data-edge-fade data-virtual-scroll></div>
            </div>`;
        const scrolled = (/** @type {string} */ id) => {
            const el = /** @type {HTMLElement} */ (document.getElementById(id));
            Object.defineProperty(el, 'scrollTop', { configurable: true, get: () => 120, set() {} });
            el.scrollTo = vi.fn();
            return el;
        };
        const list = scrolled('clist');
        const dz = scrolled('dz');
        const virtual = scrolled('vlist');
        expect(scrollPageToTop(document.getElementById('conn'))).toBe(true);
        expect(list.scrollTo).toHaveBeenCalledWith({ top: 0, behavior: 'smooth' });
        expect(dz.scrollTo).toHaveBeenCalledWith({ top: 0, behavior: 'smooth' });
        expect(virtual.scrollTo).not.toHaveBeenCalled();
        expect(FakeLenis.created).toHaveLength(0);
    });

    it('a scrolling key stops every glide in flight and keeps its default action', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        lenis.isScrolling = 'smooth';
        const letter = new KeyboardEvent('keydown', { key: 'a', bubbles: true, cancelable: true });
        document.body.dispatchEvent(letter);
        expect(lenis.resets).toBe(0);
        const pageDown = new KeyboardEvent('keydown', { key: 'PageDown', bubbles: true, cancelable: true });
        document.body.dispatchEvent(pageDown);
        expect(lenis.resets).toBe(1);
        expect(pageDown.defaultPrevented).toBe(false);
        // Grid focus moves across rows on horizontal arrows.
        lenis.isScrolling = 'smooth';
        document.body.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true }));
        expect(lenis.resets).toBe(2);
    });

    it('stopSmoothScrollAround stops only a running glide of the container around a node', () => {
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        const inner = /** @type {HTMLElement} */ (document.getElementById('home-inner'));
        stopSmoothScrollAround(inner);
        const lenis = /** @type {any} */ (ensureSmoothScroll(home));
        stopSmoothScrollAround(inner);
        expect(lenis.resets).toBe(0);
        lenis.isScrolling = 'smooth';
        stopSmoothScrollAround(inner);
        expect(lenis.resets).toBe(1);
        stopSmoothScrollAround(null);
    });

    it('counts a wheel event outside the containers toward the gesture (portaled menu)', () => {
        const plain = /** @type {HTMLElement} */ (document.getElementById('plain'));
        const nowSpy = vi.spyOn(performance, 'now').mockReturnValue(5e9);
        plain.dispatchEvent(wheel({ deltaY: 2.5, bubbles: true }));
        // Whole-number momentum over the page a moment later: still the
        // trackpad gesture that started over the menu.
        nowSpy.mockReturnValue(5e9 + 40);
        const home = /** @type {HTMLElement} */ (document.getElementById('home'));
        home.scrollBy = vi.fn();
        scrollByDelta(home, 3, wheel({ deltaY: 3, wheelDeltaY: -120 }));
        vi.restoreAllMocks();
        expect(home.scrollBy).toHaveBeenCalledWith({ top: 3 });
    });
});
