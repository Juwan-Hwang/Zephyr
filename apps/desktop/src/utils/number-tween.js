// @ts-check
/**
 * Count-up / count-down for live numbers (latency, speed, traffic).
 *
 * {@link tweenText} is a drop-in for `el.textContent = text`: when both the
 * text on screen and the new text are one number with the same words around
 * it ("123 ms" → "98 ms", "1.20 GB" → "1.34 GB"), the number glides there in
 * ~200ms; in every other case the text is set at once:
 * - the first value an element ever shows (first paint),
 * - text that is not a number ("Timeout", "—", a spinner label),
 * - a change of unit or wording ("980 KB/s" → "1.02 MB/s"), or of the
 *   caller's `key` when the unit lives in a sibling element,
 * - reduced motion, a hidden document, a detached element.
 *
 * A new value that arrives mid-glide retargets from the number currently on
 * screen, so frequent updates (1s traffic ticks) never queue or jump back.
 * Intermediate values keep the target's decimals; the elements set
 * tabular-nums, so the digits do not shift sideways while they change.
 * Anything else that writes the element wins: a glide whose element no
 * longer shows the glide's own last frame stops on its own.
 *
 * One requestAnimationFrame loop serves every element, and it only runs
 * while a glide is in flight.
 *
 * @module utils/number-tween
 */

export const TWEEN_DURATION_MS = 200;

/**
 * @typedef {{ prefix: string, value: number, decimals: number, suffix: string }} NumericText
 */

// The number may start at its decimal point (`.5 KB`), so the point is
// never taken for part of the words before it.
const NUMERIC_RE = /^(\D*?)(-?(?:\d+(?:\.(\d+))?|\.(\d+)))(\D*)$/;

/**
 * Split text holding exactly one number into the number and the text
 * around it; null when there is no number or more than one.
 * @param {string | null | undefined} text
 * @returns {NumericText | null}
 */
export function parseNumericText(text) {
    if (typeof text !== 'string') return null;
    const m = NUMERIC_RE.exec(text);
    if (!m) return null;
    const value = Number(m[2]);
    if (!Number.isFinite(value)) return null;
    const fraction = m[3] ?? m[4];
    return { prefix: m[1], value, decimals: fraction ? fraction.length : 0, suffix: m[5] };
}

/**
 * @param {NumericText} shape
 * @param {number} value
 * @returns {string}
 */
export function formatNumericText(shape, value) {
    return `${shape.prefix}${value.toFixed(shape.decimals)}${shape.suffix}`;
}

/** @param {number} t 0..1 */
export const easeOutCubic = (t) => 1 - (1 - t) ** 3;

/**
 * @typedef {Object} Tween
 * @property {HTMLElement} el
 * @property {number} from
 * @property {number} to
 * @property {number} current
 * @property {number} start
 * @property {number} duration
 * @property {NumericText} shape
 * @property {string} finalText
 * @property {string} lastWritten
 */

/** @type {Map<HTMLElement, Tween>} */
const active = new Map();
/** What each element last got from us: its text and the caller's key. */
/** @type {WeakMap<HTMLElement, { text: string, key: string | undefined }>} */
let last = new WeakMap();
let frame = 0;
/** @type {() => number} */
let now = () => performance.now();

/** @returns {boolean} */
function reducedMotion() {
    return typeof globalThis.matchMedia === 'function'
        && globalThis.matchMedia('(prefers-reduced-motion: reduce)').matches;
}

/** @returns {boolean} */
function documentHidden() {
    return typeof document !== 'undefined' && document.visibilityState === 'hidden';
}

/** Whether a glide may run now (motion allowed, window shown). */
function mayAnimate() {
    return !documentHidden() && !reducedMotion();
}

/**
 * Write text, as a character-data change when the element holds a single
 * text node (cheaper, and invisible to child-list observers).
 * @param {HTMLElement} el
 * @param {string} text
 */
function write(el, text) {
    const node = el.firstChild;
    if (node && node === el.lastChild && node.nodeType === 3) {
        if (/** @type {Text} */ (node).data !== text) /** @type {Text} */ (node).data = text;
    } else if (el.textContent !== text) {
        el.textContent = text;
    }
}

/**
 * Advance every glide to time `t`. Exported for tests.
 * @param {number} t
 */
export function stepTweens(t) {
    frame = 0;
    // Reduced motion turned on (or the window hidden) mid-glide: land every
    // glide on its final text now.
    const settle = !mayAnimate();
    for (const [el, tw] of active) {
        if (!el.isConnected || el.textContent !== tw.lastWritten) {
            // Detached, or rewritten by someone else: that text wins.
            active.delete(el);
            continue;
        }
        const p = settle ? 1 : Math.min(1, Math.max(0, (t - tw.start) / tw.duration));
        const v = tw.from + (tw.to - tw.from) * easeOutCubic(p);
        const text = p >= 1 ? tw.finalText : formatNumericText(tw.shape, v);
        write(el, text);
        tw.lastWritten = el.textContent ?? '';
        tw.current = v;
        if (p >= 1) active.delete(el);
    }
    if (active.size > 0 && !frame) frame = requestAnimationFrame(stepTweens);
}

/**
 * Set `el`'s text, gliding the number when the change is a number change.
 * @param {HTMLElement | null | undefined} el
 * @param {string} text
 * @param {{ key?: string, duration?: number, jumpDown?: boolean }} [options]
 *   `key`: what the number means when its unit sits outside `el` (e.g.
 *   "KB/s"); a different key from last time sets the text at once.
 *   `jumpDown`: the number is a running total that only falls when it is
 *   reset (core restart), so a drop is set at once instead of counting down.
 */
export function tweenText(el, text, options = {}) {
    if (!el) return;
    const { key, duration = TWEEN_DURATION_MS, jumpDown = false } = options;
    const prev = last.get(el);
    last.set(el, { text, key });
    const running = active.get(el);
    const onScreen = el.textContent ?? '';

    const animate = mayAnimate();
    // Same target as the glide in flight: leave it running (no restart),
    // unless gliding is no longer allowed, which lands it below.
    if (animate && running?.finalText === text && running.lastWritten === onScreen && prev?.key === key) return;

    /** @type {number | null} */
    let from = null;
    if (prev && prev.key === key) {
        if (running?.lastWritten === onScreen) from = running.current;
        else if (!running && prev.text === onScreen) from = parseNumericText(onScreen)?.value ?? null;
    }
    const fromShape = parseNumericText(onScreen);
    const to = parseNumericText(text);
    const canTween = from !== null && to !== null && fromShape !== null
        && fromShape.prefix === to.prefix && fromShape.suffix === to.suffix
        && from !== to.value && duration > 0
        && !(jumpDown && to.value < from)
        && el.isConnected
        && animate;

    if (!canTween) {
        active.delete(el);
        write(el, text);
        return;
    }
    active.set(el, {
        el,
        from: /** @type {number} */ (from),
        to: to.value,
        current: /** @type {number} */ (from),
        start: now(),
        duration,
        shape: to,
        finalText: text,
        lastWritten: onScreen,
    });
    if (!frame) frame = requestAnimationFrame(stepTweens);
}

/**
 * Stop any glide on `el` (the caller is about to write it directly).
 * @param {HTMLElement | null | undefined} el
 */
export function cancelTween(el) {
    if (el) active.delete(el);
}

/**
 * Land any glide on `el` on its final text now (the caller is about to read
 * the element, e.g. to save and later restore its content).
 * @param {HTMLElement | null | undefined} el
 */
export function settleTween(el) {
    if (!el) return;
    const tw = active.get(el);
    if (!tw) return;
    active.delete(el);
    if (el.textContent === tw.lastWritten) write(el, tw.finalText);
}

/**
 * Test hooks: replace the clock, clear all state.
 * @param {{ clock?: () => number }} [opts]
 */
export function _resetTweensForTest(opts = {}) {
    active.clear();
    last = new WeakMap();
    if (frame && typeof cancelAnimationFrame === 'function') cancelAnimationFrame(frame);
    frame = 0;
    now = opts.clock ?? (() => performance.now());
}

/** @returns {number} glides in flight (tests) */
export function _activeTweenCount() {
    return active.size;
}
