// @vitest-environment happy-dom
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import {
    parseNumericText,
    formatNumericText,
    tweenText,
    cancelTween,
    settleTween,
    stepTweens,
    easeOutCubic,
    TWEEN_DURATION_MS,
    _resetTweensForTest,
    _activeTweenCount,
} from './number-tween.js';

let clock = 0;

/** @param {string} [text] */
function span(text) {
    const el = document.createElement('span');
    if (text !== undefined) el.textContent = text;
    document.body.appendChild(el);
    return el;
}

beforeEach(() => {
    document.body.innerHTML = '';
    clock = 1000;
    _resetTweensForTest({ clock: () => clock });
    vi.stubGlobal('requestAnimationFrame', () => 1);
    vi.stubGlobal('cancelAnimationFrame', () => {});
    vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: false, media: q }));
});
afterEach(() => {
    _resetTweensForTest();
    vi.unstubAllGlobals();
});

describe('parseNumericText', () => {
    it('splits one number from the words around it', () => {
        expect(parseNumericText('123 ms')).toEqual({ prefix: '', value: 123, decimals: 0, suffix: ' ms' });
        expect(parseNumericText('1.25 GB')).toEqual({ prefix: '', value: 1.25, decimals: 2, suffix: ' GB' });
        expect(parseNumericText('Downloaded 3.4 MB')).toEqual({ prefix: 'Downloaded ', value: 3.4, decimals: 1, suffix: ' MB' });
        expect(parseNumericText('.5 KB')).toEqual({ prefix: '', value: 0.5, decimals: 1, suffix: ' KB' });
        expect(parseNumericText('-.25')).toEqual({ prefix: '', value: -0.25, decimals: 2, suffix: '' });
        expect(parseNumericText('-5')).toEqual({ prefix: '', value: -5, decimals: 0, suffix: '' });
    });

    it('rejects text without exactly one number', () => {
        expect(parseNumericText('Timeout')).toBeNull();
        expect(parseNumericText('—')).toBeNull();
        expect(parseNumericText('')).toBeNull();
        expect(parseNumericText('1.2.3')).toBeNull();
        expect(parseNumericText('2 of 10')).toBeNull();
        expect(parseNumericText(null)).toBeNull();
    });

    it('formats with the target shape', () => {
        expect(formatNumericText({ prefix: '', value: 0, decimals: 2, suffix: ' MB' }, 1.234)).toBe('1.23 MB');
    });

    it('eases out', () => {
        expect(easeOutCubic(0)).toBe(0);
        expect(easeOutCubic(1)).toBe(1);
        expect(easeOutCubic(0.5)).toBeGreaterThan(0.5);
    });
});

describe('tweenText', () => {
    it('sets the first value at once (first paint)', () => {
        const el = span('0.00');
        tweenText(el, '12.50');
        expect(el.textContent).toBe('12.50');
        expect(_activeTweenCount()).toBe(0);
    });

    it('glides a number change over ~200ms and lands on the exact text', () => {
        const el = span();
        tweenText(el, '100 ms');
        tweenText(el, '200 ms');
        expect(el.textContent).toBe('100 ms');
        clock += TWEEN_DURATION_MS / 2;
        stepTweens(clock);
        const mid = parseNumericText(el.textContent)?.value ?? 0;
        expect(mid).toBeGreaterThan(150); // eased out: past the halfway value
        expect(mid).toBeLessThan(200);
        expect(el.textContent).toMatch(/^\d+ ms$/);
        clock += TWEEN_DURATION_MS;
        stepTweens(clock);
        expect(el.textContent).toBe('200 ms');
        expect(_activeTweenCount()).toBe(0);
    });

    it('keeps the target decimals on intermediate frames', () => {
        const el = span();
        tweenText(el, '1.00 GB');
        tweenText(el, '2.00 GB');
        clock += 50;
        stepTweens(clock);
        expect(el.textContent).toMatch(/^\d\.\d\d GB$/);
    });

    it('retargets mid-glide from the value on screen', () => {
        const el = span();
        tweenText(el, '0');
        tweenText(el, '100');
        clock += 100;
        stepTweens(clock);
        const shown = Number(el.textContent);
        tweenText(el, '50');
        // No jump back to the old start or ahead to the old target.
        expect(Number(el.textContent)).toBe(shown);
        clock += 1;
        stepTweens(clock);
        expect(Math.abs(Number(el.textContent) - shown)).toBeLessThanOrEqual(2);
        clock += TWEEN_DURATION_MS;
        stepTweens(clock);
        expect(el.textContent).toBe('50');
    });

    it('a newer value equal to the text on screen stops a glide toward an older one', () => {
        const el = span();
        tweenText(el, '30ms');
        tweenText(el, '100ms');
        expect(_activeTweenCount()).toBe(1);
        // Before the first frame a live refresh reports 30ms again.
        tweenText(el, '30ms');
        expect(_activeTweenCount()).toBe(0);
        clock += TWEEN_DURATION_MS;
        stepTweens(clock);
        expect(el.textContent).toBe('30ms');
    });

    it('seeds the start of the next glide from text set while detached', () => {
        const el = document.createElement('span');
        tweenText(el, '100ms');
        expect(el.textContent).toBe('100ms');
        document.body.appendChild(el);
        tweenText(el, '60ms');
        expect(_activeTweenCount()).toBe(1);
    });

    it('does not restart a glide for the same target', () => {
        const el = span();
        tweenText(el, '10');
        tweenText(el, '20');
        clock += 150;
        tweenText(el, '20');
        // The original glide ends at 200ms; a restarted one would still run.
        clock += 50;
        stepTweens(clock);
        expect(el.textContent).toBe('20');
        expect(_activeTweenCount()).toBe(0);
    });

    it('lands a glide at once when motion stops being allowed mid-glide', () => {
        const el = span();
        tweenText(el, '10');
        tweenText(el, '90');
        clock += 50;
        stepTweens(clock);
        expect(el.textContent).not.toBe('90');
        vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: q.includes('reduce'), media: q }));
        clock += 1;
        stepTweens(clock);
        expect(el.textContent).toBe('90');
        expect(_activeTweenCount()).toBe(0);
    });

    it('the same target while hidden lands at once instead of leaving the glide running', () => {
        const el = span();
        tweenText(el, '100');
        tweenText(el, '200');
        clock += 50;
        stepTweens(clock);
        const visibility = vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden');
        tweenText(el, '200');
        visibility.mockRestore();
        expect(el.textContent).toBe('200');
        expect(_activeTweenCount()).toBe(0);
    });

    it('settleTween lands a glide on its final text (read before a save)', () => {
        const el = span();
        tweenText(el, '30ms');
        tweenText(el, '650ms');
        clock += 100;
        stepTweens(clock);
        expect(el.textContent).not.toBe('650ms');
        settleTween(el);
        expect(el.textContent).toBe('650ms');
        expect(_activeTweenCount()).toBe(0);
        settleTween(el);
        settleTween(null);
        expect(el.textContent).toBe('650ms');
    });

    it('sets non-numeric text at once and stops the glide', () => {
        const el = span();
        tweenText(el, '80 ms');
        tweenText(el, '120 ms');
        tweenText(el, 'Timeout');
        expect(el.textContent).toBe('Timeout');
        expect(_activeTweenCount()).toBe(0);
        tweenText(el, '90 ms');
        expect(el.textContent).toBe('90 ms');
    });

    it('jumps on a unit change, in the text or in the caller key', () => {
        const el = span();
        tweenText(el, '980 KB');
        tweenText(el, '1.02 MB');
        expect(el.textContent).toBe('1.02 MB');
        const v = span();
        tweenText(v, '980', { key: 'KB/s' });
        tweenText(v, '1.02', { key: 'MB/s' });
        expect(v.textContent).toBe('1.02');
        expect(_activeTweenCount()).toBe(0);
        tweenText(v, '2.04', { key: 'MB/s' });
        expect(_activeTweenCount()).toBe(1);
    });

    it('jumpDown: a running total glides up but drops at once (reset)', () => {
        const el = span();
        tweenText(el, '900 B', { jumpDown: true });
        tweenText(el, '950 B', { jumpDown: true });
        expect(_activeTweenCount()).toBe(1);
        clock += TWEEN_DURATION_MS;
        stepTweens(clock);
        tweenText(el, '0 B', { jumpDown: true });
        expect(el.textContent).toBe('0 B');
        expect(_activeTweenCount()).toBe(0);
        // Without the option a drop still glides.
        const v = span();
        tweenText(v, '900 B');
        tweenText(v, '0 B');
        expect(_activeTweenCount()).toBe(1);
    });

    it('yields to anyone else writing the element', () => {
        const el = span();
        tweenText(el, '10');
        tweenText(el, '90');
        el.textContent = 'Loading';
        clock += 50;
        stepTweens(clock);
        expect(el.textContent).toBe('Loading');
        expect(_activeTweenCount()).toBe(0);
        // The next value after an outside write is a fresh start, not a glide from "Loading".
        tweenText(el, '40');
        expect(el.textContent).toBe('40');
    });

    it('skips the glide under reduced motion, when detached, and after cancelTween', () => {
        vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: q.includes('reduce'), media: q }));
        const el = span();
        tweenText(el, '1');
        tweenText(el, '2');
        expect(el.textContent).toBe('2');
        vi.stubGlobal('matchMedia', (/** @type {string} */ q) => ({ matches: false, media: q }));

        const detached = document.createElement('span');
        tweenText(detached, '1');
        tweenText(detached, '5');
        expect(detached.textContent).toBe('5');

        const c = span();
        tweenText(c, '1');
        tweenText(c, '9');
        cancelTween(c);
        expect(_activeTweenCount()).toBe(0);
        tweenText(null, '3');
    });

    it('drops a glide whose element was removed', () => {
        const el = span();
        tweenText(el, '1');
        tweenText(el, '9');
        el.remove();
        clock += 50;
        stepTweens(clock);
        expect(_activeTweenCount()).toBe(0);
    });

    it('writes through the existing text node (no child-list churn)', () => {
        const el = span();
        tweenText(el, '10');
        const node = el.firstChild;
        tweenText(el, '20');
        clock += 300;
        stepTweens(clock);
        expect(el.firstChild).toBe(node);
        expect(el.textContent).toBe('20');
    });
});
