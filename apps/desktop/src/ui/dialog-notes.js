// @ts-check
/**
 * Pieces shared by the dialogs that show Markdown notes from the project
 * (the update dialog's release notes, official notices): the card shell, the
 * status head, the button row, Markdown rendering and how links in the notes
 * open.
 *
 * @module ui/dialog-notes
 */

import { openUrl } from '../api.js';
import { escapeHtml, sanitizeHtml } from '../utils/sanitize.js';
import { markdownToHtml } from '../utils/markdown.js';
import { createFocusTrap, trapOpenOutside } from '../utils/focus-trap.js';
import { settingsLogger } from '../utils/logger.js';

export const RELEASES_URL = 'https://github.com/Juwan-Hwang/Zephyr/releases/latest';

export const ICONS = {
    spinner: '<svg class="animate-spin w-5 h-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" aria-hidden="true"><path d="M21 12a9 9 0 1 1-6.219-8.56"/></svg>',
    check: '<svg class="w-5 h-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 6 9 17l-5-5"/></svg>',
    arrow: '<svg class="w-5 h-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3v12"/><path d="m7 10 5 5 5-5"/><path d="M5 21h14"/></svg>',
    alert: '<svg class="w-5 h-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M12 8v4"/><path d="M12 16h.01"/></svg>',
    info: '<svg class="w-5 h-5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"/><path d="M12 16v-4"/><path d="M12 8h.01"/></svg>',
};

/**
 * The address a link in the notes opens in the browser, or '' for none. A
 * relative link resolves against the releases page, as on GitHub; an in-page
 * fragment or a non-web scheme opens nothing.
 * @param {string} href
 */
export function releaseNoteHref(href) {
    if (!href || href.startsWith('#')) return '';
    try {
        const url = new URL(href, RELEASES_URL);
        return url.protocol === 'https:' || url.protocol === 'http:' ? url.href : '';
    } catch {
        return '';
    }
}

/**
 * Markdown notes as sanitized HTML, ready for an `.upd-notes` block.
 * @param {string} md
 */
export function notesHtml(md) {
    return md ? sanitizeHtml(markdownToHtml(md)) : '';
}

/**
 * Open a clicked link inside `.upd-notes` in the system browser, never inside
 * the app. Returns whether the click was on such a link (and was handled).
 * @param {Event} e
 */
export function handleNotesLinkClick(e) {
    const target = /** @type {HTMLElement} */ (e.target);
    const link = target?.closest?.('.upd-notes a');
    if (!link) return false;
    e.preventDefault();
    const href = releaseNoteHref(link.getAttribute('href') || '');
    if (href) openUrl(href).catch((err) => settingsLogger.warn('Failed to open note link', err));
    return true;
}

/**
 * @param {'accent'|'success'|'danger'|'warning'|'muted'} tone
 * @param {string} icon
 * @param {string} title
 * @param {string} [sub]
 */
export function statusHead(tone, icon, title, sub = '') {
    return `<div class="upd-head">
        <div class="upd-badge" data-tone="${tone}">${icon}</div>
        <div class="min-w-0">
            <p class="upd-title">${escapeHtml(title)}</p>
            ${sub ? `<p class="upd-sub">${escapeHtml(sub)}</p>` : ''}
        </div>
    </div>`;
}

/**
 * The button row's markup.
 * @param {{ id: string, label: string, kind: 'primary'|'ghost' }[]} actions
 */
export function actionsHtml(actions) {
    return actions.map((a) => `<button type="button" id="${a.id}" class="${a.kind === 'primary' ? 'btn-primary' : 'btn-ghost'}">${escapeHtml(a.label)}</button>`).join('');
}

/**
 * The dialog's overlay and card: a title row with a close button, a polite
 * status line for screen readers, a scrolling body and a button row. Ids are
 * `${prefix}-dialog-title`, `${prefix}-x`, `${prefix}-status`,
 * `${prefix}-body` and `${prefix}-actions`.
 * @param {{ id: string, prefix: string, title: string, closeLabel: string }} opts
 */
export function createDialogShell({ id, prefix, title, closeLabel }) {
    const el = document.createElement('div');
    el.id = id;
    // One step under the shared modal, so a confirmation (a deep link, say)
    // that opens while this dialog is up shows on top of it.
    el.style.zIndex = 'calc(var(--z-modal) - 1)';
    el.dataset.notesDialog = '';
    el.className = 'fixed inset-0 flex items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md';
    // eslint-disable-next-line no-unsanitized/property -- static markup, title and label escaped
    el.innerHTML = `
        <div class="upd-card glass-card dialog-card" role="dialog" aria-modal="true" aria-labelledby="${prefix}-dialog-title">
            <div class="flex items-center justify-between">
                <h3 id="${prefix}-dialog-title" class="dialog-title">${escapeHtml(title)}</h3>
                <button type="button" id="${prefix}-x" class="dialog-close" aria-label="${escapeHtml(closeLabel)}">
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><path d="M18 6L6 18M6 6l12 12"/></svg>
                </button>
            </div>
            <p id="${prefix}-status" class="sr-only" aria-live="polite"></p>
            <div id="${prefix}-body" class="upd-body custom-scrollbar"></div>
            <div id="${prefix}-actions" class="upd-actions"></div>
        </div>`; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    el.querySelector('.upd-card')?.addEventListener('wheel', (e) => e.stopPropagation(), { passive: true });
    return el;
}

/**
 * Put a dialog shell on the page and trap focus in it. Escape closes it,
 * unless a shared modal is open on top, which owns Escape then.
 * @param {HTMLElement} el
 * @param {() => void} onEscape
 */
export function mountDialog(el, onEscape) {
    document.body.appendChild(el);
    document.body.style.overflow = 'hidden';
    return createFocusTrap(el, {
        onEscape,
        passEscape: () => {
            const shared = document.getElementById('modal-bg');
            return !!shared && !shared.classList.contains('hidden');
        },
    });
}

/**
 * Take a dialog shell off the page. Page scrolling comes back only when no
 * other such dialog, and no shared modal, is still showing.
 * @param {HTMLElement} el
 */
export function unmountDialog(el) {
    el.remove();
    const shared = document.getElementById('modal-bg');
    const sharedUp = !!shared && !shared.classList.contains('hidden');
    if (!sharedUp && !document.querySelector('[data-notes-dialog]')) document.body.style.overflow = '';
}

/**
 * Whether another dialog is up: any modal (the shared one, a settings editor,
 * a panel) that neither it nor a wrapper hides, any other dialog holding a
 * focus trap, or another notes dialog.
 */
export function otherDialogOpen() {
    const notice = document.getElementById('notice-dialog');
    const modalUp = [...document.querySelectorAll('[aria-modal="true"]')].some(
        (el) => !notice?.contains(el) && !el.closest('.hidden, [hidden]'),
    );
    // Some editors trap focus without aria-modal (the subscription editor).
    return modalUp || trapOpenOutside(notice) || !!document.querySelector('[data-notes-dialog]:not(#notice-dialog)');
}
