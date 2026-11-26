import { describe, it, expect, vi } from 'vitest';
import { initNavTooltips, NAV_TOOLTIP_HOVER_DELAY } from './nav-tooltip.js';

describe('navigation tooltip resize', () => {
    it.each([false, true])('keeps a resize refresh unless Escape dismisses it (%s)', async (escape) => {
        vi.useFakeTimers();
        document.documentElement.classList.remove('sidebar-expanded');
        document.body.innerHTML = '<nav id="sidebar-nav"><button class="nav-btn" aria-label="Home">H</button></nav>';
        const stop = initNavTooltips();
        try {
            document.querySelector('.nav-btn').dispatchEvent(new Event('pointerover', { bubbles: true }));
            await vi.advanceTimersByTimeAsync(NAV_TOOLTIP_HOVER_DELAY);
            expect(document.getElementById('nav-tooltip').classList.contains('is-visible')).toBe(true);
            window.dispatchEvent(new Event('resize'));
            if (escape) document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
            await vi.advanceTimersByTimeAsync(0);
            expect(document.getElementById('nav-tooltip').classList.contains('is-visible')).toBe(!escape);
        } finally { stop(); vi.clearAllTimers(); vi.useRealTimers(); document.body.innerHTML = ''; }
    });
});
