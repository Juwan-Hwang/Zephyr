import { describe, it, expect, beforeEach } from 'vitest';
import { readFileSync } from 'node:fs';
import { resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { selectSegment } from './seg-control.js';

const SRC = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const html = readFileSync(resolve(SRC, 'index.html'), 'utf8');
const css = readFileSync(resolve(SRC, 'styles.css'), 'utf8');

describe('selectSegment', () => {
    beforeEach(() => {
        document.body.innerHTML = `<div class="seg-control" id="c">
            <div class="seg-thumb"></div>
            <button class="seg-btn"></button><button class="seg-btn"></button><button class="seg-btn"></button>
        </div>`;
    });

    it('moves the thumb and presses exactly one button', () => {
        const c = document.getElementById('c');
        selectSegment(c, 2);
        const pressed = [...c.querySelectorAll('.seg-btn')].map((b) => b.getAttribute('aria-pressed'));
        expect(pressed).toEqual(['false', 'false', 'true']);
        expect(c.querySelector('.seg-thumb').style.transform).toContain('200%');
        selectSegment(c, 0);
        expect(c.querySelector('.seg-thumb').style.transform).toBe('');
    });

    it('hides the thumb for an unknown value', () => {
        const c = document.getElementById('c');
        selectSegment(c, -1);
        expect(c.querySelector('.seg-thumb').classList.contains('is-hidden')).toBe(true);
        expect(c.querySelectorAll('[aria-pressed="true"]').length).toBe(0);
    });
});

describe('settings segmented controls share one implementation', () => {
    const doc = new DOMParser().parseFromString(html, 'text/html');
    const ids = ['setting-theme-mode-container', 'setting-ui-scale-container', 'setting-home-mode-container'];

    it.each(ids)('%s is a .seg-control with a .seg-thumb and .seg-btn buttons', (id) => {
        const el = doc.getElementById(id);
        expect(el).not.toBeNull();
        expect(el.classList.contains('seg-control')).toBe(true);
        expect(el.querySelectorAll(':scope > .seg-thumb').length).toBe(1);
        const btns = el.querySelectorAll(':scope > button');
        expect(btns.length).toBeGreaterThan(1);
        btns.forEach((b) => expect(b.classList.contains('seg-btn')).toBe(true));
        expect(el.getAttribute('style')).toContain(`--seg-count: ${btns.length}`);
    });

    it('no control paints its own selected state or radius', () => {
        expect(css).not.toMatch(/\.seg-item\b/);
        for (const id of ids) {
            const el = doc.getElementById(id);
            el.querySelectorAll('*').forEach((n) => expect(n.className).not.toMatch(/rounded-|bg-\[|shadow-/));
        }
    });

    it('labels sit on the thumb centre line: no per-control line height overrides .seg-btn', () => {
        // .seg-btn is a block box whose line height must equal its inner height
        // (2rem track - 2px track border - 6px padding - 2px button border).
        const rule = css.match(/^\.seg-btn \{[^}]*\}/m);
        expect(rule).not.toBeNull();
        expect(rule[0]).toMatch(/line-height:\s*22px;/);
        expect(css).toMatch(/\.seg-control,\s*\.seg-tabs \{[^}]*height:\s*2rem;[^}]*padding:\s*3px;/);
        // A stale selector for the theme / home buttons once set 26px (sized for
        // the old 36px track) and dropped their labels below centre.
        expect(css).not.toMatch(/button\[data-(theme|home)-mode\]/);
        // macOS keeps its 2px top-padding nudge, so its line box is 20px.
        expect(css).toMatch(/html\.is-mac \.seg-btn \{ line-height: 20px; \}/);
    });

    it('UI Scale percentages drop the side padding, so a squeezed control never truncates them', () => {
        expect(css).toMatch(/^\.seg-btn\.ui-scale-btn \{ padding-inline: 0; \}/m);
    });

    it('focusing the Logs search never wraps it: the basis stays 208px, only max-width grows', () => {
        expect(css).toMatch(/^\.search-field\.log-search \{[^}]*flex: 1000 1 208px;[^}]*max-width: 208px;/m);
        expect(css).toMatch(/^\.search-field\.log-search:focus-within \{ max-width: 288px; \}/m);
        expect(css).not.toMatch(/log-search[^{]*:focus-within \{[^}]*(?<![\w-])width:/);
    });

    it('the Connections header group may shrink, so the search gives up width before the buttons overflow', () => {
        // Overrides the shared `[data-page] > header > * { flex-shrink: 0; }`.
        expect(css).toMatch(/^\[data-page\] > header > \.conn-actions \{ flex-shrink: 1; min-width: 0; \}/m);
        // The search shrinks, but keeps a floor so ui/header-fit.js still goes icon-only.
        expect(css).toMatch(/^\.search-field\.conn-search \{[^}]*flex-shrink: 1;[^}]*min-width: 160px;/m);
        // Once icon-only, the floor goes away so Pause stays inside the page (720px at 150%).
        expect(css).toMatch(/^header\.is-compact \.search-field\.conn-search \{ min-width: 0; \}/m);
    });

    it('reduced motion stops the Connections / Logs search width animation', () => {
        // Exact selector list: a suffix scoped to some other class must not pass.
        expect(css).toMatch(/@media \(prefers-reduced-motion: reduce\) \{ \.search-field, \.search-field:is\(\.conn-search, \.log-search\) \{ transition: none; \} \}/);
    });
});
