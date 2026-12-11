// @ts-check
/**
 * Sliding thumb for segmented tabs (`.seg-tabs` > `.seg-tab`).
 *
 * The settings controls (`.seg-control`, ui/seg-control.js) and the page /
 * dialog tabs (logs, connections, rule library, log export, speed test,
 * tunnel protocol) are one design: a pill track with a raised pill thumb that
 * slides to the selected segment. `.seg-control` has equal columns, so CSS
 * alone can place its thumb. `.seg-tabs` are as wide as their labels, so this
 * module measures the selected tab and moves the thumb there.
 *
 * Modules keep selecting tabs the way they always did (an `active` class,
 * `aria-selected` or `aria-checked`): one observer on the document notices the
 * change and moves the thumb, so no call site needs to know about it, and tabs
 * rendered later (dialogs, re-rendered pages) get a thumb on their own.
 *
 * The selected label is bolder than the others. Each tab reserves the width of
 * its bold label (`min-width`), so selecting one never shifts its neighbours
 * or moves the target under a sliding thumb.
 *
 * @module ui/seg-tabs
 */

import { layoutWidth } from './reserve-width.js';

const SELECTED = '.seg-tab.active, .seg-tab[aria-selected="true"], .seg-tab[aria-checked="true"]';
const SELECTED_WEIGHT = '600';

/** Tracks the current ResizeObserver watches. @type {WeakSet<Element>} */
let known = new WeakSet();
/**
 * Tracks to sync next frame. `animate`: a selection moved (slide to it);
 * `remeasure`: a label or the size changed (measure the tabs again). Both can
 * land in one frame (a poll rewriting a count while a tab is clicked): the
 * thumb then still slides, to the remeasured tab.
 * @type {Map<HTMLElement, { animate: boolean, remeasure: boolean }>}
 */
const pending = new Map();
let frame = 0;
/** @type {ResizeObserver | null} */
let resizeObserver = null;

/**
 * @param {HTMLElement} track
 * @returns {HTMLElement[]}
 */
function tabsOf(track) {
    return /** @type {HTMLElement[]} */ (Array.from(track.children).filter((el) => el.classList.contains('seg-tab')));
}

/**
 * Reserve each tab's bold width so the selected weight never changes layout.
 * @param {HTMLElement[]} tabs
 */
function reserveBoldWidth(tabs) {
    for (const tab of tabs) {
        const reserved = tab.style.minWidth;
        tab.style.minWidth = '';
        if (tab.classList.contains('flex-1')) continue; // stretched tabs already share the track evenly
        const prev = tab.style.fontWeight;
        tab.style.fontWeight = SELECTED_WEIGHT;
        const bold = layoutWidth(tab); // layout px, not the --ui-scale'd rectangle
        tab.style.fontWeight = prev;
        // Hidden (no layout): keep the last reservation, so the first frame
        // it is shown again already has it.
        tab.style.minWidth = bold > 0 ? `${Math.ceil(bold)}px` : reserved;
    }
}

/**
 * Place the track's thumb under its selected tab.
 * @param {HTMLElement} track - A `.seg-tabs` element.
 * @param {{ animate?: boolean, remeasure?: boolean }} [opts] - `animate: false`
 *   jumps without sliding (first placement, a track that just became visible,
 *   a resize). `remeasure` (default: when not animating) reserves the tabs'
 *   bold widths again.
 */
export function syncSegTabs(track, { animate = true, remeasure = !animate } = {}) {
    let thumb = /** @type {HTMLElement | null} */ (track.querySelector(':scope > .seg-thumb'));
    if (!thumb) {
        thumb = document.createElement('span');
        thumb.className = 'seg-thumb';
        thumb.setAttribute('aria-hidden', 'true');
        track.prepend(thumb);
        track.classList.add('has-thumb');
        animate = false;
    }
    const tabs = tabsOf(track);
    if (remeasure || !animate) reserveBoldWidth(tabs);
    const selected = /** @type {HTMLElement | null} */ (tabs.find((t) => t.matches(SELECTED)) || null);
    if (!selected || selected.offsetWidth === 0) {
        thumb.classList.add('is-hidden');
        return;
    }
    const wasHidden = thumb.classList.contains('is-hidden');
    if (!animate || wasHidden) thumb.style.transition = 'none';
    thumb.classList.remove('is-hidden');
    thumb.style.width = `${selected.offsetWidth}px`;
    thumb.style.transform = `translateX(${selected.offsetLeft}px)`;
    if (thumb.style.transition) {
        void thumb.offsetWidth; // commit the jump before transitions come back
        thumb.style.transition = '';
    }
}

/**
 * Stop watching a track that left the document (a closed dialog, a page that
 * re-rendered): the ResizeObserver would otherwise keep it, and everything
 * inside it, alive. Re-inserted later, it is picked up again as new.
 * @param {HTMLElement} track
 */
function forget(track) {
    resizeObserver?.unobserve(track);
    known.delete(track);
    pending.delete(track);
}

/** @param {HTMLElement} track @param {boolean} animate */
function schedule(track, animate) {
    const prev = pending.get(track);
    pending.set(track, {
        animate: (prev?.animate ?? false) || animate,
        remeasure: (prev?.remeasure ?? false) || !animate,
    });
    if (frame) return;
    frame = requestAnimationFrame(() => {
        frame = 0;
        const tracks = Array.from(pending);
        pending.clear();
        for (const [t, want] of tracks) {
            if (!t.isConnected) { forget(t); continue; }
            const first = !known.has(t);
            if (first) {
                known.add(t);
                resizeObserver?.observe(t);
            }
            syncSegTabs(t, { animate: want.animate && !first, remeasure: first || want.remeasure });
        }
    });
}

/**
 * The `.seg-tabs` tracks in `n` (itself included). A leaf (a log line's text,
 * a table cell) is answered without a subtree scan: list pages add and drop
 * such nodes constantly.
 * @param {HTMLElement} n
 * @returns {HTMLElement[]}
 */
function tracksIn(n) {
    if (n.matches('.seg-tabs')) return [n];
    if (!n.firstElementChild) return [];
    return /** @type {HTMLElement[]} */ (Array.from(n.querySelectorAll('.seg-tabs')));
}

/**
 * Give every `.seg-tabs` track under `root`, now and later, a sliding thumb.
 * @param {HTMLElement} [root]
 * @returns {() => void} Stops observing.
 */
export function initSegTabs(root = document.body) {
    resizeObserver = typeof ResizeObserver === 'function'
        ? new ResizeObserver((entries) => entries.forEach((e) => schedule(/** @type {HTMLElement} */ (e.target), false)))
        : null;
    // tracksIn() includes `root` itself when it is a track.
    tracksIn(root).forEach((t) => schedule(t, false));
    const mo = new MutationObserver((records) => {
        for (const r of records) {
            const target = r.target instanceof Element ? r.target : r.target.parentElement;
            if (!target || target.classList.contains('seg-thumb')) continue;
            if (r.type === 'childList') {
                r.removedNodes.forEach((n) => {
                    if (!(n instanceof HTMLElement) || n.isConnected) return;
                    tracksIn(n).forEach((t) => forget(t));
                });
                r.addedNodes.forEach((n) => {
                    if (!(n instanceof HTMLElement)) return;
                    tracksIn(n).forEach((t) => schedule(t, false));
                });
            }
            const track = /** @type {HTMLElement | null} */ (target.closest('.seg-tabs'));
            if (track) schedule(track, r.type === 'attributes');
        }
    });
    mo.observe(root, {
        subtree: true,
        childList: true,
        characterData: true,
        attributes: true,
        attributeFilter: ['class', 'aria-selected', 'aria-checked'],
    });
    return () => {
        mo.disconnect();
        resizeObserver?.disconnect();
        resizeObserver = null;
        // Nothing is watched any more: a later init must observe every track
        // again, those still in the document included.
        known = new WeakSet();
        if (frame) cancelAnimationFrame(frame);
        frame = 0;
        pending.clear();
    };
}
