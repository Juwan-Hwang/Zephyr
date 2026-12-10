// @ts-check
/**
 * Keep a control from changing width when its label changes.
 *
 * Buttons whose label swaps (Pause ⇄ Resume, Close All → Closing…, Copy →
 * Copied, Retry → Loading…) or ticks (Test Latency → 12/50) used to resize on
 * every change, nudging their neighbours. Two tools, same idea as the bold-width
 * reservation in ui/seg-tabs.js (measure, then hold a `min-width`):
 *
 * - `reserveLabelWidth(slot, labels)` measures every label the slot can show and
 *   holds the widest, so a swap between known labels never moves anything.
 *   `setReservedLabel(slot, text, labels)` swaps the text after reserving.
 * - `holdWidth(el)` / `releaseWidth(el)` for labels that are not known up front
 *   (progress counters): while held the width can grow but never shrinks, and
 *   releasing gives the element back its natural width.
 *
 * The reservation sits on the label slot (the `<span>` inside an icon button),
 * not on the button, so a header that folds its buttons to icons
 * (ui/header-fit.js) still can. The slot gets `.label-reserve`, which centres
 * the label inside the reserved width. A slot that is not rendered (a hidden
 * page) measures 0, and a folded one (header-fit clips it to 1px) about 1:
 * either keeps the reservation it had; the next visible swap measures
 * again, so a language change is picked up too.
 *
 * Widths are layout pixels: `<body>` is scaled by `--ui-scale`, so a measured
 * rectangle (screen pixels) is divided by it before it becomes a `min-width`.
 *
 * @module ui/reserve-width
 */

/**
 * The element's width in layout pixels (its rectangle undone from the
 * `--ui-scale` transform on `<body>`), fractional unlike `offsetWidth`.
 * @param {HTMLElement} el
 * @returns {number}
 */
export function layoutWidth(el) {
    const scale = Number.parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--ui-scale')) || 1;
    const width = el.getBoundingClientRect().width / scale;
    // Another transform is still in play (a dialog's entrance scale, the
    // body mid-way through a --ui-scale change): the rectangle is not the
    // settled size. offsetWidth ignores transforms; it is only rounded.
    const offset = el.offsetWidth;
    return offset > 0 && Math.abs(width - offset) >= 1 ? offset : width;
}

/**
 * Narrower than this is no rendered label: a header folded to icons
 * (ui/header-fit.js) clips its labels to a 1px box.
 */
const MIN_LABEL_PX = 2;

/**
 * Hold the width of the widest of `labels` on `slot`.
 * @param {HTMLElement | null | undefined} slot - The element whose text changes.
 * @param {readonly string[]} labels - Every text the slot can show.
 * @returns {number} The measured width in px (under 2 when the slot is not rendered or folded).
 */
export function reserveLabelWidth(slot, labels) {
    if (!slot) return 0;
    const keep = slot.textContent;
    const previous = slot.style.minWidth;
    slot.style.minWidth = '';
    let widest = 0;
    for (const label of labels) {
        slot.textContent = label;
        widest = Math.max(widest, layoutWidth(slot));
    }
    slot.textContent = keep;
    if (widest >= MIN_LABEL_PX) {
        slot.classList.add('label-reserve');
        slot.style.minWidth = `${Math.ceil(widest)}px`;
    } else {
        // Not rendered (a hidden page): keep what an earlier visible
        // measurement reserved instead of dropping it.
        slot.style.minWidth = previous;
    }
    return widest;
}

/**
 * Show `text` in `slot` without changing its width (reserves the widest of
 * `labels` first; `text` is included automatically).
 * @param {HTMLElement | null | undefined} slot
 * @param {string} text
 * @param {readonly string[]} labels
 * @returns {boolean} Whether the widths were measured (false while the slot is hidden or folded).
 */
export function setReservedLabel(slot, text, labels) {
    if (!slot) return false;
    const widest = reserveLabelWidth(slot, labels.includes(text) ? labels : [...labels, text]);
    slot.textContent = text;
    return widest >= MIN_LABEL_PX;
}

/**
 * Hold `el` at least as wide as it is now (and as wide as it has been since the
 * hold began). Call again after each change of content: the width only grows.
 * @param {HTMLElement | null | undefined} el
 */
export function holdWidth(el) {
    if (!el) return;
    const now = layoutWidth(el);
    const held = parseFloat(el.style.minWidth) || 0;
    if (now > held) {
        el.classList.add('label-reserve');
        el.style.minWidth = `${Math.ceil(now)}px`;
    }
}

/** Elements waiting for a `holdWidthSoon` measurement, with their frame. @type {Map<HTMLElement, number>} */
const pendingHolds = new Map();

/**
 * `holdWidth` on the next frame, once however often it is called before then.
 * For a label that ticks in bursts (a latency run's 12 workers): measuring
 * right after each write would force a layout per tick.
 * @param {HTMLElement | null | undefined} el
 */
export function holdWidthSoon(el) {
    if (!el || pendingHolds.has(el)) return;
    pendingHolds.set(el, requestAnimationFrame(() => {
        pendingHolds.delete(el);
        if (el.isConnected) holdWidth(el);
    }));
}

/**
 * Let `el` take its natural width again (a pending `holdWidthSoon` is dropped).
 * @param {HTMLElement | null | undefined} el
 */
export function releaseWidth(el) {
    if (!el) return;
    const frame = pendingHolds.get(el);
    if (frame !== undefined) {
        cancelAnimationFrame(frame);
        pendingHolds.delete(el);
    }
    el.style.minWidth = '';
}
