// @ts-check
/**
 * Light ↔ dark switch as a circular reveal (View Transitions API).
 *
 * The new theme grows out of the point the user clicked as a circle, while
 * the old theme gets a matching hole, so the two never stack: the window is
 * translucent (--app-opacity), and the default cross-fade would show the old
 * text through the new glass. The animation itself is CSS (styles.css,
 * "Theme switch reveal"): this module sets the origin and radius on <html>
 * and pauses CSS transitions while the two snapshots are taken, so the new
 * theme is captured as it ends, not as it starts fading in.
 *
 * Falls back to switching at once (with the existing colour transitions)
 * when document.startViewTransition is missing (older webkit2gtk) or the
 * user prefers reduced motion.
 *
 * @module ui/theme-transition
 */

/**
 * Radius that covers the whole `w`×`h` viewport from (`x`, `y`).
 * @param {number} x
 * @param {number} y
 * @param {number} w
 * @param {number} h
 * @returns {number}
 */
export function revealRadius(x, y, w, h) {
    return Math.ceil(Math.hypot(Math.max(x, w - x), Math.max(y, h - y)));
}

/**
 * Where the reveal starts: the pointer for a click, the control's centre for
 * a keyboard activation (detail 0), the viewport centre without either.
 * @param {MouseEvent | null | undefined} event
 * @param {Element | null | undefined} [control]
 * @returns {{ x: number, y: number }}
 */
export function revealOrigin(event, control) {
    if (event && event.detail > 0 && (event.clientX !== 0 || event.clientY !== 0)) {
        return { x: event.clientX, y: event.clientY };
    }
    const rect = control?.getBoundingClientRect?.();
    if (rect && (rect.width > 0 || rect.height > 0)) {
        return { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
    }
    return { x: globalThis.innerWidth / 2, y: globalThis.innerHeight / 2 };
}

/**
 * @param {Document} [doc]
 * @returns {boolean}
 */
export function canRevealTheme(doc = document) {
    if (typeof (/** @type {any} */ (doc)).startViewTransition !== 'function') return false;
    return !(typeof globalThis.matchMedia === 'function'
        && globalThis.matchMedia('(prefers-reduced-motion: reduce)').matches);
}

/** Bumped by every reveal: only the newest one may clear the shared root state. */
let revealGeneration = 0;

/** The reveal on screen, if any. @type {{ skipTransition?: () => void } | null} */
let activeReveal = null;

/**
 * End the reveal on screen at once, so a theme change made outside it
 * (Restore Defaults) shows now instead of after the old snapshot's circle
 * finishes. An update callback still queued runs anyway (the API calls it
 * when a transition is skipped).
 */
export function skipThemeReveal() {
    const vt = activeReveal;
    activeReveal = null;
    try {
        vt?.skipTransition?.();
    } catch {
        // Already over: nothing on screen to end.
    }
}

/**
 * Run `update` (which flips the theme) inside a circular reveal from
 * `origin`; plain `update()` when the reveal is not available.
 * @param {() => void} update
 * @param {{ x: number, y: number }} origin
 * @param {Document} [doc]
 * @returns {Promise<void>} settles when the reveal is over
 */
export function revealThemeChange(update, origin, doc = document) {
    if (!canRevealTheme(doc)) {
        // Reduced motion may have been switched on mid-reveal: end that
        // reveal, or its snapshot would hide this change until it finished.
        skipThemeReveal();
        update();
        return Promise.resolve();
    }
    const root = doc.documentElement;
    // What an earlier reveal still running set, put back if this one is refused.
    const props = ['--theme-reveal-x', '--theme-reveal-y', '--theme-reveal-r'];
    const prevRevealing = root.classList.contains('theme-revealing');
    const prevProps = props.map((name) => root.style.getPropertyValue(name));
    const w = globalThis.innerWidth;
    const h = globalThis.innerHeight;
    root.style.setProperty('--theme-reveal-x', `${origin.x}px`);
    root.style.setProperty('--theme-reveal-y', `${origin.y}px`);
    root.style.setProperty('--theme-reveal-r', `${revealRadius(origin.x, origin.y, w, h)}px`);
    root.classList.add('theme-revealing');
    const generation = ++revealGeneration;
    // A second switch during a reveal skips the first transition, whose
    // `finished` then settles while the second one is still running: it must
    // leave the class and properties the second one set alone.
    const cleanup = () => {
        if (generation !== revealGeneration) return;
        root.classList.remove('theme-revealing');
        root.style.removeProperty('--theme-reveal-x');
        root.style.removeProperty('--theme-reveal-y');
        root.style.removeProperty('--theme-reveal-r');
    };
    try {
        const vt = /** @type {{ finished: Promise<void>, ready?: Promise<void>, skipTransition?: () => void }} */ ((/** @type {any} */ (doc)).startViewTransition(update));
        activeReveal = vt;
        // `ready` rejects on its own when the transition is skipped (window
        // hidden, superseded) even though `update` still runs: expected, so it
        // must not surface as an unhandled rejection.
        Promise.resolve(vt.ready).catch(() => {});
        return Promise.resolve(vt.finished).catch(() => {}).finally(() => {
            if (activeReveal === vt) activeReveal = null;
            cleanup();
        });
    } catch {
        // A transition refused outright: just switch. This reveal never took
        // over, so an earlier one still running keeps its state and its
        // right to clear it when it ends.
        revealGeneration = generation - 1;
        if (prevRevealing) {
            props.forEach((name, i) => root.style.setProperty(name, prevProps[i]));
        } else {
            root.classList.remove('theme-revealing');
            props.forEach((name) => root.style.removeProperty(name));
        }
        // An earlier reveal still on screen would cover this change with its
        // snapshot until it ends: end it now (its cleanup then clears the
        // root state, since its generation is the newest again).
        skipThemeReveal();
        update();
        return Promise.resolve();
    }
}
