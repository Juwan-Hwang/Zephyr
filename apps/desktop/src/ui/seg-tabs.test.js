import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import { resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { syncSegTabs, initSegTabs } from './seg-tabs.js';

const SRC = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const css = readFileSync(resolve(SRC, 'styles.css'), 'utf8');

/** jsdom has no layout: give each tab a fixed box. */
function fakeLayout(track) {
    [...track.querySelectorAll('.seg-tab')].forEach((tab, i) => {
        Object.defineProperty(tab, 'offsetWidth', { configurable: true, get: () => 40 + i * 10 });
        Object.defineProperty(tab, 'offsetLeft', { configurable: true, get: () => 3 + i * 60 });
    });
}

describe('syncSegTabs', () => {
    beforeEach(() => {
        document.body.innerHTML = `<div class="seg-tabs" id="t" role="tablist">
            <button class="seg-tab active" aria-selected="true">A</button>
            <button class="seg-tab" aria-selected="false">BB</button>
            <button class="seg-tab" aria-selected="false">CCC</button>
        </div>`;
    });

    it('adds one thumb under the selected tab', () => {
        const t = document.getElementById('t');
        fakeLayout(t);
        syncSegTabs(t);
        syncSegTabs(t);
        const thumbs = t.querySelectorAll(':scope > .seg-thumb');
        expect(thumbs.length).toBe(1);
        expect(thumbs[0].getAttribute('aria-hidden')).toBe('true');
        expect(t.classList.contains('has-thumb')).toBe(true);
        expect(thumbs[0].style.width).toBe('40px');
        expect(thumbs[0].style.transform).toBe('translateX(3px)');
    });

    it('follows aria-checked radios too', () => {
        document.body.innerHTML = `<div class="seg-tabs" id="t" role="radiogroup">
            <button class="seg-tab" role="radio" aria-checked="false">A</button>
            <button class="seg-tab" role="radio" aria-checked="true">B</button>
        </div>`;
        const t = document.getElementById('t');
        fakeLayout(t);
        syncSegTabs(t);
        expect(t.querySelector('.seg-thumb').style.transform).toBe('translateX(63px)');
        expect(t.querySelector('.seg-thumb').style.width).toBe('50px');
    });

    it('hides the thumb when nothing is selected', () => {
        const t = document.getElementById('t');
        t.querySelector('.active').classList.remove('active');
        t.querySelector('[aria-selected="true"]').setAttribute('aria-selected', 'false');
        fakeLayout(t);
        syncSegTabs(t);
        expect(t.querySelector('.seg-thumb').classList.contains('is-hidden')).toBe(true);
    });
});

describe('initSegTabs', () => {
    let stop;
    beforeEach(() => {
        vi.stubGlobal('requestAnimationFrame', (cb) => setTimeout(cb, 0));
    });
    afterEach(() => {
        stop?.();
        vi.unstubAllGlobals();
    });

    it('moves the thumb when a module switches the active class', async () => {
        document.body.innerHTML = `<div class="seg-tabs" id="t">
            <button class="seg-tab active">A</button><button class="seg-tab">B</button>
        </div>`;
        const t = document.getElementById('t');
        fakeLayout(t);
        stop = initSegTabs(document.body);
        await new Promise((r) => setTimeout(r, 5));
        expect(t.querySelector('.seg-thumb').style.transform).toBe('translateX(3px)');
        const [a, b] = t.querySelectorAll('.seg-tab');
        a.classList.remove('active');
        b.classList.add('active');
        await new Promise((r) => setTimeout(r, 5));
        expect(t.querySelector('.seg-thumb').style.transform).toBe('translateX(63px)');
    });

    it('still slides when a label is rewritten in the same frame as the selection moves', async () => {
        document.body.innerHTML = `<div class="seg-tabs" id="t">
            <button class="seg-tab active">A</button><button class="seg-tab">B<span id="n"> · 1</span></button>
        </div>`;
        const t = document.getElementById('t');
        fakeLayout(t);
        stop = initSegTabs(document.body);
        await new Promise((r) => setTimeout(r, 5));
        const thumb = t.querySelector('.seg-thumb');
        // Every style the thumb passes through: a jump would set transition: none.
        /** @type {string[]} */
        const styles = [];
        const mo = new MutationObserver((rs) => rs.forEach((r) => styles.push(r.oldValue || '')));
        mo.observe(thumb, { attributes: true, attributeFilter: ['style'], attributeOldValue: true });
        const [a, b] = t.querySelectorAll('.seg-tab');
        a.classList.remove('active');
        b.classList.add('active');
        document.getElementById('n').textContent = ' · 2';
        await new Promise((r) => setTimeout(r, 5));
        mo.disconnect();
        styles.push(thumb.getAttribute('style') || '');
        expect(thumb.style.transform).toBe('translateX(63px)');
        expect(styles.some((v) => /transition:\s*none/.test(v))).toBe(false);
    });

    it('gives tracks rendered later a thumb', async () => {
        document.body.innerHTML = '<div id="host"></div>';
        stop = initSegTabs(document.body);
        document.getElementById('host').innerHTML = '<div class="seg-tabs"><button class="seg-tab active">A</button></div>';
        await new Promise((r) => setTimeout(r, 5));
        expect(document.querySelectorAll('.seg-tabs > .seg-thumb').length).toBe(1);
    });
});

describe('initSegTabs lets go of removed tracks', () => {
    let stop;
    /** @type {Set<Element>} */
    let observed;
    beforeEach(() => {
        observed = new Set();
        vi.stubGlobal('requestAnimationFrame', (cb) => setTimeout(cb, 0));
        vi.stubGlobal('ResizeObserver', class {
            observe(/** @type {Element} */ el) { observed.add(el); }
            unobserve(/** @type {Element} */ el) { observed.delete(el); }
            disconnect() { observed.clear(); }
        });
    });
    afterEach(() => {
        stop?.();
        vi.unstubAllGlobals();
    });

    it('unobserves a closed dialog\'s track and picks it up again when re-inserted', async () => {
        document.body.innerHTML = '<div id="host"></div>';
        stop = initSegTabs(document.body);
        const host = /** @type {HTMLElement} */ (document.getElementById('host'));
        const dialog = document.createElement('div');
        dialog.innerHTML = '<div class="seg-tabs"><button class="seg-tab active">A</button></div>';
        const track = /** @type {Element} */ (dialog.querySelector('.seg-tabs'));
        host.append(dialog);
        await new Promise((r) => setTimeout(r, 5));
        expect(observed.has(track)).toBe(true);
        dialog.remove();
        await new Promise((r) => setTimeout(r, 5));
        expect(observed.has(track)).toBe(false);
        host.append(dialog);
        await new Promise((r) => setTimeout(r, 5));
        expect(observed.has(track)).toBe(true);
    });
});

describe('segmented controls share one look', () => {
    it('tracks and thumbs are pills at the 32px control height', () => {
        expect(css).toMatch(/\.seg-control,\s*\.seg-tabs \{[^}]*height: 2rem;[^}]*border-radius: var\(--radius-full\)/);
        expect(css).toMatch(/\.seg-thumb \{[^}]*border-radius: var\(--radius-full\)/);
    });
    it('selected segments use the same weight in both kinds', () => {
        expect(css).toMatch(/\.seg-btn\[aria-pressed="true"\], \.seg-tab:is\(\.active, \[aria-selected="true"\], \[aria-checked="true"\]\) \{ font-weight: 600; \}/);
    });
});
