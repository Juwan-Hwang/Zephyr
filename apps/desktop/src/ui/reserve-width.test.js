import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { reserveLabelWidth, setReservedLabel, holdWidth, holdWidthSoon, releaseWidth } from './reserve-width.js';

/** No layout in the test DOM: a box 8px per character, or `hidden` (0). */
function fakeLayout(el, { hidden = false } = {}) {
    el.getBoundingClientRect = () => /** @type {DOMRect} */ ({ width: hidden ? 0 : (el.textContent || '').length * 8 });
}

describe('reserveLabelWidth', () => {
    /** @type {HTMLElement} */
    let slot;
    beforeEach(() => {
        document.body.innerHTML = '<button><svg></svg><span id="s">Pause</span></button>';
        slot = /** @type {HTMLElement} */ (document.getElementById('s'));
        fakeLayout(slot);
    });

    it('holds the widest label and keeps the current text', () => {
        expect(reserveLabelWidth(slot, ['Pause', 'Resume'])).toBe(48);
        expect(slot.style.minWidth).toBe('48px');
        expect(slot.textContent).toBe('Pause');
        expect(slot.classList.contains('label-reserve')).toBe(true);
    });

    it('re-measures from scratch (a language change can shrink it)', () => {
        reserveLabelWidth(slot, ['Pause', 'Resume playback']);
        reserveLabelWidth(slot, ['Pause', 'Go']);
        expect(slot.style.minWidth).toBe('40px');
    });

    it('keeps an earlier reservation while the slot is not rendered', () => {
        reserveLabelWidth(slot, ['Pause', 'Resume']);
        fakeLayout(slot, { hidden: true });
        expect(reserveLabelWidth(slot, ['Pause', 'Resume'])).toBe(0);
        expect(slot.style.minWidth).toBe('48px');
    });

    it('keeps an earlier reservation while the header folds the label to 1px', () => {
        reserveLabelWidth(slot, ['Pause', 'Resume']);
        slot.getBoundingClientRect = () => /** @type {DOMRect} */ ({ width: 1 });
        reserveLabelWidth(slot, ['Pause', 'Resume']);
        expect(slot.style.minWidth).toBe('48px');
    });

    it('measures the settled width while an entrance scale is still applied', () => {
        // Drawn at .96 of its size; offsetWidth is the untransformed layout width.
        slot.getBoundingClientRect = () => /** @type {DOMRect} */ ({ width: (slot.textContent || '').length * 8 * 0.96 });
        Object.defineProperty(slot, 'offsetWidth', { configurable: true, get: () => (slot.textContent || '').length * 8 });
        expect(reserveLabelWidth(slot, ['Pause', 'Resume'])).toBe(48);
        expect(slot.style.minWidth).toBe('48px');
    });

    it('leaves a slot that is not rendered alone', () => {
        fakeLayout(slot, { hidden: true });
        expect(reserveLabelWidth(slot, ['Pause', 'Resume'])).toBe(0);
        expect(slot.style.minWidth).toBe('');
        expect(slot.classList.contains('label-reserve')).toBe(false);
    });

    it('ignores a missing slot', () => {
        expect(reserveLabelWidth(null, ['a'])).toBe(0);
    });
});

describe('setReservedLabel', () => {
    it('swaps the text at the reserved width, counting the new text too', () => {
        document.body.innerHTML = '<button id="b">Copy</button>';
        const b = /** @type {HTMLElement} */ (document.getElementById('b'));
        fakeLayout(b);
        setReservedLabel(b, 'Copied', ['Copy']);
        expect(b.textContent).toBe('Copied');
        expect(b.style.minWidth).toBe('48px');
        setReservedLabel(b, 'Copy', ['Copy', 'Copied']);
        expect(b.textContent).toBe('Copy');
        expect(b.style.minWidth).toBe('48px');
    });
});

describe('holdWidth / releaseWidth', () => {
    it('only grows while held, and lets go on release', () => {
        document.body.innerHTML = '<button id="b">Test Latency</button>';
        const b = /** @type {HTMLElement} */ (document.getElementById('b'));
        fakeLayout(b);
        holdWidth(b);
        expect(b.style.minWidth).toBe('96px');
        b.textContent = '1/50';
        holdWidth(b);
        expect(b.style.minWidth).toBe('96px');
        b.textContent = 'Testing 12/150';
        holdWidth(b);
        expect(b.style.minWidth).toBe('112px');
        releaseWidth(b);
        expect(b.style.minWidth).toBe('');
    });

    it('holdWidthSoon measures once per frame, and release drops a pending one', () => {
        /** @type {FrameRequestCallback[]} */
        const frames = [];
        const raf = vi.spyOn(globalThis, 'requestAnimationFrame').mockImplementation((cb) => frames.push(cb));
        const caf = vi.spyOn(globalThis, 'cancelAnimationFrame').mockImplementation((id) => { frames[id - 1] = () => {}; });
        try {
            document.body.innerHTML = '<button id="b">1/50</button>';
            const b = /** @type {HTMLElement} */ (document.getElementById('b'));
            let reads = 0;
            b.getBoundingClientRect = () => { reads += 1; return /** @type {DOMRect} */ ({ width: (b.textContent || '').length * 8 }); };
            for (let i = 1; i <= 12; i++) { b.textContent = `${i}/50`; holdWidthSoon(b); }
            expect(reads).toBe(0);
            expect(frames).toHaveLength(1);
            frames[0](0);
            expect(reads).toBe(1);
            expect(b.style.minWidth).toBe('40px');
            holdWidthSoon(b);
            releaseWidth(b);
            frames[1](0);
            expect(b.style.minWidth).toBe('');
        } finally {
            raf.mockRestore();
            caf.mockRestore();
        }
    });
});

describe('under --ui-scale (body is transformed)', () => {
    afterEach(() => document.documentElement.style.removeProperty('--ui-scale'));

    /** The rectangle is in screen pixels: 8px per character times the scale. */
    function scaledLayout(/** @type {HTMLElement} */ el, /** @type {number} */ scale) {
        el.getBoundingClientRect = () => /** @type {DOMRect} */ ({ width: (el.textContent || '').length * 8 * scale });
    }

    it('reserves layout pixels, not screen pixels', () => {
        document.documentElement.style.setProperty('--ui-scale', '1.5');
        document.body.innerHTML = '<span id="s">Pause</span>';
        const slot = /** @type {HTMLElement} */ (document.getElementById('s'));
        scaledLayout(slot, 1.5);
        expect(reserveLabelWidth(slot, ['Pause', 'Resume'])).toBe(48);
        expect(slot.style.minWidth).toBe('48px');
    });

    it('a held label that fits does not grow on every update', () => {
        document.documentElement.style.setProperty('--ui-scale', '1.25');
        document.body.innerHTML = '<button id="b">Stop · 1/50</button>';
        const b = /** @type {HTMLElement} */ (document.getElementById('b'));
        // A box at least as wide as its min-width, like a real one.
        b.getBoundingClientRect = () => /** @type {DOMRect} */ ({
            width: Math.max((b.textContent || '').length * 8, parseFloat(b.style.minWidth) || 0) * 1.25,
        });
        holdWidth(b);
        const first = b.style.minWidth;
        for (let i = 2; i < 10; i++) { b.textContent = `Stop · ${i}/50`; holdWidth(b); }
        expect(b.style.minWidth).toBe(first);
        expect(first).toBe('88px');
    });
});
