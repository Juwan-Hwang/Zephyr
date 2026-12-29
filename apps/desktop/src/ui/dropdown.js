// @ts-check
/**
 * Custom dropdown component that mirrors a hidden native <select>.
 * Supports portal positioning, wheel event passthrough, and keyboard navigation.
 */

import { scrollByDelta, stopSmoothScrollAround } from './smooth-scroll.js';

/**
 * Whether an element is laid out (not display:none itself or through an ancestor,
 * and not visibility:hidden), so focus() on it can succeed.
 * @param {Element} el
 */
function isRendered(el) {
    const view = el.ownerDocument.defaultView;
    if (!view) return true;
    if (view.getComputedStyle(el).visibility === 'hidden') return false;
    for (let node = /** @type {Element|null} */ (el); node; node = node.parentElement) {
        if (view.getComputedStyle(node).display === 'none') return false;
    }
    return true;
}

/**
 * Initialize a custom dropdown.
 * @param {Object} opts
 * @param {string} opts.wrapId - Wrapper div id
 * @param {string} opts.triggerId - Button trigger id
 * @param {string} opts.menuId - Dropdown menu div id
 * @param {string} opts.labelId - Label span id inside trigger
 * @param {string} opts.selectId - Hidden native select id
 * @param {Function} [opts.onChange] - Callback when selection changes
 * @param {string} [opts.optionAttr='data-value'] - Attribute to match options
 * @returns {{ setValue: Function, getValue: Function, syncUI: Function, dispose: Function }|undefined}
 */
export function initCustomDropdown({ wrapId, triggerId, menuId, labelId, selectId, onChange, optionAttr = 'data-value' }) {
    const wrap = document.getElementById(wrapId);
    const trigger = document.getElementById(triggerId);
    const menu = document.getElementById(menuId);
    const label = document.getElementById(labelId);
    const select = /** @type {HTMLSelectElement|null} */ (document.getElementById(selectId));
    if (!wrap || !trigger || !menu || !label || !select) return;

    // Prevent duplicate initialization
    if (wrap.dataset.dropdownInit) return;
    wrap.dataset.dropdownInit = '1';

    // AbortController for clean removal of all event listeners
    const ac = new AbortController();
    const { signal } = ac;

    const arrow = trigger.querySelector('.dropdown-arrow');
    let isPortalActive = false;
    let cachedScrollParent = /** @type {Element|null} */ (null);

    // Capture the nearest scrollable ancestor of the dropdown *before* the
    // menu is portaled to <body>.  Once portaled, the menu's DOM parent is
    // <body>, so traversing up from the menu would never reach the settings
    // panel.  We need this reference for the wheel-passthrough fallback below.
    // Returns the nearest ancestor with overflow-y auto/scroll that also has
    // overflow content (scrollHeight > clientHeight).  If the nearest overflow
    // ancestor can't scroll, keep walking to find one that can.
    const getScrollParent = (/** @type {Element|null} */ el) => {
        let node = el?.parentElement;
        while (node) {
            const { overflowY } = getComputedStyle(node);
            if (overflowY === 'auto' || overflowY === 'scroll') {
                if (node.scrollHeight > node.clientHeight) return node;
            }
            node = node.parentElement;
        }
        return null;
    };

    // Position the menu relative to the trigger (used when portaled to body)
    const positionMenu = () => {
        const rect = trigger.getBoundingClientRect();
        // body has transform: scale(var(--ui-scale)), which makes fixed positioning
        // relative to the body instead of the viewport. getBoundingClientRect returns
        // visual (scaled) coordinates, but fixed left/top inside a transformed container
        // are in the container's coordinate space. Divide by ui-scale to compensate.
        const uiScale = parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--ui-scale')) || 1;
        menu.style.position = 'fixed';
        menu.style.insetInlineStart = 'auto';
        menu.style.insetInlineEnd = 'auto';
        menu.style.left = `${rect.left / uiScale}px`;
        menu.style.top = `${(rect.bottom + 6) / uiScale}px`;
        menu.style.width = `${rect.width / uiScale}px`;
        menu.style.zIndex = '99999';
    };

    // ── Wheel scroll handling ──────────────────────────────────────
    // Two modes depending on whether the menu itself can scroll:
    //
    // 1. Menu HAS scrollable content (e.g. language dropdown with 14 items
    //    and max-h-[300px]):
    //    Let .menu-scroll handle native scrolling. Call stopPropagation()
    //    so the wheel event doesn't leak to the background page.
    //
    // 2. Menu content fits without scrolling (e.g. fake-client dropdown
    //    with only 5 items, no max-height):
    //    The menu is portaled to <body> as a sibling of the settings panel,
    //    so natural scroll-chaining can't reach the background. Manually
    //    pass the wheel delta to the nearest scrollable ancestor so the
    //    user can still scroll the settings page behind the dropdown.
    //
    // DO NOT DELETE the passthrough branch — it is required for short
    // dropdowns like fake-client. Only the first branch (canScroll) is
    // the scroll-penetration fix added for long dropdowns like language.
    // ──────────────────────────────────────────────────────────────
    menu.addEventListener('wheel', (e) => {
        const scrollContainer = menu.querySelector('.menu-scroll');
        const canScroll = scrollContainer && scrollContainer.scrollHeight > scrollContainer.clientHeight;
        if (canScroll) {
            // Menu has scrollable content — block passthrough so scrolling
            // stays inside the menu and doesn't leak to the background.
            // overscroll-behavior:contain on .menu-scroll (CSS) prevents
            // scroll chaining when the menu reaches its top/bottom edge.
            e.stopPropagation();
            // The menu sits in <body>, so a page still gliding behind it
            // never sees this wheel: stop that glide here (through the
            // wrapper, which stays in the page), or the page would carry the
            // menu away from the pointer while its options scroll.
            stopSmoothScrollAround(wrap);
        } else {
            // Menu content fits — use the cached scroll parent from
            // openMenu(), but re-walk if it's no longer scrollable
            // (content may have changed since open).
            let target = cachedScrollParent;
            if (!target || target.scrollHeight <= target.clientHeight) {
                target = getScrollParent(wrap);
                cachedScrollParent = target;
            }
            if (target) {
                e.preventDefault();
                // Normalize deltaMode: browsers may report deltas in lines (1)
                // or pages (2) instead of pixels (0). Convert to pixels so
                // scrollBy scrolls the right amount regardless of platform.
                let dy = e.deltaY;
                if (e.deltaMode === 1) {          // DOM_DELTA_LINE
                    dy *= 16;                    // CSS default line height
                } else if (e.deltaMode === 2) {  // DOM_DELTA_PAGE
                    dy *= target.clientHeight;
                }
                // A page that glides (ui/smooth-scroll.js) takes the delta on
                // its own curve, so the page moves the same way under the
                // menu as beside it; otherwise scrollBy 'auto' (not 'smooth')
                // so successive wheel events apply immediately without
                // queued animation conflicts.
                scrollByDelta(/** @type {HTMLElement} */ (target), dy, e);
            }
        }
    }, { passive: false, signal });

    const closeMenu = () => {
        menu.classList.add('hidden');
        if (arrow) arrow.classList.remove('rotate-180');
        trigger.classList.remove('border-[var(--zephyr-border-strong)]');
        // Return from portal
        if (isPortalActive) {
            isPortalActive = false;
            menu.style.position = '';
            menu.style.left = '';
            menu.style.insetInlineStart = '';
            menu.style.insetInlineEnd = '';
            menu.style.top = '';
            menu.style.width = '';
            menu.style.zIndex = '';
            wrap.appendChild(menu);
        }
    };

    const openMenu = () => {
        menu.classList.remove('hidden');
        // Cache scroll parent on open — avoids re-walking the DOM on
        // every wheel event (getComputedStyle is not free).
        cachedScrollParent = getScrollParent(wrap);
        if (arrow) arrow.classList.add('rotate-180');
        trigger.classList.add('border-[var(--zephyr-border-strong)]');
        // Portal to body to escape any parent stacking context
        if (!isPortalActive) {
            isPortalActive = true;
            positionMenu();
            document.body.appendChild(menu);
        } else {
            positionMenu();
        }
    };

    const syncUI = () => {
        // Compare values directly: a name with a quote would break an attribute selector.
        const opt = Array.from(select.options).find((o) => o.value === select.value);
        if (label && opt) {
            const activeBtn = Array.from(menu.querySelectorAll(`[${optionAttr}]`))
                .find((item) => item.getAttribute(optionAttr) === select.value);
            label.textContent = activeBtn?.getAttribute('data-label') || opt.textContent || select.value;
        }
        menu.querySelectorAll(`[${optionAttr}]`).forEach(item => {
            item.classList.toggle('active', item.getAttribute(optionAttr) === select.value);
        });
    };

    // Hover highlight — skip disabled items
    menu.querySelectorAll(`[${optionAttr}]`).forEach(item => {
        item.addEventListener('mouseenter', () => {
            menu.querySelectorAll(`[${optionAttr}]`).forEach(i => i.classList.remove('active'));
            if (item.matches(':disabled, [disabled], [aria-disabled="true"]')) return;
            item.classList.add('active');
        }, { signal });
    });
    menu.addEventListener('mouseleave', syncUI, { signal });

    // Keyboard: the menu is portalled to <body>, outside any dialog's focus trap,
    // so it moves focus itself (arrows, Home/End) and hands it back on close.
    const enabledItems = () => /** @type {HTMLElement[]} */ (Array.from(menu.querySelectorAll(`[${optionAttr}]`)))
        .filter((item) => !item.matches(':disabled, [disabled], [aria-disabled="true"]'));
    const focusItem = (/** @type {number} */ delta) => {
        const items = enabledItems();
        if (items.length === 0) return;
        const at = items.indexOf(/** @type {HTMLElement} */ (document.activeElement));
        let next;
        if (at < 0) {
            const current = items.findIndex((item) => item.getAttribute(optionAttr) === select.value);
            next = Math.max(current, 0);
        } else {
            next = (at + delta + items.length) % items.length;
        }
        items[next].focus();
    };
    const closeToTrigger = () => {
        const hadFocus = menu.contains(document.activeElement);
        closeMenu();
        if (hadFocus) trigger.focus();
    };
    /**
     * Tab from an open menu: close it and move on from the trigger, the way a native
     * select does, staying inside the trigger's dialog (whose trap can't see the menu).
     * @param {boolean} backwards
     */
    const tabOutOfMenu = (backwards) => {
        closeToTrigger();
        const scope = trigger.closest('[role="dialog"], dialog') || document.body;
        const tabbables = /** @type {HTMLElement[]} */ (Array.from(scope.querySelectorAll(
            'a[href], button, input, select, textarea, [tabindex]'
        ))).filter((el) => el === trigger || (
            el !== select && !menu.contains(el) && el.tabIndex >= 0
            && !el.matches(':disabled, [type="hidden"]') && !el.closest('.hidden, [hidden], [inert]')
        ));
        const at = tabbables.indexOf(trigger);
        if (at < 0 || tabbables.length < 2) return;
        const inDialog = scope !== document.body;
        const step = backwards ? -1 : 1;
        // Rows hidden with an inline display:none (portable mode) or a hidden ancestor
        // can't take focus; skip them so the Tab still lands somewhere.
        for (let i = 1; i < tabbables.length; i++) {
            let next = at + step * i;
            if (next < 0 || next >= tabbables.length) {
                if (!inDialog) return;
                next = (next + tabbables.length) % tabbables.length;
            }
            const candidate = tabbables[next];
            if (!isRendered(candidate)) continue;
            candidate.focus();
            if (document.activeElement === candidate) return;
        }
    };

    // Toggle — guard against disabled trigger (non-native elements don't block clicks)
    trigger.addEventListener('click', (e) => {
        if (trigger.matches(':disabled, [disabled], [aria-disabled="true"]')) {
            e.preventDefault();
            e.stopPropagation();
            return;
        }
        e.stopPropagation();
        if (!menu.classList.contains('hidden')) { closeMenu(); return; }
        openMenu();
        // detail 0: activated with Enter / Space rather than a pointer.
        if (e.detail === 0) focusItem(0);
    }, { signal });

    trigger.addEventListener('keydown', (e) => {
        if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
        if (trigger.matches(':disabled, [disabled], [aria-disabled="true"]')) return;
        e.preventDefault();
        if (menu.classList.contains('hidden')) openMenu();
        focusItem(0);
    }, { signal });

    menu.addEventListener('keydown', (e) => {
        if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
            e.preventDefault();
            focusItem(e.key === 'ArrowDown' ? 1 : -1);
        } else if (e.key === 'Home' || e.key === 'End') {
            e.preventDefault();
            const items = enabledItems();
            items[e.key === 'Home' ? 0 : items.length - 1]?.focus();
        } else if (e.key === 'Tab') {
            e.preventDefault();
            e.stopPropagation();
            tabOutOfMenu(e.shiftKey);
        }
    }, { signal });

    // Escape from the open menu closes the menu, not the dialog around its trigger. A dialog's
    // focus trap listens on document in the capture phase, before the menu sees the key, so
    // take it earlier, on window. A pointer click opens the menu with focus left on the
    // trigger, so Escape there counts as from the menu too.
    window.addEventListener('keydown', (e) => {
        if (e.key !== 'Escape' || menu.classList.contains('hidden')) return;
        if (!(e.target instanceof Node) || !(menu.contains(e.target) || trigger.contains(e.target))) return;
        e.preventDefault();
        e.stopPropagation();
        closeToTrigger();
    }, { capture: true, signal });

    // Option click — guard against disabled items (non-native elements
    // don't block click events natively even with aria-disabled="true")
    menu.querySelectorAll(`[${optionAttr}]`).forEach(item => {
        item.addEventListener('click', (e) => {
            if (item.matches(':disabled, [disabled], [aria-disabled="true"]')) {
                e.preventDefault();
                e.stopPropagation();
                return;
            }
            e.stopPropagation();
            const val = item.getAttribute(optionAttr);
            if (val === null || val === select.value) { closeToTrigger(); return; }
            select.value = val;
            syncUI();
            closeToTrigger();
            if (onChange) onChange(val, select);
        }, { signal });
    });

    // Close on outside click / Escape
    /** @param {MouseEvent} e */
    const onDocClick = (e) => {
        if (!(e.target instanceof Element)) return;
        if (!e.target.closest(`#${wrapId}`) && !e.target.closest(`#${menuId}`)) closeMenu();
    };
    /** @param {KeyboardEvent} e */
    const onDocKeydown = (e) => {
        if (e.key === 'Escape') closeMenu();
    };

    // Reposition on window resize/scroll while open
    const onWinResize = () => { if (!menu.classList.contains('hidden')) positionMenu(); };
    const onWinScroll = () => { if (!menu.classList.contains('hidden')) positionMenu(); };

    document.addEventListener('click', onDocClick, { signal });
    document.addEventListener('keydown', onDocKeydown, { signal });
    window.addEventListener('resize', onWinResize, { signal });
    window.addEventListener('scroll', onWinScroll, { capture: true, passive: true, signal });

    // Initial sync
    syncUI();

    return {
        setValue: (/** @type {string} */ val) => { select.value = val; syncUI(); },
        getValue: () => select.value,
        syncUI,
        dispose: () => {
            // Abort all listeners (document, window, trigger, menu, options)
            ac.abort();
            closeMenu();
            delete wrap.dataset.dropdownInit;
        },
    };
}
