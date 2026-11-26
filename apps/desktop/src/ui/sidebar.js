/**
 * Sidebar expand / collapse.
 *
 * The sidebar shows the original icons with a short label beside each one.
 * It can be collapsed back to icons only, without any toggle button taking
 * up room in the sidebar:
 *  - drag the sidebar's inline-end edge (double-click the edge toggles);
 *  - keyboard: ⌃⌘S on macOS (the standard "Show/Hide Sidebar" chord),
 *    Ctrl+B on Windows and Linux;
 *  - right-click the sidebar for a one-item menu;
 *  - windows narrower than {@link NARROW_PX} collapse automatically. Expanding
 *    there lays the sidebar over the content instead of pushing it.
 *
 * Starts collapsed; the user's choice in a wide window is remembered in localStorage.
 */

import { translations, currentLang } from '../i18n.js';
import { showContextMenu, markContextMenuAnchor } from '../utils/context-menu.js';
import { escapeHtml } from '../utils/sanitize.js';

export const STORAGE_KEY = 'zephyr.sidebar';
/** Below this window width the sidebar starts collapsed. */
export const NARROW_PX = 860;
/** Default collapsed and expanded widths; styles.css owns the real values
 * (--sidebar-w-collapsed / --sidebar-w-expanded, wider outside CJK). */
export const COLLAPSED_W = 80;
export const EXPANDED_W = 160;

/** @returns {boolean} */
export function isMacPlatform() {
    const nav = /** @type {any} */ (globalThis.navigator);
    const p = (nav?.userAgentData?.platform || nav?.platform || '').toLowerCase();
    return p.includes('mac');
}

/**
 * Whether a keydown is the sidebar toggle chord.
 * @param {KeyboardEvent} e
 * @param {boolean} mac
 * @returns {boolean}
 */
export function isToggleShortcut(e, mac) {
    if (e.repeat || e.altKey || e.shiftKey) return false;
    const key = (e.key || '').toLowerCase();
    // The physical key counts only when the layout types no Latin letter
    // there (Cyrillic, Greek, ...): on Dvorak, physical B is Ctrl+X (cut).
    const latin = /^[a-z]$/.test(key);
    const is = (/** @type {string} */ k) => key === k || (!latin && e.code === `Key${k.toUpperCase()}`);
    if (mac) return e.ctrlKey && e.metaKey && is('s');
    return e.ctrlKey && !e.metaKey && is('b');
}

/**
 * Whether a drag ending at `width` should leave the sidebar expanded.
 * Snaps to whichever state is nearer.
 * @param {number} width
 * @param {number} [min]
 * @param {number} [max]
 * @returns {boolean}
 */
export function snapExpanded(width, min = COLLAPSED_W, max = EXPANDED_W) {
    return width >= (min + max) / 2;
}

/**
 * @param {string} name
 * @param {number} fallback
 * @returns {number}
 */
function cssPx(name, fallback) {
    const v = parseFloat(getComputedStyle(document.documentElement).getPropertyValue(name));
    return Number.isFinite(v) && v > 0 ? v : fallback;
}

/**
 * Whether the shortcut should be left to whatever has focus: a text field or
 * editor (Ctrl+B is bold, ⌃⌘S can be save), or any open modal dialog,
 * which covers the sidebar anyway.
 * @param {KeyboardEvent} e
 * @returns {boolean}
 */
export function shortcutBelongsElsewhere(e) {
    if (e.defaultPrevented) return true;
    const t = e.target;
    if (t instanceof Element && t.closest('input, textarea, select, [contenteditable]:not([contenteditable="false"]), .cm-editor')) return true;
    return hasOpenModal();
}

function hasOpenModal() {
    // A dialog counts as open only when neither it nor a wrapper is hidden:
    // some panels keep aria-modal after their backdrop is hidden.
    return [...document.querySelectorAll('[aria-modal="true"]')].some(
        (el) => !el.closest('.hidden, [hidden]'),
    );
}

/** The body is scaled by --ui-scale; layout sizes are its CSS pixels. */
function uiScale() {
    const v = parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--ui-scale'));
    return Number.isFinite(v) && v > 0 ? v : 1;
}

/** @returns {'expanded' | 'collapsed' | null} */
function readSaved() {
    try {
        const v = localStorage.getItem(STORAGE_KEY);
        return v === 'expanded' || v === 'collapsed' ? v : null;
    } catch {
        return null;
    }
}

/** @param {'expanded' | 'collapsed'} v */
function save(v) {
    try { localStorage.setItem(STORAGE_KEY, v); } catch { /* storage unavailable */ }
}

/** @returns {Record<string, string>} */
function strings() {
    return /** @type {any} */ (translations)[currentLang] || translations.en;
}

/**
 * Wire up the sidebar. Returns a cleanup function.
 * @returns {() => void}
 */
export function initSidebar() {
    const nav = document.getElementById('sidebar-nav');
    if (!nav) return () => {};
    const root = document.documentElement;
    const mac = isMacPlatform();
    const shortcutLabel = mac ? '⌃⌘S' : 'Ctrl+B';

    const isNarrow = () => window.innerWidth / uiScale() < NARROW_PX;
    /** True while expanded in a narrow window, where it overlays the content. */
    let overlayOpen = false;
    let widePreference = readSaved() === 'expanded';

    /**
     * @param {boolean} expanded
     * @param {{ instant?: boolean, persist?: boolean }} [opts]
     */
    const apply = (expanded, opts = {}) => {
        if (opts.instant) {
            root.classList.add('sidebar-instant');
            requestAnimationFrame(() => requestAnimationFrame(() => root.classList.remove('sidebar-instant')));
        }
        const narrow = isNarrow();
        overlayOpen = expanded && narrow;
        root.classList.toggle('sidebar-expanded', expanded);
        root.classList.toggle('sidebar-overlay', overlayOpen);
        nav.dataset.expanded = expanded ? 'true' : 'false';
        document.dispatchEvent(new CustomEvent('zephyr:sidebar-change'));
        // Only a choice made in a wide window is remembered: auto-collapse
        // and the temporary overlay must not overwrite it.
        if (opts.persist && !narrow) {
            widePreference = expanded;
            save(expanded ? 'expanded' : 'collapsed');
        }
    };

    const isExpanded = () => root.classList.contains('sidebar-expanded');
    const toggle = () => apply(!isExpanded(), { persist: true });
    // Collapsed (icons only) until the user expands it once in a wide window.
    const preferred = () => widePreference;

    apply(!isNarrow() && preferred(), { instant: true });

    // --- Edge handle ---------------------------------------------------
    const edge = document.createElement('div');
    edge.className = 'sidebar-edge';
    edge.setAttribute('aria-hidden', 'true');
    nav.appendChild(edge);

    /** @type {{ id: number, startX: number, startW: number, startExpanded: boolean, rtl: boolean, moved: boolean, min: number, max: number, scale: number } | null} */
    let drag = null;
    const stopDrag = () => {
        if (!drag) return;
        const id = drag.id;
        drag = null;
        root.classList.remove('sidebar-dragging');
        nav.style.removeProperty('--sidebar-drag-w');
        edge.releasePointerCapture?.(id);
    };

    /** @param {PointerEvent} e */
    const onDown = (e) => {
        // One pointer drives a drag; a second finger or pen is ignored.
        if (e.button !== 0 || drag) return;
        e.preventDefault();
        const rtl = getComputedStyle(nav).direction === 'rtl';
        const scale = uiScale();
        drag = {
            id: e.pointerId,
            startExpanded: isExpanded(),
            startX: e.clientX,
            // Rendered pixels -> CSS pixels, to match the clamp and --sidebar-drag-w.
            startW: nav.getBoundingClientRect().width / scale,
            scale,
            rtl,
            moved: false,
            min: cssPx('--sidebar-w-collapsed', COLLAPSED_W),
            max: cssPx('--sidebar-w-expanded', EXPANDED_W),
        };
        edge.setPointerCapture?.(e.pointerId);
        root.classList.add('sidebar-dragging');
        // In a narrow window the sidebar overlays the content while dragged,
        // so the page does not reflow under the pointer. Pin the current width
        // first so the overlay's offset matches it from the first frame.
        if (isNarrow()) {
            overlayOpen = true;
            nav.style.setProperty('--sidebar-drag-w', `${drag.startW}px`);
            root.classList.add('sidebar-overlay');
        }
    };
    /** @param {PointerEvent} e */
    const onMove = (e) => {
        if (!drag || e.pointerId !== drag.id) return;
        const dx = ((e.clientX - drag.startX) / drag.scale) * (drag.rtl ? -1 : 1);
        if (Math.abs(dx) > 3) drag.moved = true;
        if (!drag.moved) return;
        const w = Math.max(drag.min, Math.min(drag.max, drag.startW + dx));
        nav.style.setProperty('--sidebar-drag-w', `${w}px`);
        root.classList.toggle('sidebar-expanded', snapExpanded(w, drag.min, drag.max));
    };
    /** @param {PointerEvent} e */
    const onUp = (e) => {
        if (!drag || e.pointerId !== drag.id) return;
        if (e.type === 'pointerup') onMove(e);
        const { moved, min, max, startExpanded } = drag;
        const w = parseFloat(nav.style.getPropertyValue('--sidebar-drag-w')) || drag.startW;
        drag = null;
        edge.releasePointerCapture?.(e.pointerId);
        root.classList.remove('sidebar-dragging');
        nav.style.removeProperty('--sidebar-drag-w');
        // Cancelled (the system took the pointer): back to how it was, unsaved.
        if (e.type === 'pointercancel' || e.type === 'lostpointercapture') apply(startExpanded);
        else apply(moved ? snapExpanded(w, min, max) : isExpanded(), { persist: moved });
    };
    const onDbl = () => toggle();
    edge.addEventListener('pointerdown', onDown);
    edge.addEventListener('pointermove', onMove);
    edge.addEventListener('pointerup', onUp);
    edge.addEventListener('pointercancel', onUp);
    // Capture taken away mid-drag (window lost focus): cancelled, not stuck.
    edge.addEventListener('lostpointercapture', onUp);
    edge.addEventListener('dblclick', onDbl);

    // --- Keyboard shortcut -----------------------------------------------
    /** @param {KeyboardEvent} e */
    const onKey = (e) => {
        if (isToggleShortcut(e, mac) && !shortcutBelongsElsewhere(e)) {
            const expanded = !(drag?.startExpanded ?? isExpanded());
            stopDrag();
            e.preventDefault();
            apply(expanded, { persist: true });
        } else if (e.key === 'Escape' && overlayOpen && !e.defaultPrevented && !hasOpenModal()) {
            e.preventDefault();
            stopDrag();
            apply(false);
        }
    };
    document.addEventListener('keydown', onKey);

    // --- Context menu ----------------------------------------------------
    /** @param {MouseEvent} e */
    const onContext = (e) => {
        e.preventDefault();
        e.stopPropagation();
        const t = strings();
        const expanded = !isExpanded();
        const label = expanded ? t.sidebarExpand : t.sidebarCollapse;
        showContextMenu(e, [{
            className: 'sidebar-menu-item w-full flex items-center gap-2 px-3 py-2 text-sm text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] hover:text-[var(--text-primary)] cursor-pointer',
            html: `<span>${escapeHtml(label || '')}</span><span class="sidebar-menu-kbd">${escapeHtml(shortcutLabel)}</span>`,
            action: () => { stopDrag(); apply(expanded, { persist: true }); },
        }]);
    };
    /** Handle keyboard menu requests explicitly rather than infer their mouse button. @param {KeyboardEvent} e */
    const onContextKey = (e) => {
        if (e.key !== 'ContextMenu' && !(e.key === 'F10' && e.shiftKey)) return;
        const anchor = document.activeElement;
        if (!(anchor instanceof HTMLElement) || !nav.contains(anchor)) return;
        e.preventDefault();
        e.stopPropagation();
        const event = new MouseEvent('contextmenu', { cancelable: true });
        markContextMenuAnchor(event, anchor);
        onContext(event);
    };
    nav.addEventListener('contextmenu', onContext);
    nav.addEventListener('keydown', onContextKey);

    // --- Overlay: picking a page or clicking outside closes it -------------
    /** @param {MouseEvent} e */
    const onDocClick = (e) => {
        if (!overlayOpen) return;
        const target = /** @type {Node | null} */ (e.target);
        if (target instanceof Element && target.closest('.sidebar-menu-item')) return;
        if (target && nav.contains(target) && !(target instanceof Element && target.closest('.nav-btn'))) return;
        stopDrag();
        apply(false);
    };
    document.addEventListener('click', onDocClick, true);

    // --- Window resize: auto-collapse below NARROW_PX ----------------------
    let wasNarrow = isNarrow();
    const onResize = () => {
        const narrow = isNarrow();
        if (narrow === wasNarrow) return;
        stopDrag();
        wasNarrow = narrow;
        apply(narrow ? false : preferred(), { instant: true });
    };
    window.addEventListener('resize', onResize);
    // A UI scale change in settings changes the layout width without a resize.
    const scaleObserver = new MutationObserver(onResize);
    scaleObserver.observe(root, { attributes: true, attributeFilter: ['style'] });

    return () => {
        if (drag) {
            const restore = drag.startExpanded;
            stopDrag();
            apply(restore);
        }
        edge.remove();
        document.removeEventListener('keydown', onKey);
        document.removeEventListener('click', onDocClick, true);
        nav.removeEventListener('contextmenu', onContext);
        nav.removeEventListener('keydown', onContextKey);
        window.removeEventListener('resize', onResize);
        scaleObserver.disconnect();
    };
}
