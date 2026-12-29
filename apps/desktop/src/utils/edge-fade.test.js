// @vitest-environment happy-dom
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { edgeFadeState, updateEdgeFade, observeEdgeFade, refreshEdgeFades, initEdgeFades } from './edge-fade.js';

/**
 * @param {HTMLElement} el
 * @param {{ top: number, height: number, client: number }} m
 */
function metrics(el, m) {
    Object.defineProperty(el, 'scrollTop', { configurable: true, get: () => m.top, set() {} });
    Object.defineProperty(el, 'scrollHeight', { configurable: true, get: () => m.height });
    Object.defineProperty(el, 'clientHeight', { configurable: true, get: () => m.client });
}

/** @type {Array<() => void>} */
let frames = [];
const flushFrames = () => { const f = frames; frames = []; f.forEach((cb) => cb()); };

beforeEach(() => {
    document.body.innerHTML = '';
    frames = [];
    vi.stubGlobal('requestAnimationFrame', (/** @type {() => void} */ cb) => { frames.push(cb); return frames.length; });
    vi.stubGlobal('cancelAnimationFrame', () => {});
});
afterEach(() => vi.unstubAllGlobals());

describe('edgeFadeState', () => {
    it('shows no fade when nothing overflows', () => {
        expect(edgeFadeState(0, 300, 300)).toEqual({ top: false, bottom: false });
        expect(edgeFadeState(0, 301, 300)).toEqual({ top: false, bottom: false });
    });

    it('fades only the edges with content beyond them', () => {
        expect(edgeFadeState(0, 1000, 300)).toEqual({ top: false, bottom: true });
        expect(edgeFadeState(350, 1000, 300)).toEqual({ top: true, bottom: true });
        expect(edgeFadeState(700, 1000, 300)).toEqual({ top: true, bottom: false });
        // Sub-pixel scroll positions at the ends count as the end.
        expect(edgeFadeState(1, 1000, 300)).toEqual({ top: false, bottom: true });
        expect(edgeFadeState(699.4, 1000, 300)).toEqual({ top: true, bottom: false });
    });
});

describe('updateEdgeFade', () => {
    it('toggles fade-top / fade-bottom only when they flip', () => {
        const el = document.createElement('div');
        metrics(el, { top: 0, height: 1000, client: 300 });
        const spy = vi.spyOn(el.classList, 'toggle');
        updateEdgeFade(el);
        expect(el.classList.contains('fade-bottom')).toBe(true);
        expect(el.classList.contains('fade-top')).toBe(false);
        const calls = spy.mock.calls.length;
        updateEdgeFade(el);
        expect(spy.mock.calls.length).toBe(calls);
    });
});

describe('observing', () => {
    it('updates on scroll through one capture listener, once per frame', () => {
        document.body.innerHTML = '<div id="list" data-edge-fade></div>';
        const el = /** @type {HTMLElement} */ (document.getElementById('list'));
        const m = { top: 0, height: 1000, client: 300 };
        metrics(el, m);
        const stop = initEdgeFades();
        flushFrames();
        expect(el.className).toBe('fade-bottom');
        m.top = 400;
        el.dispatchEvent(new Event('scroll'));
        el.dispatchEvent(new Event('scroll'));
        expect(frames.length).toBe(1);
        flushFrames();
        expect(el.classList.contains('fade-top')).toBe(true);
        expect(el.classList.contains('fade-bottom')).toBe(true);
        stop();
    });

    it('picks up a list created later on its first scroll or a page refresh', () => {
        const stop = initEdgeFades();
        flushFrames();
        const page = document.createElement('div');
        page.innerHTML = '<div class="l" data-edge-fade></div>';
        document.body.appendChild(page);
        const el = /** @type {HTMLElement} */ (page.querySelector('.l'));
        metrics(el, { top: 0, height: 900, client: 300 });
        refreshEdgeFades(page);
        flushFrames();
        expect(el.classList.contains('fade-bottom')).toBe(true);
        stop();
    });

    it('cleanup disconnects and clears the classes', () => {
        const el = document.createElement('div');
        el.setAttribute('data-edge-fade', '');
        document.body.appendChild(el);
        metrics(el, { top: 0, height: 900, client: 300 });
        const stop = observeEdgeFade(el);
        expect(observeEdgeFade(el)).toBe(stop); // idempotent
        flushFrames();
        expect(el.classList.contains('fade-bottom')).toBe(true);
        stop();
        expect(el.classList.contains('fade-bottom')).toBe(false);
    });

    it('re-evaluates when the list content changes without a scroll', async () => {
        const el = document.createElement('div');
        el.setAttribute('data-edge-fade', '');
        document.body.appendChild(el);
        const m = { top: 0, height: 300, client: 300 };
        metrics(el, m);
        const stop = observeEdgeFade(el);
        flushFrames();
        expect(el.classList.contains('fade-bottom')).toBe(false);
        m.height = 1200;
        el.appendChild(document.createElement('div'));
        await new Promise((r) => setTimeout(r, 0));
        flushFrames();
        expect(el.classList.contains('fade-bottom')).toBe(true);
        stop();
    });

    it('the init cleanup also stops every list it was observing', async () => {
        document.body.innerHTML = '<div id="list" data-edge-fade></div>';
        const el = /** @type {HTMLElement} */ (document.getElementById('list'));
        const m = { top: 0, height: 1000, client: 300 };
        metrics(el, m);
        const stop = initEdgeFades();
        flushFrames();
        expect(el.classList.contains('fade-bottom')).toBe(true);
        stop();
        expect(el.classList.contains('fade-bottom')).toBe(false);
        el.appendChild(document.createElement('div'));
        await new Promise((r) => setTimeout(r, 0));
        expect(frames.length).toBe(0);
    });

    it('lets go of lists that left the document when a new one is observed', () => {
        const old = document.createElement('div');
        old.setAttribute('data-edge-fade', '');
        document.body.appendChild(old);
        metrics(old, { top: 0, height: 900, client: 300 });
        observeEdgeFade(old);
        flushFrames();
        expect(old.classList.contains('fade-bottom')).toBe(true);
        old.remove();
        const next = document.createElement('div');
        next.setAttribute('data-edge-fade', '');
        document.body.appendChild(next);
        observeEdgeFade(next)();
        flushFrames();
        // The detached list was cleaned up (observers disconnected, classes
        // cleared) instead of being held on to.
        expect(old.classList.contains('fade-bottom')).toBe(false);
    });
    it('lets go of a removed list on the next page refresh, with no new list', () => {
        const old = document.createElement('div');
        old.setAttribute('data-edge-fade', '');
        document.body.appendChild(old);
        metrics(old, { top: 0, height: 900, client: 300 });
        const stop = observeEdgeFade(old);
        flushFrames();
        expect(old.classList.contains('fade-bottom')).toBe(true);
        old.remove();
        refreshEdgeFades(document.body);
        expect(old.classList.contains('fade-bottom')).toBe(false);
        stop();
    });

    it('an old cleanup leaves a newer registration of the same list alone', () => {
        document.body.innerHTML = '<div id="list" data-edge-fade></div>';
        const el = /** @type {HTMLElement} */ (document.getElementById('list'));
        metrics(el, { top: 0, height: 1000, client: 300 });
        const first = observeEdgeFade(el);
        first();
        const second = observeEdgeFade(el);
        flushFrames();
        expect(el.classList.contains('fade-bottom')).toBe(true);
        first();
        expect(el.classList.contains('fade-bottom')).toBe(true);
        expect(observeEdgeFade(el)).toBe(second);
        second();
        flushFrames();
        expect(el.classList.contains('fade-bottom')).toBe(false);
    });
});
