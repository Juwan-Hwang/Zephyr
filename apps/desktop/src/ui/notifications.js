// @ts-check
/**
 * Notification, Modal, and Confirm Modal UI components.
 * Extracted from ui.js for modularity.
 */

import { createFocusTrap } from '../utils/focus-trap.js';
import { dialogEnter, dialogLeave } from './dialog-motion.js';
import { sanitizeHtml } from '../utils/sanitize.js';
import { translations } from '../i18n.js';
import { appStore } from './state.js';
import { forwardToBackend } from '../utils/frontend-log.js';
import { pasteWithFeedback, renderPasteButtonHtml } from '../utils/clipboard.js';

/**
 * Show a toast notification.
 * @param {string} message
 * @param {'info'|'success'|'error'|'warning'} type
 * @param {string|null} title
 */
/** @type {Record<string, number>} Priority map — lower = higher priority */
const NOTIFICATION_PRIORITY = {
    error: 0,
    warning: 1,
    info: 2,
    success: 3,
};

/** @type {number} Max simultaneous notifications */
const MAX_NOTIFICATIONS = 5;

/**
 * The toast to drop at capacity: the least important tier is last, and within a
 * tier toasts are in arrival order, so its first member is the oldest one.
 * @param {HTMLElement} container
 * @returns {HTMLElement|null}
 */
function oldestOfLowestTier(container) {
    const last = /** @type {HTMLElement|null} */ (container.lastElementChild);
    if (!last) return null;
    let victim = last;
    let prev = /** @type {HTMLElement|null} */ (last.previousElementSibling);
    while (prev && prev.dataset.priority === last.dataset.priority) {
        victim = prev;
        prev = /** @type {HTMLElement|null} */ (prev.previousElementSibling);
    }
    return victim;
}

/**
 * @param {string} message
 * @param {'info'|'success'|'warning'|'error'} [type]
 * @param {string|null} [title]
 * @param {{ log?: boolean }} [opts] - `log: false` skips app-log forwarding
 *        (use when the toast is triggered by a backend event that's already logged).
 */
export function showNotification(message, type = 'info', title = null, { log = true } = {}) {
    const container = document.getElementById('notif-container');
    if (!container) return;

    // At capacity, drop the oldest of the least important toasts. Children are
    // kept in priority order (errors first). When everything shown
    // outranks the new toast, the new one is the least important: skip it.
    const incomingPriority = NOTIFICATION_PRIORITY[type] ?? 2;
    while (container.children.length >= MAX_NOTIFICATIONS) {
        const victim = oldestOfLowestTier(container);
        if (!victim) break;
        if (Number(victim.dataset.priority) < incomingPriority) {
            if (log) _forwardNotification(type, title, message);
            return;
        }
        victim.remove();
    }

    const notif = document.createElement('div');
    notif.className = 'toast glass-card transition-all duration-[var(--zephyr-time-page)] notif-offscreen opacity-0 min-w-0';
    notif.dataset.type = type in NOTIFICATION_PRIORITY ? type : 'info';
    notif.dataset.priority = String(NOTIFICATION_PRIORITY[type] ?? 2);

    // Coloured status dot + neutral text: the colour says what kind of message
    // it is, the text stays readable (it used to be tinted end to end).
    const dot = document.createElement('span');
    dot.className = 'toast-dot';
    dot.setAttribute('aria-hidden', 'true');
    notif.appendChild(dot);

    const body = document.createElement('div');
    body.className = 'toast-body';
    if (title) {
        const titleDiv = document.createElement('div');
        titleDiv.className = 'toast-title line-clamp-2';
        titleDiv.textContent = title;
        body.appendChild(titleDiv);
    }

    const msgDiv = document.createElement('div');
    msgDiv.className = 'toast-msg line-clamp-3';
    msgDiv.textContent = message;
    body.appendChild(msgDiv);
    // Full text on hover (the body is clamped to three lines)
    notif.title = title ? `${title}\n${message}` : message;
    notif.appendChild(body);

    // Errors and warnings stay long enough to read, pause while hovered and can be
    // dismissed; success/info are brief and let clicks through to the controls below.
    const sticky = type === 'error' || type === 'warning';
    if (sticky) {
        notif.classList.add('toast-sticky');
        const closeBtn = document.createElement('button');
        closeBtn.type = 'button';
        closeBtn.className = 'toast-close';
        closeBtn.setAttribute('aria-label', _tr('dismiss', 'Dismiss'));
        closeBtn.setAttribute('title', _tr('dismiss', 'Dismiss'));
        // Mark the keys so a language switch re-translates a still-visible
        // sticky toast instead of leaving its tooltip and accessible name
        // in the old language.
        closeBtn.dataset.i18nTitle = 'dismiss';
        closeBtn.dataset.i18nAriaLabel = 'dismiss';
        const closeIcon = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
        closeIcon.setAttribute('viewBox', '0 0 24 24');
        closeIcon.setAttribute('fill', 'none');
        closeIcon.setAttribute('stroke', 'currentColor');
        closeIcon.setAttribute('stroke-width', '2.25');
        closeIcon.setAttribute('stroke-linecap', 'round');
        closeIcon.setAttribute('aria-hidden', 'true');
        const closePath = document.createElementNS('http://www.w3.org/2000/svg', 'path');
        closePath.setAttribute('d', 'M18 6 6 18M6 6l12 12');
        closeIcon.appendChild(closePath);
        closeBtn.appendChild(closeIcon);
        closeBtn.addEventListener('click', () => dismiss());
        notif.appendChild(closeBtn);
    }

    // Priority insert — higher priority notifications appear first
    const priority = NOTIFICATION_PRIORITY[type] ?? 2;
    const existing = Array.from(container.children);
    const insertBefore = existing.find(
        (el) => Number(/** @type {HTMLElement} */ (el).dataset.priority) > priority
    );

    if (insertBefore) {
        container.insertBefore(notif, insertBefore);
    } else {
        container.appendChild(notif);
    }

    requestAnimationFrame(() => {
        notif.classList.remove('notif-offscreen', 'opacity-0');
    });

    let dismissed = false;
    const dismiss = () => {
        if (dismissed) return;
        dismissed = true;
        clearTimeout(timer);
        notif.classList.add('notif-offscreen', 'opacity-0');
        setTimeout(() => notif.remove(), 500);
    };
    let lifetime = title ? 3500 : 2500;
    if (sticky) lifetime = 7000;
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer = setTimeout(dismiss, lifetime);
    if (sticky) {
        const hold = () => clearTimeout(timer);
        /** @param {Event} e */
        const release = (e) => {
            if (dismissed) return;
            // Keep holding while the pointer is still over it or focus is still inside.
            if (e.type === 'mouseleave' && notif.contains(document.activeElement)) return;
            if (e.type === 'focusout') {
                const next = /** @type {FocusEvent} */ (e).relatedTarget;
                if (notif.matches(':hover') || (next instanceof Node && notif.contains(next))) return;
            }
            clearTimeout(timer);
            timer = setTimeout(dismiss, 2500);
        };
        notif.addEventListener('mouseenter', hold);
        notif.addEventListener('focusin', hold);
        notif.addEventListener('mouseleave', release);
        notif.addEventListener('focusout', release);
    }

    if (log) _forwardNotification(type, title, message);
}

/**
 * Current-language string with a fallback (toasts can fire before i18n settles).
 * @param {string} key
 * @param {string} fallback
 */
function _tr(key, fallback) {
    const lang = appStore.get('currentLang') || 'en';
    /** @type {any} */
    const table = /** @type {any} */ (translations)[lang] || translations.en;
    return table?.[key] || fallback;
}

/**
 * Map notification type to log level and forward to backend app log.
 * Extracted from showNotification to keep its cognitive complexity
 * below the SonarCloud threshold (15).
 * @param {string} type
 * @param {string|null} title
 * @param {string} message
 */
function _forwardNotification(type, title, message) {
    const level = /** @type {'error'|'warn'|'info'} */ (
        { error: 'error', warning: 'warn' }[type] ?? 'info'
    );
    const msg = title ? `[${title}] ${message}` : message;
    forwardToBackend(level, 'notification', msg);
}

/**
 * Lock body scroll when modal is open.
 */
function lockScroll() {
    document.body.style.overflow = 'hidden';
}

/**
 * Unlock body scroll.
 */
function unlockScroll() {
    // A notes dialog (update or notice) sits under the shared modal and keeps its own lock.
    document.body.style.overflow = document.querySelector('[data-notes-dialog]') ? 'hidden' : '';
}

/**
 * Show a custom modal dialog with optional custom content.
 * @param {string} title
 * @param {string} placeholder
 * @param {string} defaultValue
 * @param {boolean} isCustomContent
 * @param {string} customHtml
 * @param {(contentArea: HTMLElement, close: (val: string|HTMLElement|null) => void) => void} [onReady]
 * @returns {Promise<string|HTMLElement|null>}
 */
let _modalOpen = false;
/** Settles when the shared modal is released; confirmations wait on it. */
let _modalReleased = Promise.resolve();
let _releaseModal = () => {};

/** Both dialog kinds share #modal-bg: claim it so neither can take over the other's handlers. */
function claimModal() {
    _modalOpen = true;
    _modalReleased = new Promise((r) => { _releaseModal = () => r(undefined); });
}

function releaseModal() {
    _modalOpen = false;
    _releaseModal();
}

export function showModal(/** @type {string} */ title, placeholder = '', defaultValue = '', isCustomContent = false, customHtml = '', /** @type {((contentArea: HTMLElement, close: (val: string|HTMLElement|null) => void) => void)|undefined} */ onReady = undefined, /** @type {() => boolean} */ canClose = () => true) {
    if (_modalOpen) return Promise.resolve(null);
    claimModal();
    // A throw while building the dialog must not leave the shared modal claimed forever.
    return new Promise((resolve) => {
        const bg = document.getElementById('modal-bg');
        const container = document.getElementById('modal-container');
        const titleEl = document.getElementById('modal-title');
        const contentArea = document.getElementById('modal-content-area');
        const confirmBtn = document.getElementById('modal-confirm');
        const cancelBtn = document.getElementById('modal-cancel');

        if (!bg || !container || !titleEl || !contentArea || !confirmBtn || !cancelBtn) {
            releaseModal();
            resolve(null);
            return;
        }

        // Where focus goes back to if the dialog closes before its trap is armed.
        const opener = document.activeElement instanceof HTMLElement && !bg.contains(document.activeElement)
            ? document.activeElement
            : null;
        titleEl.textContent = title;
        // Custom content may relabel the confirm button; put it back before the
        // modal is released, so a queued confirmation keeps its own label.
        const confirmLabel = confirmBtn.textContent;

        if (isCustomContent) {
            contentArea.replaceChildren();
            contentArea.insertAdjacentHTML('beforeend', sanitizeHtml(customHtml));
        } else {
            contentArea.replaceChildren();
            const wrapper = document.createElement('div');
            wrapper.className = 'input-paste-wrapper';

            const input = document.createElement('input');
            input.type = 'text';
            input.id = 'modal-input';
            input.placeholder = placeholder;
            input.className = 'form-control form-control-lg';
            input.value = defaultValue;
            input.setAttribute('aria-labelledby', 'modal-title');

            const currentLang = appStore.get('currentLang') || 'en';
            /** @type {any} */
            const tObj = /** @type {any} */ (translations)[currentLang] || translations.en;
            const pasteLabel = tObj?.paste || 'Paste';

            wrapper.appendChild(input);
            wrapper.insertAdjacentHTML('beforeend', sanitizeHtml(renderPasteButtonHtml('modal-input-paste-btn', pasteLabel)));
            wrapper.querySelector('#modal-input-paste-btn')?.addEventListener('click', (e) => {
                e.preventDefault();
                e.stopPropagation();
                const lang = appStore.get('currentLang') || 'en';
                void pasteWithFeedback(input, showNotification, translations, lang);
            });
            contentArea.appendChild(wrapper);
        }

        // Focus trap: Tab cycles inside modal, Escape closes
        const trap = createFocusTrap(bg, { onEscape: () => close(null) });

        let closed = false;
        let trapArmed = false;
        const close = (/** @type {string|HTMLElement|null} */ val) => {
            if (closed || !canClose()) return;
            closed = true;
            bg.classList.add('opacity-0');
            // Fading out: its content takes no click or key (an action
            // pressed now would run on a dialog that was dismissed).
            dialogLeave(container);
            unlockScroll();
            if (trapArmed) {
                trap.deactivate();
            } else if (opener?.isConnected && bg.contains(document.activeElement)) {
                // Closed before its first frame: no trap to hand focus back,
                // so return it from the now-inert field to the opener.
                opener.focus();
            }
            setTimeout(() => {
                // Restore classes AFTER animation completes to avoid visual glitch
                if (isCustomContent) {
                    container.classList.remove('w-[560px]', 'max-w-[90vw]');
                    container.classList.add('w-[400px]');
                    contentArea.classList.remove('overflow-y-auto', 'max-h-[65vh]', 'pe-1', 'custom-scrollbar');
                    cancelBtn.classList.remove('hidden');
                    confirmBtn.classList.remove('hidden');
                }
                confirmBtn.textContent = confirmLabel;
                bg.classList.add('hidden');
                // Resolve first, so the caller's cleanup runs
                // before a queued confirmation takes the dialog over.
                resolve(val);
                releaseModal();
            }, 300);
        };

        dialogEnter(container);
        bg.classList.remove('hidden');
        lockScroll();

        // For custom content (e.g. update notes), constrain modal height
        if (isCustomContent) {
            container.classList.remove('w-[400px]');
            container.classList.add('w-[560px]', 'max-w-[90vw]');
            contentArea.classList.add('overflow-y-auto', 'max-h-[65vh]', 'pe-1');
            contentArea.classList.add('custom-scrollbar');
            // Hide default Cancel/Confirm buttons — custom content has its own action buttons
            cancelBtn.classList.add('hidden');
            confirmBtn.classList.add('hidden');
        }

        requestAnimationFrame(() => {
            // Closed before its first frame (Enter in the focused field):
            // the fading dialog must not come back or trap the keys.
            if (closed) return;
            bg.classList.remove('opacity-0');
            trap.activate();
            trapArmed = true;
            // Call onReady after modal is visible, so callers can wire up events
            // on the custom content while the modal is still open.
            if (isCustomContent && onReady) {
                onReady(contentArea, close);
            }
        });

        confirmBtn.onclick = () => {
            if (isCustomContent) {
                close(contentArea);
            } else {
                const modalInput = document.getElementById('modal-input');
                const val = modalInput ? /** @type {HTMLInputElement} */(modalInput).value : '';
                close(val);
            }
        };
        cancelBtn.onclick = () => close(null);
        bg.onclick = (e) => { if (e.target === bg) close(null); };

        if (!isCustomContent) {
            const currentInput = document.getElementById('modal-input');
            if (currentInput) {
                /** @type {HTMLInputElement} */ (currentInput).focus();
                currentInput.onkeydown = (e) => {
                    if (e.key === 'Enter') close(/** @type {HTMLInputElement} */(currentInput).value);
                    // Escape handled by focus trap
                };
            }
        }
    }).catch((err) => {
        releaseModal();
        throw err;
    });
}

/** Confirm dialogs share one modal: queue them so a second request cannot take over the first. */
let _confirmQueue = Promise.resolve();

/**
 * Show a confirmation modal dialog.
 * @param {string} title
 * @param {string} [message]
 * @param {{ danger?: boolean, confirmText?: string, points?: { tone: 'danger' | 'success', label: string, text: string }[] }} [options]
 *   danger: solid red confirm button, neutral message, initial focus on Cancel so Enter never destroys by accident.
 *   confirmText: label for the confirm button (e.g. "删除"); restored afterwards.
 *   points: dotted lines under the message, a bold label then its text (what changes / what stays);
 *   a danger dialog with points shows its message as plain text instead of the amber box.
 * @returns {Promise<boolean>}
 */
export function showConfirmModal(title, message = '', options = {}) {
    const run = _confirmQueue.then(async () => {
        while (_modalOpen) await _modalReleased;
        claimModal();
        try {
            return await openConfirmModal(title, message, options);
        } finally {
            releaseModal();
        }
    });
    _confirmQueue = run.then(() => undefined, () => undefined);
    return run;
}

/**
 * `showModal`, waiting for a dialog already open to close instead of
 * returning null at once: for a prompt that must be answered, such as one a
 * tray or shortcut action raises while another dialog is up. Shares the
 * confirmation queue, so it never races a queued confirmation.
 * @param {Parameters<typeof showModal>} args
 * @returns {ReturnType<typeof showModal>}
 */
export function showModalWhenFree(...args) {
    const run = _confirmQueue.then(async () => {
        while (_modalOpen) await _modalReleased;
        return showModal(...args);
    });
    _confirmQueue = run.then(() => undefined, () => undefined);
    return run;
}

/**
 * @param {string} title
 * @param {string} [message]
 * @param {{ danger?: boolean, confirmText?: string, points?: { tone: 'danger' | 'success', label: string, text: string }[] }} [options]
 * @returns {Promise<boolean>}
 */
function openConfirmModal(title, message = '', options = {}) {
    const { danger = false, confirmText = '', points = [] } = options || {};
    return new Promise((resolve) => {
        const bg = document.getElementById('modal-bg');
        const container = document.getElementById('modal-container');
        const titleEl = document.getElementById('modal-title');
        const contentArea = document.getElementById('modal-content-area');
        const confirmBtn = document.getElementById('modal-confirm');
        const cancelBtn = document.getElementById('modal-cancel');

        if (!bg || !container || !titleEl || !contentArea || !confirmBtn || !cancelBtn) {
            resolve(false);
            return;
        }

        titleEl.textContent = title;


        contentArea.replaceChildren();
        const messageStr = message != null ? String(message) : '';
        if (messageStr.trim()) {
            const msgDiv = document.createElement('div');
            msgDiv.className = danger && points.length
                ? 'text-sm leading-6 text-[var(--text-secondary)]'
                : 'rounded-[var(--radius-md)] border border-amber-500/20 bg-amber-500/10 px-5 py-4 text-sm leading-6 text-[var(--text-primary)]';
            // **text** marks the part worth reading first (e.g. how many rules go away).
            // Only our own destructive prompts use it: other messages may carry outside
            // text (a deep-link URL) that must be shown exactly as is.
            (danger ? messageStr.split(/\*\*(.+?)\*\*/) : [messageStr]).forEach((part, i) => {
                if (!part) return;
                if (i % 2) {
                    const strong = document.createElement('strong');
                    strong.className = 'font-semibold text-[var(--text-primary)]';
                    strong.textContent = part;
                    msgDiv.appendChild(strong);
                } else {
                    msgDiv.appendChild(document.createTextNode(part));
                }
            });
            contentArea.appendChild(msgDiv);
        }
        if (points.length) {
            const list = document.createElement('ul');
            list.className = 'confirm-points';
            for (const point of points) {
                const li = document.createElement('li');
                li.className = `confirm-point is-${point.tone}`;
                const label = document.createElement('strong');
                label.textContent = point.label;
                li.append(label, document.createTextNode(point.text));
                list.appendChild(li);
            }
            contentArea.appendChild(list);
        }

        const originalConfirmLabel = confirmBtn.textContent;
        if (danger) {
            confirmBtn.classList.remove('btn-primary');
            confirmBtn.classList.add('btn-danger', 'is-solid');
            container.classList.add('is-danger');
        }
        if (confirmText) confirmBtn.textContent = confirmText;

        // Focus trap: Tab cycles inside modal, Escape closes
        // Destructive dialogs start on Cancel so a stray Enter never deletes (focused the
        // trap's way, so opening with the mouse shows no focus ring).
        const trap = createFocusTrap(bg, {
            onEscape: () => close(false),
            ...(danger ? { initialFocus: cancelBtn } : {}),
        });

        let closed = false;
        const close = (/** @type {boolean} */ val) => {
            if (closed) return;
            closed = true;
            bg.classList.add('opacity-0');
            // Fading out: its content takes no click or key (an action
            // pressed now would run on a dialog that was dismissed).
            dialogLeave(container);
            unlockScroll();
            trap.deactivate();
            setTimeout(() => {
                bg.classList.add('hidden');
                if (danger) {
                    confirmBtn.classList.remove('btn-danger', 'is-solid');
                    confirmBtn.classList.add('btn-primary');
                    container.classList.remove('is-danger');
                }
                if (confirmText) confirmBtn.textContent = originalConfirmLabel;
                resolve(val);
            }, 300);
        };

        dialogEnter(container);
        bg.classList.remove('hidden');
        lockScroll();
        requestAnimationFrame(() => {
            // Closed before its first frame (Enter in the focused field):
            // the fading dialog must not come back or trap the keys.
            if (closed) return;
            bg.classList.remove('opacity-0');
            trap.activate();
        });

        confirmBtn.onclick = () => close(true);
        cancelBtn.onclick = () => close(false);
        bg.onclick = (e) => { if (e.target === bg) close(false); };
        // Focus managed by trap.activate(); Enter on the confirm button activates it natively.
        confirmBtn.onkeydown = null;
        cancelBtn.onkeydown = (_e) => {
            // Escape handled by focus trap
        };
    });
}
