// @ts-check
/**
 * Corner resize hot zones for the undecorated window (#2439).
 *
 * With `decorations: false` the WebView covers the whole window, so on
 * Windows/Linux only a pixel or two at each corner still reaches the OS
 * resize border. Four transparent 12×12 blocks pinned to the corners hand
 * a primary-button press to the OS via startResizeDragging, which then
 * runs the resize exactly like a native frame would.
 *
 * Not created on macOS: AppKit already resizes a borderless resizable
 * window from its edges and corners, and tao returns NotSupported for
 * drag_resize_window there. Hidden by CSS while html.is-maximized.
 *
 * @module ui/window-resize-corners
 */

import { getCurrentWindow } from '../api.js';
import { uiLogger } from '../utils/logger.js';

/** @typedef {'NorthWest'|'NorthEast'|'SouthWest'|'SouthEast'} ResizeCorner */

/** Corner key (data-corner) → resize direction passed to the window plugin. */
/** @type {ReadonlyArray<readonly [string, ResizeCorner]>} */
export const RESIZE_CORNERS = Object.freeze([
    ['nw', 'NorthWest'],
    ['ne', 'NorthEast'],
    ['sw', 'SouthWest'],
    ['se', 'SouthEast'],
]);

/**
 * Whether the page runs on macOS, where the OS already resizes the window.
 * @returns {boolean}
 */
function isMac() {
    return typeof navigator !== 'undefined'
        && String(navigator.platform || '').toLowerCase().includes('mac');
}

/**
 * Create the four corner hot zones. They are appended to <html> rather
 * than <body>: body carries the UI-scale transform, which would turn
 * position:fixed into body-relative and scale the 12 px size.
 *
 * @returns {() => void} Removes the hot zones again.
 */
export function initResizeCorners() {
    if (isMac()) return () => {};
    const root = document.documentElement;
    /** @type {HTMLElement[]} */
    const zones = [];
    for (const [key, direction] of RESIZE_CORNERS) {
        // A stale set (e.g. re-init after a hot reload) is replaced, not doubled.
        root.querySelector(`:scope > .window-resize-corner[data-corner="${key}"]`)?.remove();
        const zone = document.createElement('div');
        zone.className = 'window-resize-corner';
        zone.dataset.corner = key;
        zone.setAttribute('aria-hidden', 'true');
        zone.addEventListener('pointerdown', (e) => {
            if (e.button !== 0) return; // primary button only
            if (root.classList.contains('is-maximized')) return;
            e.preventDefault();
            e.stopPropagation();
            // startResizeDragging throws synchronously without IPC; the
            // Promise wrapper turns that into a rejection too.
            Promise.resolve()
                .then(() => getCurrentWindow().startResizeDragging(direction))
                .catch((err) => uiLogger.warn('Failed to start window resize', err));
        });
        root.appendChild(zone);
        zones.push(zone);
    }
    return () => { for (const zone of zones) zone.remove(); };
}
