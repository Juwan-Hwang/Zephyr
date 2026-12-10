// @ts-check
/**
 * Shared SVG icon strings used across UI modules.
 * Centralized to avoid repetition and ensure consistency.
 */

export const SVG_ICONS = {
    // One loading spinner everywhere: an open arc, .9s per turn (styles.css: .animate-spin).
    loading: `<svg class="animate-spin h-3 w-3 text-accent/50 inline-block" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" aria-hidden="true"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg>`,
    loadingSmall: '<svg class="animate-spin w-3 h-3 text-accent" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" aria-hidden="true"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg>',
    loadingSmall2: '<svg class="animate-spin w-3.5 h-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" aria-hidden="true"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg>',
    plus: '<svg class="w-3 h-3" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 5v14m-7-7h14"/></svg>',
    arrowUp: '<svg class="w-3.5 h-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 19V5M5 12l7-7 7 7"/></svg>',
    arrowDown: '<svg class="w-3.5 h-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 5v14M19 12l-7 7-7-7"/></svg>',
    trash: '<svg class="w-3.5 h-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M3 6h18"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/></svg>',
    refresh: '<svg class="w-3.5 h-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/></svg>',
    externalLink: '<svg class="w-12 h-12 opacity-20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/><polyline points="15 3 21 3 21 9"/><line x1="10" y1="14" x2="21" y2="3"/></svg>',
collapseArrow: '<svg class="w-3 h-3 text-[var(--text-muted)] transition-transform duration-[var(--zephyr-time-micro)] ease-[var(--motion-ease-out)] collapse-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="6 9 12 15 18 9"></polyline></svg>',
collapseArrowSmall: '<svg class="w-2.5 h-2.5 text-[var(--text-muted)] transition-transform duration-[var(--zephyr-time-micro)] ease-[var(--motion-ease-out)] collapse-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="6 9 12 15 18 9"></polyline></svg>',
    clipboard: '<svg class="w-3.5 h-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"/><rect x="8" y="2" width="8" height="4" rx="1" ry="1"/></svg>',
};

const SVG_NS = 'http://www.w3.org/2000/svg';

/**
 * Parse static SVG markup (one of the constants in this module) into a node,
 * without an HTML sink.
 * @param {string} markup - A complete <svg>…</svg> string.
 * @returns {SVGElement}
 */
export function svgElement(markup) {
    const doc = new DOMParser().parseFromString(markup.includes('xmlns=') ? markup : markup.replace('<svg', `<svg xmlns="${SVG_NS}"`), 'image/svg+xml');
    return /** @type {SVGElement} */ (/** @type {unknown} */ (document.importNode(doc.documentElement, true)));
}

/**
 * Replace the children of an existing <svg> with static inner markup.
 * @param {Element} svg
 * @param {string} inner - Inner SVG markup (paths, rects…).
 */
export function setSvgContent(svg, inner) {
    const parsed = svgElement(`<svg>${inner}</svg>`);
    svg.replaceChildren(...parsed.childNodes);
}

/** Inner markup of the filled pause / play glyphs (24×24, fill="currentColor"). */
export const PAUSE_GLYPH = '<rect x="6" y="5" width="4" height="14" rx="1"/><rect x="14" y="5" width="4" height="14" rx="1"/>';
export const PLAY_GLYPH = '<path d="M8 5.5v13a1 1 0 0 0 1.5.86l10.5-6.5a1 1 0 0 0 0-1.72L9.5 4.64A1 1 0 0 0 8 5.5z"/>';

/**
 * Pause / Resume buttons (Connections, Logs): the glyph shows what a click
 * does, play while paused and pause while live.
 * @param {Element | null | undefined} icon - The button's <svg>.
 * @param {boolean} paused
 */
export function setPauseGlyph(icon, paused) {
    if (!icon) return;
    setSvgContent(icon, paused ? PLAY_GLYPH : PAUSE_GLYPH);
}
