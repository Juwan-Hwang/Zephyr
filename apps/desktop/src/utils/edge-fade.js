// @ts-check
/**
 * Edge fades for scrolling lists: the top edge fades out only when there is
 * content above to scroll back to, the bottom edge only when there is more
 * below. A container opts in with `data-edge-fade`; styles.css draws the fade
 * as a mask whose two lengths follow the `fade-top` / `fade-bottom` classes
 * set here.
 *
 * Cost: one capture-phase `scroll` listener on the document for every list
 * (scroll events do not bubble, but they do pass the capture phase), one
 * ResizeObserver and one MutationObserver (child list only) per list, all
 * funnelled into a single requestAnimationFrame per frame. Classes are only
 * touched when a state actually flips.
 *
 * @module utils/edge-fade
 */

export const EDGE_FADE_SELECTOR = '[data-edge-fade]';

/** Scroll distance (px) below which an edge counts as reached. */
export const EDGE_EPSILON = 2;

/**
 * Which edges have content beyond them.
 * @param {number} scrollTop
 * @param {number} scrollHeight
 * @param {number} clientHeight
 * @param {number} [epsilon]
 * @returns {{ top: boolean, bottom: boolean }}
 */
export function edgeFadeState(scrollTop, scrollHeight, clientHeight, epsilon = EDGE_EPSILON) {
    const max = scrollHeight - clientHeight;
    if (max <= epsilon || Number.isNaN(max)) return { top: false, bottom: false };
    return { top: scrollTop > epsilon, bottom: scrollTop < max - epsilon };
}

/**
 * Apply the state of `el` to its classes (only when it changed).
 * @param {HTMLElement} el
 */
export function updateEdgeFade(el) {
    const { top, bottom } = edgeFadeState(el.scrollTop, el.scrollHeight, el.clientHeight);
    if (el.classList.contains('fade-top') !== top) el.classList.toggle('fade-top', top);
    if (el.classList.contains('fade-bottom') !== bottom) el.classList.toggle('fade-bottom', bottom);
}

/** Observed lists and their cleanups; detached ones are swept (see releaseDetached). */
/** @type {Map<HTMLElement, () => void>} */
const observed = new Map();
/** @type {Set<HTMLElement>} */
const dirty = new Set();
let frame = 0;
let listening = false;

function flush() {
    frame = 0;
    for (const el of dirty) {
        if (el.isConnected) updateEdgeFade(el);
    }
    dirty.clear();
}

/** @param {HTMLElement} el */
function schedule(el) {
    dirty.add(el);
    if (!frame) frame = requestAnimationFrame(flush);
}

/**
 * A list re-rendered from scratch replaces its old element, and a page can
 * drop a list outright: let go of the observers of lists no longer in the
 * document.
 */
function releaseDetached() {
    for (const [el, stop] of observed) {
        if (!el.isConnected) stop();
    }
}

/**
 * Keep the fades of `el` current. Idempotent; returns a cleanup.
 * @param {HTMLElement} el
 * @returns {() => void}
 */
export function observeEdgeFade(el) {
    const existing = observed.get(el);
    if (existing) {
        schedule(el);
        return existing;
    }
    releaseDetached();
    const ro = typeof ResizeObserver === 'function' ? new ResizeObserver(() => schedule(el)) : null;
    ro?.observe(el);
    // Lists re-render inside an unchanged box: rows added, removed or
    // replaced change how far there is to scroll. Text edited in place
    // (characterData) is left out on purpose: number tweens rewrite figures
    // every frame, and a re-measure per frame costs more than it saves. A
    // row whose height changes that way is caught by the next scroll,
    // resize or page switch (refreshEdgeFades).
    const mo = typeof MutationObserver === 'function' ? new MutationObserver(() => schedule(el)) : null;
    mo?.observe(el, { childList: true, subtree: true });
    const cleanup = () => {
        // A cleanup kept from before the list was observed again must not
        // tear down the newer registration.
        if (observed.get(el) !== cleanup) return;
        ro?.disconnect();
        mo?.disconnect();
        observed.delete(el);
        dirty.delete(el);
        el.classList.remove('fade-top', 'fade-bottom');
    };
    observed.set(el, cleanup);
    schedule(el);
    return cleanup;
}

/** @param {Event} e */
function onScrollCapture(e) {
    const el = e.target;
    if (!(el instanceof HTMLElement) || !el.matches(EDGE_FADE_SELECTOR)) return;
    if (!observed.has(el)) observeEdgeFade(el);
    else schedule(el);
}

/**
 * Observe every `[data-edge-fade]` container inside `root` (and `root`
 * itself), e.g. a page that was just shown.
 * @param {ParentNode | null | undefined} [root]
 */
export function refreshEdgeFades(root = document) {
    if (!root) return;
    releaseDetached();
    if (root instanceof HTMLElement && root.matches(EDGE_FADE_SELECTOR)) observeEdgeFade(root);
    root.querySelectorAll?.(EDGE_FADE_SELECTOR).forEach((el) => {
        if (el instanceof HTMLElement) observeEdgeFade(el);
    });
}

/**
 * Start the document-wide scroll listener and observe the lists already in
 * the document. Lists created later are picked up on their first scroll, by
 * {@link refreshEdgeFades} on page switches, or by an explicit
 * {@link observeEdgeFade}.
 * @returns {() => void}
 */
export function initEdgeFades() {
    if (!listening) {
        document.addEventListener('scroll', onScrollCapture, { capture: true, passive: true });
        listening = true;
    }
    refreshEdgeFades(document);
    return () => {
        document.removeEventListener('scroll', onScrollCapture, { capture: true });
        listening = false;
        for (const stop of observed.values()) stop();
        if (frame) cancelAnimationFrame(frame);
        frame = 0;
        dirty.clear();
    };
}
