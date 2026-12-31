// @ts-check
/**
 * Focus trap — confines Tab / Shift+Tab focus within a container.
 *
 * Usage:
 *   const trap = createFocusTrap(container, { onEscape: () => closeModal() });
 *   trap.activate();
 *   // ... later:
 *   trap.destroy();
 *
 * @module utils/focus-trap
 */

/** Selector for all focusable elements inside a container. */
const FOCUSABLE =
    'a[href], button:not([disabled]), input:not([disabled]), ' +
    'select:not([disabled]), textarea:not([disabled]), ' +
    '[tabindex]:not([tabindex="-1"]), [contenteditable="true"]';

// ── Input modality ─────────────────────────────────────────────────────────
// A dialog opened with the mouse should not greet the user with a heavy focus
// ring on its first button; one opened from the keyboard should. Track which
// input the user used last and focus quietly after a pointer interaction.

/** @type {'pointer'|'keyboard'} */
let lastModality = 'keyboard';
const QUIET_CLASS = 'focus-quiet';

if (typeof document !== 'undefined') {
    const toPointer = () => { lastModality = 'pointer'; };
    document.addEventListener('pointerdown', toPointer, true);
    document.addEventListener('mousedown', toPointer, true);
    document.addEventListener('keydown', (e) => {
        if (e.metaKey || e.ctrlKey || e.altKey) return;
        lastModality = 'keyboard';
        // The user switched to the keyboard: show the ring again wherever focus is.
        document.querySelectorAll(`.${QUIET_CLASS}`).forEach((el) => el.classList.remove(QUIET_CLASS));
    }, true);
}

/** @returns {'pointer'|'keyboard'} Last input modality the user used. */
export function getInputModality() {
    return lastModality;
}

/**
 * Text fields always show where the caret is; every other control is focused
 * without the ring after a pointer interaction.
 * @param {HTMLElement} el
 */
function isTextEntry(el) {
    if (el instanceof HTMLTextAreaElement || el.isContentEditable) return true;
    if (!(el instanceof HTMLInputElement)) return false;
    return !['button', 'checkbox', 'radio', 'submit', 'reset', 'range', 'color', 'file', 'image'].includes(el.type);
}

/**
 * Focus an element; after a pointer interaction, non-text controls get no
 * focus ring (`:focus-visible` still applies as soon as a key is pressed).
 * @param {HTMLElement} el
 * @param {{ preventScroll?: boolean }} [opts]
 */
export function focusRespectingModality(el, { preventScroll = false } = {}) {
    const quiet = lastModality === 'pointer' && !isTextEntry(el);
    if (quiet) el.classList.add(QUIET_CLASS);
    try {
        // focusVisible is honoured by Chromium / Firefox; the class covers the rest.
        el.focus(/** @type {FocusOptions} */ ({ focusVisible: !quiet, preventScroll }));
    } catch {
        el.focus({ preventScroll });
    }
    if (!quiet) return;
    // Only an element that actually took focus will blur and drop the class.
    if (document.activeElement === el) el.addEventListener('blur', () => el.classList.remove(QUIET_CLASS), { once: true });
    else el.classList.remove(QUIET_CLASS);
}

/**
 * @typedef {Object} FocusTrapHandle
 * @property {() => void} activate  Start trapping focus.
 * @property {() => void} deactivate Stop trapping and restore previous focus.
 * @property {() => void} destroy    Deactivate + remove all listeners.
 */

/**
 * Hidden by class, attribute or style (display:none is also set inline):
 * focusing such an element is a silent no-op, and a dialog hidden that way
 * is not the one still open.
 * @param {Element} el
 */
function shown(el) {
    if (el.closest('.hidden, [hidden]')) return false;
    // visibility is inherited and a descendant can override it, so only the
    // element's own computed value counts; display:none on any ancestor hides it.
    if (getComputedStyle(el).visibility === 'hidden') return false;
    for (let n = /** @type {Element | null} */ (el); n; n = n.parentElement) {
        if (getComputedStyle(n).display === 'none') return false;
    }
    return true;
}

/**
 * Whether a disabled <fieldset> disables the element. Controls inside the
 * fieldset's first <legend> stay enabled, as in HTML.
 * @param {Element} el
 */
function inDisabledFieldset(el) {
    for (let fs = el.closest('fieldset[disabled]'); fs; fs = fs.parentElement?.closest('fieldset[disabled]') ?? null) {
        const legend = Array.from(fs.children).find((c) => c.tagName === 'LEGEND');
        if (!legend?.contains(el)) return true;
    }
    return false;
}

/**
 * Whether focus can land on the element: shown and not disabled. A control
 * inside a disabled <fieldset> is disabled too (checked directly as well:
 * not every engine applies :disabled to it).
 * @param {Element} el
 */
function usable(el) {
    return shown(el) && !el.matches(':disabled') && !inDisabledFieldset(el);
}

/**
 * Stack of currently active traps, most recently activated last. Only the
 * topmost trap answers keys: a dialog opened over another trapped panel has
 * its own trap, and the outer one must not pull focus out of the dialog.
 * @type {FocusTrapHandle[]}
 */
const activeTraps = [];

/**
 * Each trap's container, so a trap closing underneath can tell a dialog
 * still open over it from a stale entry or one nested inside itself.
 * @type {WeakMap<FocusTrapHandle, HTMLElement>}
 */
const trapContainers = new WeakMap();

/**
 * Whether a trapped dialog is open somewhere other than inside `el`: an
 * active trap whose container is still on screen.
 * @param {Element | null} [el]
 */
export function trapOpenOutside(el) {
    return activeTraps.some((t) => {
        const c = trapContainers.get(t);
        return Boolean(c?.isConnected && shown(c) && !el?.contains(c));
    });
}

/**
 * Lets a trap closing underneath hand its return target to a trap above
 * that will otherwise return focus into the closing container.
 * @type {WeakMap<FocusTrapHandle, (from: HTMLElement, target: HTMLElement) => void>}
 */
const trapAdopters = new WeakMap();

/**
 * Create a focus trap on the given container.
 *
 * @param {HTMLElement} container
 * @param {Object} [options]
 * @param {() => void} [options.onEscape] Called when Escape is pressed.
 * @param {(e: KeyboardEvent) => boolean} [options.passEscape] When it returns true, Escape is left to whatever
 *   sits above the trap (a nested dialog, an editor popup, a key recorder taking Shift+Esc)
 *   instead of being handled here.
 * @param {HTMLElement} [options.initialFocus] Element to focus on activate (default: first focusable).
 * @returns {FocusTrapHandle}
 */
export function createFocusTrap(container, options = {}) {
    let active = false;
    // Bumped on every activate/deactivate so a pending initial-focus frame
    // from an earlier activation can tell it has been superseded.
    let focusGen = 0;
    let previousFocus = /** @type {HTMLElement|null} */ (document.activeElement);

    // A trap whose container has been hidden out from under it (a close
    // animation that finished after activation, a reopen race) must not
    // keep answering keys: it would mute every trap beneath it.
    const containerHidden = () =>
        !container.isConnected ||
        container.classList.contains('hidden') ||
        getComputedStyle(container).display === 'none';

    /** @param {KeyboardEvent} e */
    function onKeyDown(e) {
        if (activeTraps[activeTraps.length - 1] !== handle) return;
        if (!active) return;
        if (containerHidden()) {
            deactivate();
            return;
        }

        if (e.key === 'Escape') {
            if (options.passEscape?.(e)) return;
            e.preventDefault();
            e.stopPropagation();
            // A held Esc steps back once: its auto-repeat must not close
            // the next layer too (nor a dialog after a recorder took
            // Shift+Esc and handed focus on).
            if (e.repeat) return;
            options.onEscape?.();
            return;
        }

        if (e.key !== 'Tab') return;

        const focusable = getFocusableElements();
        if (focusable.length === 0) {
            e.preventDefault();
            return;
        }

        const first = focusable[0];
        const last = focusable[focusable.length - 1];

        // Focus sitting outside the container (e.g. on <body> after a click
        // on non-focusable dialog content) would otherwise tab straight out
        // behind the modal: pull it back in instead.
        if (!container.contains(document.activeElement)) {
            e.preventDefault();
            (e.shiftKey ? last : first).focus();
            return;
        }

        if (e.shiftKey) {
            if (document.activeElement === first) {
                e.preventDefault();
                last.focus();
            }
        } else if (document.activeElement === last) {
            e.preventDefault();
            first.focus();
        }
    }

    /**
     * @returns {HTMLElement[]}
     */
    function getFocusableElements() {
        const elements = /** @type {HTMLElement[]} */ (Array.from(container.querySelectorAll(FOCUSABLE)));
        return elements.filter((el) => {
            if (el.offsetParent === null && el.style.position !== 'fixed') return false;
            if (el.getAttribute('tabindex') === '-1') return false;
            if (el.closest('[inert]')) return false;
            return true;
        });
    }

    function activate() {
        if (active) return;
        // Activation is often deferred to the next frame; if the dialog
        // has already closed again by then, do not arm a trap on it.
        if (containerHidden()) return;
        active = true;
        activeTraps.push(handle);
        // Capture where to return focus — but if focus is already inside
        // the dialog (callers may focus a field before activating), keep
        // the element captured at construction instead of pointing the
        // restore at the dialog itself.
        const ae = document.activeElement;
        if (ae instanceof HTMLElement && !container.contains(ae)) previousFocus = ae;
        document.addEventListener('keydown', onKeyDown, true);

        const target = options.initialFocus || getFocusableElements()[0];
        if (target instanceof HTMLElement) {
            const gen = ++focusGen;
            requestAnimationFrame(() => {
                // The trap may have been deactivated again before this
                // frame ran; focusing now would drag focus back into a
                // dialog that is already closing.
                if (active && gen === focusGen) focusRespectingModality(target);
            });
        }
    }

    function deactivate() {
        if (!active) return;
        active = false;
        focusGen++;
        const at = activeTraps.indexOf(handle);
        // A separate dialog opened over this one is still open and keeps
        // focus; it returns focus itself when it closes. One nested inside
        // this container closes with it, so it does not count.
        const covered = at >= 0 && activeTraps.slice(at + 1).some((t) => {
            const above = trapContainers.get(t);
            return Boolean(above?.isConnected && shown(above) && !container.contains(above));
        });
        if (covered && previousFocus) {
            // The dialog above came from inside this one; once both close,
            // focus goes back to where this one was opened from.
            for (const t of activeTraps.slice(at + 1)) trapAdopters.get(t)?.(container, previousFocus);
        }
        if (at >= 0) activeTraps.splice(at, 1);
        document.removeEventListener('keydown', onKeyDown, true);

        if (previousFocus && !covered) {
            // Still there but hidden or disabled (the dialog underneath hid
            // or disabled it) counts as gone: focusing it would be a silent no-op.
            const back = previousFocus.isConnected && usable(previousFocus)
                ? previousFocus
                : focusFallback();
            if (back) focusRespectingModality(back);
        }
        previousFocus = null;
    }

    /**
     * The element focus came from is gone (a dialog underneath re-rendered
     * its buttons): land in the dialog that is still open instead of leaving
     * focus on the one closing.
     * @returns {HTMLElement | null}
     */
    function focusFallback() {
        const open = Array.from(document.querySelectorAll('[aria-modal="true"]')).filter((d) =>
            !container.contains(d) && !d.contains(container) && shown(d));
        const top = open[open.length - 1];
        if (!top) return null;
        const primary = Array.from(top.querySelectorAll('.btn-primary'))
            .find((el) => el.matches(FOCUSABLE) && usable(el));
        const any = Array.from(top.querySelectorAll(FOCUSABLE)).find(usable);
        return /** @type {HTMLElement | null} */ (primary || any || null);
    }

    function destroy() {
        deactivate();
    }

    const handle = { activate, deactivate, destroy };
    trapContainers.set(handle, container);
    trapAdopters.set(handle, (from, target) => {
        if (active && previousFocus && from.contains(previousFocus)) previousFocus = target;
    });
    return handle;
}
