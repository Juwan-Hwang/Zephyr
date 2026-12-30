// @ts-check
/**
 * Smooth wheel scrolling for the page-level scrollers (Lenis).
 *
 * The app never scrolls the window: every page scrolls inside its own
 * container. Each container that should glide carries `data-smooth-scroll`
 * in the markup (index.html, unlock/page.js); a Lenis instance is mounted on
 * it lazily, on the first wheel gesture over it (or the first programmatic
 * smooth scroll), and every instance is destroyed when the page changes, so a
 * hidden page never holds observers, listeners or a running frame loop.
 * Lenis' own loop (`autoRaf`) only runs while an animation is in flight.
 *
 * What stays native, on purpose:
 * - macOS: WKWebView already gives trackpads their inertia and smooths
 *   wheel mice; Lenis would smooth those deltas a second time (laggy,
 *   floaty), so the module is a no-op there.
 * - Trackpad gestures anywhere: a precision touchpad (Windows) or a GTK
 *   touchpad (Linux) streams small, already-smoothed deltas. Each gesture is
 *   classified on its first event (see {@link isLikelyTrackpad}) and a
 *   trackpad gesture is handed back to the browser untouched. The guess
 *   can miss either way: a wheel left native, or (rarely) a trackpad
 *   smoothed a second time.
 * - prefers-reduced-motion: no instance at all.
 * - Nested scrollers: virtual-scroll lists (they write scrollTop for
 *   sticky-bottom and anchoring), CodeMirror, dropdown menus, dialogs, form
 *   fields (a number field only while focused, when the wheel steps it) —
 *   see {@link shouldPreventSmooth}; any other nested scroller that can
 *   still scroll in the gesture's direction keeps the wheel
 *   (`allowNestedScroll`).
 *
 * At rest, Lenis re-syncs on every native `scroll` event that it did not
 * cause, so scrollIntoView / scrollTop writes elsewhere keep working. During
 * a glide it ignores them and the next frame would write the glide's position
 * back, so whatever moves the page instead stops the glide first: a pointer
 * press, a scrolling key (PageDown, Home, arrows, Space, Tab), and
 * {@link jumpScrollTo} for code.
 *
 * @module ui/smooth-scroll
 */

import Lenis from '../lenis.bundle.js';

/** Containers that glide. */
export const SMOOTH_SCROLL_SELECTOR = '[data-smooth-scroll]';

/**
 * Containers that re-clicking the page's sidebar item brings back to the top:
 * the gliding ones plus native page scrollers (marked lists, or
 * `data-scroll-top`). Virtual lists are left where they are (a log that
 * follows its tail would jump away from it).
 */
export const SCROLL_TOP_SELECTOR = '[data-smooth-scroll], [data-edge-fade], [data-scroll-top]';

/** Keys whose default action scrolls the focused scroller. */
// Horizontal arrows too: in the proxy grid they move focus across rows, and
// focus() scrolls the new card into view.
const SCROLL_KEYS = new Set([
    'PageUp', 'PageDown', 'Home', 'End',
    'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight',
    ' ', 'Spacebar', 'Tab',
]);

/**
 * Nested elements whose wheel events Lenis must leave alone (in addition to
 * Lenis' own `data-lenis-prevent`).
 */
export const PREVENT_SELECTOR = [
    '[data-virtual-scroll]',
    '.cm-editor',
    '.menu-scroll',
    'dialog',
    '[role="dialog"]',
    'textarea',
    'select',
].join(', ');

/** The curve shared with the project's website: 1.15s exponential ease-out. */
export const SMOOTH_SCROLL_DURATION = 1.15;
/** @param {number} t */
export const smoothScrollEasing = (t) => Math.min(1, 1.001 - 2 ** (-10 * t));

/** A pause longer than this between wheel events starts a new gesture. */
export const WHEEL_GESTURE_GAP_MS = 160;

/** @typedef {import('../lenis.bundle.js').default} LenisInstance */
/** @typedef {new (options: import('../lenis.bundle.js').LenisOptions) => LenisInstance} LenisCtor */

/** @type {Map<HTMLElement, LenisInstance>} */
const instances = new Map();
/** @type {LenisCtor} */
let LenisClass = /** @type {LenisCtor} */ (/** @type {unknown} */ (Lenis));
let platformOk = false;
let enabled = false;
let initialized = false;
/** @type {(() => void) | null} */
let teardown = null;

/** @returns {boolean} */
export function prefersReducedMotion() {
    return typeof globalThis.matchMedia === 'function'
        && globalThis.matchMedia('(prefers-reduced-motion: reduce)').matches;
}

/**
 * Lenis runs on Windows and Linux only; macOS keeps its native scrolling.
 * @param {{ platform?: string, userAgentData?: { platform?: string } } | undefined} [nav]
 * @returns {boolean}
 */
export function isSmoothScrollPlatform(nav = /** @type {any} */ (globalThis.navigator)) {
    const p = String(nav?.userAgentData?.platform || nav?.platform || '').toLowerCase();
    return !p.includes('mac') && !/iphone|ipad|ipod/.test(p);
}

/**
 * Whether a wheel event most likely comes from a trackpad rather than a
 * notched mouse wheel. Mouse wheels report line/page deltas, or pixel deltas
 * in whole notches (the legacy `wheelDeltaY` is a multiple of 120);
 * trackpads report fractional deltas, sub-notch `wheelDeltaY` values and a
 * horizontal component.
 * @param {WheelEvent} e
 * @returns {boolean}
 */
export function isLikelyTrackpad(e) {
    if (e.deltaMode !== 0) return false;
    if (e.deltaX !== 0) return true;
    // The legacy notch count goes first: at a fractional display scale (say
    // 125 %) a notched wheel's pixel deltaY is fractional too, while its
    // wheelDeltaY is still a whole number of 120s.
    const legacy = /** @type {{ wheelDeltaY?: number }} */ (/** @type {unknown} */ (e)).wheelDeltaY;
    if (typeof legacy === 'number' && legacy !== 0) return legacy % 120 !== 0;
    return !Number.isInteger(e.deltaY);
}

/**
 * Track wheel gestures: the first event of a gesture decides whether the
 * whole gesture is a trackpad one, so a trackpad's momentum tail (which can
 * carry whole-number deltas) is never mistaken for a mouse mid-gesture.
 * @param {number} [gapMs]
 * @returns {(e: WheelEvent, now: number) => { start: boolean, trackpad: boolean }}
 */
export function createWheelGesture(gapMs = WHEEL_GESTURE_GAP_MS) {
    let last = -Infinity;
    let trackpad = false;
    /** @type {WheelEvent | null} */
    let lastEvent = null;
    /** @type {{ start: boolean, trackpad: boolean }} */
    let lastResult = { start: false, trackpad: false };
    return (e, now) => {
        // The same event can reach more than one listener: answer it once.
        if (e === lastEvent) return lastResult;
        const start = now - last > gapMs;
        last = now;
        if (start) trackpad = isLikelyTrackpad(e);
        lastEvent = e;
        lastResult = { start, trackpad };
        return lastResult;
    };
}

// Shared by every listener for one initialisation; teardown starts a fresh
// one, so a gesture never carries its device over into the next init.
let wheelGesture = createWheelGesture();

/**
 * Whether `e` belongs to a trackpad gesture (shared gesture tracker, so a
 * listener outside a smooth container agrees with the containers).
 * @param {WheelEvent} e
 * @returns {boolean}
 */
export function isTrackpadGesture(e) {
    return wheelGesture(e, performance.now()).trackpad;
}

/**
 * Lenis `prevent` callback: true for nodes Lenis must not smooth through.
 * @param {HTMLElement} node
 * @returns {boolean}
 */
export function shouldPreventSmooth(node) {
    if (typeof node?.matches !== 'function') return false;
    if (node.matches(PREVENT_SELECTOR)) return true;
    // A focused number field steps its value on the wheel: keep that native.
    // Other single-line fields do not use the wheel, and an unfocused one
    // under the pointer leaves the page gliding.
    return node.matches('input[type="number"]') && node === node.ownerDocument?.activeElement;
}

/**
 * Whether the wheel event lands on a node below `root` that Lenis hands to
 * the browser: one excluded by {@link shouldPreventSmooth} (or a
 * `data-lenis-prevent` attribute), or a nested scroller that can still
 * scroll in the event's direction.
 * @param {LenisInstance} lenis
 * @param {Event} e
 * @param {HTMLElement} root
 * @param {{ deltaX: number, deltaY: number }} delta
 * @returns {boolean}
 */
function wheelsNativeScroller(lenis, e, root, delta) {
    const path = typeof e.composedPath === 'function' ? e.composedPath() : [];
    const end = path.indexOf(root);
    for (const node of end < 0 ? [] : path.slice(0, end)) {
        if (!(node instanceof HTMLElement)) continue;
        if (shouldPreventSmooth(node) || 'lenisPrevent' in node.dataset) return true;
        // @ts-ignore -- hasNestedScroll is Lenis' own check for allowNestedScroll
        if (typeof lenis.hasNestedScroll === 'function' && lenis.hasNestedScroll(node, delta)) return true;
    }
    return false;
}

/**
 * The container is in the document and neither it nor an ancestor is hidden
 * (its page, a closed panel, a list swapped out for an editor).
 * @param {HTMLElement} el
 */
function isShown(el) {
    return el.isConnected && !el.closest('.hidden');
}

/** Destroy instances whose container left the document or is hidden. */
function sweepDetached() {
    for (const [el, lenis] of instances) {
        if (!isShown(el)) {
            lenis.destroy();
            instances.delete(el);
        }
    }
}

/**
 * @param {HTMLElement} el
 * @returns {LenisInstance}
 */
function mount(el) {
    sweepDetached();
    /** @type {LenisInstance | null} */
    let lenis = null;
    lenis = new LenisClass({
        wrapper: el,
        content: el,
        eventsTarget: el,
        duration: SMOOTH_SCROLL_DURATION,
        easing: smoothScrollEasing,
        smoothWheel: true,
        syncTouch: false,
        autoRaf: true,
        allowNestedScroll: true,
        prevent: shouldPreventSmooth,
        virtualScroll: (data) => {
            const e = /** @type {Event} */ (data.event);
            if (e.type !== 'wheel' || !lenis) return true;
            const { start, trackpad } = wheelGesture(/** @type {WheelEvent} */ (e), performance.now());
            if (trackpad) {
                // Hand the gesture to the browser; stop a glide a mouse wheel
                // started so the two do not fight over scrollTop.
                if (lenis.isScrolling === 'smooth') lenis.reset();
                return false;
            }
            // The wheel moved onto something that scrolls natively (a
            // textarea, a menu, a nested list with room to scroll): Lenis
            // leaves this event alone, so stop a glide still carrying the
            // page, or it would drag that scroller away under the pointer.
            // Either axis counts: a sideways tilt over a horizontal strip
            // would otherwise scroll it while the page glides on beneath.
            const moved = data.deltaX !== 0 || data.deltaY !== 0;
            if (lenis.isScrolling === 'smooth' && moved && wheelsNativeScroller(lenis, e, el, data)) {
                lenis.reset();
                return true;
            }
            // Content may have grown or shrunk (lists re-render without
            // resizing their container, so Lenis' own ResizeObservers on it
            // stay quiet): re-measure at each gesture start, and mid-gesture
            // whenever the content height moved, so rows that arrive while
            // the wheel keeps turning are reachable without a pause.
            if (start || el.scrollHeight !== lenis.dimensions.scrollHeight) {
                lenis.dimensions.resize();
                // Rows removed mid-glide (closed connections dropping out)
                // can leave the queued target past the new end. Lenis adds
                // this wheel's delta to that target before clamping, so a
                // turn back up would still carry the list down to the end:
                // restart from where the list really is. A target still in
                // range (content grew) keeps the wheel turns already queued.
                if (lenis.targetScroll > lenis.limit) lenis.reset();
            }
            return true;
        },
    });
    instances.set(el, lenis);
    return lenis;
}

/**
 * The Lenis instance gliding `el`, if any (never creates one).
 * @param {Element | null | undefined} el
 * @returns {LenisInstance | null}
 */
export function getSmoothScroll(el) {
    return el instanceof HTMLElement ? instances.get(el) ?? null : null;
}

/**
 * The Lenis instance for `el`, mounting one when smooth scrolling is on and
 * `el` is a visible `[data-smooth-scroll]` container.
 * @param {Element | null | undefined} el
 * @returns {LenisInstance | null}
 */
export function ensureSmoothScroll(el) {
    if (!enabled || !(el instanceof HTMLElement)) return null;
    const existing = instances.get(el);
    if (existing && isShown(el)) return existing;
    if (existing) {
        // Hidden since it mounted (its page or panel closed without a sweep):
        // let the caller take the native path.
        existing.destroy();
        instances.delete(el);
        return null;
    }
    if (!el.matches(SMOOTH_SCROLL_SELECTOR) || el.matches(PREVENT_SELECTOR) || !isShown(el)) return null;
    return mount(el);
}

/** Destroy every instance (page change, reduced motion turned on). */
export function releaseSmoothScroll() {
    for (const lenis of instances.values()) lenis.destroy();
    instances.clear();
}

/**
 * Destroy the instances of containers no longer shown (after a page switch);
 * a glide on the page that stays keeps running.
 */
export function releaseHiddenSmoothScroll() {
    sweepDetached();
}

/**
 * Glide `el` to `top` on the shared curve; native smooth (or instant under
 * reduced motion) when Lenis is off.
 * @param {HTMLElement} el
 * @param {number} top
 */
export function smoothScrollTo(el, top) {
    const lenis = ensureSmoothScroll(el);
    if (lenis) {
        lenis.dimensions.resize();
        lenis.scrollTo(Math.max(0, top));
        return;
    }
    el.scrollTo({ top: Math.max(0, top), behavior: prefersReducedMotion() ? 'auto' : 'smooth' });
}

/**
 * Scroll `el` by a wheel delta on behalf of an element outside it (a short
 * dropdown portaled to <body>). Successive deltas add up to one glide on the
 * same curve as a wheel over the page; plain scrollBy without Lenis, or when
 * the delta comes from a trackpad (already smooth).
 * @param {HTMLElement} el
 * @param {number} dy pixels
 * @param {WheelEvent} [event] the wheel event the delta came from
 */
export function scrollByDelta(el, dy, event) {
    const lenis = event && isTrackpadGesture(event) ? null : ensureSmoothScroll(el);
    if (lenis) {
        lenis.dimensions.resize();
        // The page shrank under a glide (as in the wheel path above): a
        // target past the new end would carry an upward turn downward.
        if (lenis.targetScroll > lenis.limit) lenis.reset();
        lenis.scrollTo(lenis.targetScroll + dy, {
            programmatic: false,
            duration: SMOOTH_SCROLL_DURATION,
            easing: smoothScrollEasing,
        });
        return;
    }
    // A glide still running (mouse wheel a moment ago) would overwrite this.
    getSmoothScroll(el)?.reset();
    el.scrollBy({ top: dy });
}

/**
 * Set `el.scrollTop` at once, cancelling a glide in progress first so it
 * does not carry on from the new position.
 * @param {HTMLElement} el
 * @param {number} top
 */
export function jumpScrollTo(el, top) {
    getSmoothScroll(el)?.reset();
    el.scrollTop = top;
}

/**
 * Stop the glide of the container around `node`, if one is running, so a
 * scrollIntoView that follows is not undone by the glide's next frame.
 * @param {Element | null | undefined} node
 */
export function stopSmoothScrollAround(node) {
    const lenis = getSmoothScroll(node?.closest(SMOOTH_SCROLL_SELECTOR));
    if (lenis?.isScrolling === 'smooth') lenis.reset();
}

/**
 * Whether `el` has a glide queued toward somewhere below its current top:
 * a wheel glide (its target is set at once), or a programmatic one such as a
 * Settings section jump, whose target stays 0 until its first frame but
 * which is already running.
 * @param {HTMLElement} el
 */
function isHeadingDown(el) {
    const lenis = getSmoothScroll(el);
    return !!lenis && (lenis.targetScroll > 0 || lenis.isScrolling === 'smooth');
}

/**
 * Bring every scrolled container of a page back to the top (re-clicking the
 * page's sidebar item).
 * @param {Element | null} page
 * @returns {boolean} whether anything was scrolled
 */
export function scrollPageToTop(page) {
    if (!(page instanceof HTMLElement)) return false;
    const els = /** @type {HTMLElement[]} */ ([page, ...page.querySelectorAll(SCROLL_TOP_SELECTOR)]
        .filter((el) => el instanceof HTMLElement && el.matches(SCROLL_TOP_SELECTOR)
            && !el.matches('[data-virtual-scroll]') && (el.scrollTop > 0 || isHeadingDown(el))));
    for (const el of els) {
        // Still at the top with a glide queued (a wheel turned, or a section
        // jump started, just before the press, ahead of the glide's first
        // frame): cancel it in place.
        if (el.scrollTop > 0) smoothScrollTo(el, 0);
        else jumpScrollTo(el, 0);
    }
    return els.length > 0;
}

/**
 * Whether `node`, or an ancestor of it below `root`, is one whose wheel
 * events Lenis hands to the browser by its kind ({@link shouldPreventSmooth},
 * `data-lenis-prevent`): a wheel there has no use for an instance on `root`.
 * @param {Element | null} node
 * @param {HTMLElement} root
 */
function handedBackBelow(node, root) {
    for (let n = node; n && n !== root; n = n.parentElement) {
        if (n instanceof HTMLElement && (shouldPreventSmooth(n) || 'lenisPrevent' in n.dataset)) return true;
    }
    return false;
}

/** @param {Event} e */
function onWheelCapture(e) {
    if (!enabled) return;
    // Every wheel event counts toward the current gesture, also one over a
    // menu portaled outside the containers: a trackpad gesture that starts
    // there and carries on over the page must stay a trackpad gesture.
    const { trackpad } = wheelGesture(/** @type {WheelEvent} */ (e), performance.now());
    // A trackpad gesture stays native: mounting for it would only park an
    // instance (and its observers) that hands every event back.
    if (trackpad) return;
    const target = /** @type {Element | null} */ (e.target instanceof Element ? e.target : null);
    const el = target?.closest(SMOOTH_SCROLL_SELECTOR);
    // Mounted during capture, the instance's own wheel listener on the
    // container still receives this very event. Not for a wheel over a nested
    // field, menu or virtual list it would hand back: nothing glides yet, so
    // there is nothing to stop either.
    if (el instanceof HTMLElement && !instances.has(el) && !handedBackBelow(target, el)) ensureSmoothScroll(el);
}

/**
 * A press inside a gliding container (a scrollbar drag, a click on a row)
 * stops the glide where it is, as a press stops native momentum; otherwise
 * Lenis would keep writing scrollTop under the dragged thumb.
 * @param {Event} e
 */
function onPointerDownCapture(e) {
    if (instances.size === 0) return;
    const target = e.target instanceof Element ? e.target : null;
    const el = target?.closest(SMOOTH_SCROLL_SELECTOR);
    const lenis = getSmoothScroll(el);
    if (lenis?.isScrolling === 'smooth') lenis.reset();
}

/**
 * A scrolling key stops every glide in flight, so the native scroll it starts
 * (or the focus move of Tab) is not overwritten by the glide's next frame.
 * The key itself keeps its default action.
 * @param {KeyboardEvent} e
 */
function onKeyDownCapture(e) {
    if (instances.size === 0 || !SCROLL_KEYS.has(e.key)) return;
    for (const lenis of instances.values()) {
        if (lenis.isScrolling === 'smooth') lenis.reset();
    }
}

/**
 * Start smooth scrolling. Idempotent; returns a cleanup.
 * @param {{ LenisClass?: LenisCtor, navigator?: { platform?: string, userAgentData?: { platform?: string } } }} [options]
 * @returns {() => void}
 */
export function initSmoothScroll(options = {}) {
    if (initialized && teardown) return teardown;
    if (options.LenisClass) LenisClass = options.LenisClass;
    platformOk = isSmoothScrollPlatform(options.navigator);
    enabled = platformOk && !prefersReducedMotion();
    initialized = true;

    document.addEventListener('wheel', onWheelCapture, { capture: true, passive: true });
    document.addEventListener('pointerdown', onPointerDownCapture, { capture: true, passive: true });
    document.addEventListener('keydown', onKeyDownCapture, { capture: true, passive: true });
    const media = typeof globalThis.matchMedia === 'function'
        ? globalThis.matchMedia('(prefers-reduced-motion: reduce)')
        : null;
    const onMotionChange = () => {
        enabled = platformOk && !prefersReducedMotion();
        if (!enabled) releaseSmoothScroll();
    };
    media?.addEventListener?.('change', onMotionChange);
    teardown = () => {
        document.removeEventListener('wheel', onWheelCapture, { capture: true });
        document.removeEventListener('pointerdown', onPointerDownCapture, { capture: true });
        document.removeEventListener('keydown', onKeyDownCapture, { capture: true });
        media?.removeEventListener?.('change', onMotionChange);
        releaseSmoothScroll();
        wheelGesture = createWheelGesture();
        enabled = false;
        initialized = false;
        teardown = null;
        LenisClass = /** @type {LenisCtor} */ (/** @type {unknown} */ (Lenis));
    };
    return teardown;
}

/** @returns {boolean} */
export function isSmoothScrollEnabled() {
    return enabled;
}
