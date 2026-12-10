// @ts-check
/**
 * Global Shortcut handler module.
 *
 * Listens for `global-shortcut` events from the Rust backend
 * and executes the corresponding UI actions.
 */

import { listen, invoke, getCurrentWindow } from '../api.js';
import { showNotification } from './notifications.js';
import { sendOSNotification } from './os-notification.js';
import { translations } from '../i18n.js';
import { escapeHtml } from '../utils/sanitize.js';
import { createFocusTrap } from '../utils/focus-trap.js';
import { toggleSysProxy } from './sysproxy.js';
import { updateTrayStatus, updateTrayMenu } from './tray.js';
import { applyMode } from './modes.js';
import { appStore } from './state.js';
import { COMMANDS } from '@zephyr/shared';
import { apiLogger } from '../utils/logger.js';

// ---------------------------------------------------------------------------
// Platform detection
// ---------------------------------------------------------------------------

const isMac = navigator.platform.toLowerCase().includes('mac');

/**
 * Convert a Tauri accelerator string to a display-friendly format.
 * On Mac: CmdOrCtrl → ⌘, Ctrl → ⌃, Alt → ⌥, Shift ⇧
 * On Windows/Linux: CmdOrCtrl → Ctrl, keep as-is
 * @param {string} accel
 * @returns {string}
 */
function formatAccelerator(accel) {
    if (!accel) return '';
    return accel
        .replace(/CmdOrCtrl/gi, isMac ? '⌘' : 'Ctrl')
        .replace(/Control/gi, isMac ? '⌃' : 'Ctrl')
        .replace(/Alt/gi, isMac ? '⌥' : 'Alt')
        .replace(/Shift/gi, isMac ? '⇧' : 'Shift')
        .replace(/Space/gi, '␣')
        .replace(/\bUp\b/gi, '↑')
        .replace(/\bDown\b/gi, '↓')
        .replace(/\bLeft\b/gi, '←')
        .replace(/\bRight\b/gi, '→');
}

/**
 * Stop recording (the recorder's blur puts the shortcut back) and leave
 * keyboard focus in the same row, not on the page behind the dialog: on its
 * Save button when a new key was just recorded (the next step), otherwise on
 * its action picker.
 * @param {HTMLInputElement} input
 * @param {{ toSave?: boolean }} [opts]
 */
function stopRecording(input, { toSave = false } = {}) {
    const row = input.closest('.shortcut-row');
    const picker = /** @type {HTMLElement | null} */ (row?.querySelector('button.select-common') ?? null);
    input.blur();
    const save = /** @type {HTMLElement | null} */ (row?.querySelector('[data-shortcut-save]') ?? null);
    if (toSave && save && save.style.display !== 'none') save.focus();
    else picker?.focus();
}

/** KeyboardEvent.key values that only modify another key. */
const MODIFIER_KEYS = ['Control', 'Shift', 'Alt', 'Meta', 'AltGraph'];

/**
 * Build a Tauri accelerator from a KeyboardEvent.
 * Uses CmdOrCtrl for cross-platform compatibility.
 * @param {KeyboardEvent} e
 * @returns {string}
 */
function buildAccelerator(e) {
    const parts = [];
    if (e.ctrlKey || e.metaKey) parts.push('CmdOrCtrl');
    if (e.shiftKey) parts.push('Shift');
    if (e.altKey) parts.push('Alt');
    const key = e.key;
    if (!MODIFIER_KEYS.includes(key)) {
        const keyMap = /** @type {Record<string, string>} */ ({ ' ': 'Space', 'ArrowUp': 'Up', 'ArrowDown': 'Down', 'ArrowLeft': 'Left', 'ArrowRight': 'Right' });
        parts.push(keyMap[key] || key.toUpperCase());
    }
    return parts.join('+');
}

// ---------------------------------------------------------------------------
// Supported actions registry
// ---------------------------------------------------------------------------

const SUPPORTED_ACTIONS = [
    { id: 'toggle-window', labelKey: 'shortcutToggleWindow' },
    { id: 'toggle-proxy', labelKey: 'shortcutToggleProxy' },
    { id: 'toggle-tun', labelKey: 'shortcutToggleTun' },
    { id: 'mode-rule', labelKey: 'shortcutModeRule' },
    { id: 'mode-global', labelKey: 'shortcutModeGlobal' },
    { id: 'mode-direct', labelKey: 'shortcutModeDirect' },
];

const DEFAULT_ACCELERATORS = /** @type {Record<string, string>} */ ({
    'toggle-window': 'CmdOrCtrl+Shift+Z',
    'toggle-proxy': 'CmdOrCtrl+Shift+P',
    'toggle-tun': '',
    'mode-rule': '',
    'mode-global': '',
    'mode-direct': '',
});

// ---------------------------------------------------------------------------
// Enabled state
// ---------------------------------------------------------------------------

const SHORTCUTS_ENABLED_KEY = 'global_shortcuts_enabled';

function isShortcutsEnabled() {
    return localStorage.getItem(SHORTCUTS_ENABLED_KEY) !== 'false';
}

// ---------------------------------------------------------------------------
// Shortcut storage helpers
// ---------------------------------------------------------------------------

/**
 * @returns {Record<string, string>}
 */
function loadShortcuts() {
    try {
        const saved = JSON.parse(localStorage.getItem('custom_shortcuts') || '{}');
        const result = /** @type {Record<string, string>} */ ({});
        for (const a of SUPPORTED_ACTIONS) {
            // Use saved value if key exists (even if empty string = user cleared it)
            // Otherwise fall back to default
            if (a.id in saved) {
                result[a.id] = saved[a.id];
            } else {
                result[a.id] = DEFAULT_ACCELERATORS[a.id] || '';
            }
        }
        return result;
    } catch {
        const result = /** @type {Record<string, string>} */ ({});
        for (const a of SUPPORTED_ACTIONS) result[a.id] = DEFAULT_ACCELERATORS[a.id] || '';
        return result;
    }
}

function saveShortcuts(/** @type {string} */ action, /** @type {string} */ accelerator) {
    saveShortcutChanges({ [action]: accelerator });
}

/**
 * Store several actions' keys in one write: a move (one action lets go,
 * another takes the key) is saved whole or not at all.
 * @param {Record<string, string>} changes
 */
function saveShortcutChanges(changes) {
    const shortcuts = { ...loadShortcuts(), ...changes };
    localStorage.setItem('custom_shortcuts', JSON.stringify(shortcuts));
}

function getTranslations(/** @type {string} */ lang) {
    const all = /** @type {any} */ (translations);
    return all[lang] || all.en || {};
}

function getActionLabel(/** @type {string} */ actionId, /** @type {Record<string, string>} */ t) {
    const found = SUPPORTED_ACTIONS.find(a => a.id === actionId);
    if (found) return t[found.labelKey] || found.id;
    return actionId;
}

// ---------------------------------------------------------------------------
// Register / unregister shortcuts
// ---------------------------------------------------------------------------

/** How long the backend makes one action wait between two registrations. */
const SHORTCUT_COOLDOWN_MS = 500;

/**
 * Register or release a shortcut. The backend lets each action through once
 * per cooldown, against IPC spam; a legitimate quick repeat (shortcuts turned
 * off and on again, a failed move putting the old key back) waits out the
 * cooldown and tries once more instead of silently staying unbound.
 * @param {string} command
 * @param {Record<string, string>} args
 */
async function shortcutInvoke(command, args) {
    try {
        return await invoke(command, args);
    } catch (err) {
        if (!String(err).includes('rate limited')) throw err;
        await new Promise((resolve) => setTimeout(resolve, SHORTCUT_COOLDOWN_MS + 50));
        return invoke(command, args);
    }
}

/**
 * Every change to what is bound with the OS (startup, on/off, a row's Save
 * or Delete) runs here, one after another, across dialogs: an older change
 * still waiting out a cooldown can never land after a newer one.
 * @type {Promise<void>}
 */
let _shortcutOps = Promise.resolve();
let _pendingShortcutOps = 0;

/**
 * @template T
 * @param {() => Promise<T>} op
 * @returns {Promise<T>}
 */
function queueShortcutOp(op) {
    _pendingShortcutOps++;
    const run = _shortcutOps.then(op);
    _shortcutOps = run.then(() => {}, () => {}).finally(() => { _pendingShortcutOps--; });
    return run;
}

/** Resolves once no change is queued or running. */
async function whenShortcutsIdle() {
    while (_pendingShortcutOps > 0) await _shortcutOps;
}

export function registerDefaultShortcuts() {
    return queueShortcutOp(registerAllNow);
}

async function registerAllNow() {
    if (!isShortcutsEnabled()) return;
    const shortcuts = loadShortcuts();
    // Every key is tried; one the OS refuses is reported, not hidden.
    let failure = null;
    for (const [action, accelerator] of Object.entries(shortcuts)) {
        if (!accelerator) continue;
        try {
            await shortcutInvoke(COMMANDS.SHORTCUTS.REGISTER_SHORTCUT, { action, accelerator });
        } catch (err) {
            apiLogger.warn(`[GlobalShortcut] Failed to register ${action}:`, err);
            failure ??= err;
        }
    }
    if (failure) throw failure;
}

/**
 * The newest on/off the user asked for, while it still waits in the queue
 * (null once none waits): an "off" stops shortcuts from acting at once,
 * not only when its turn comes after a Save waiting out a cooldown.
 * @type {boolean | null}
 */
let _requestedEnabled = null;
let _enableSeq = 0;
/** "Off" requests queued or running: shortcuts stay quiet until each has run. */
let _pendingOffs = 0;
/** Counts every "off" asked for: a press made before one is stale, even once back on. */
let _offRequests = 0;

export function setShortcutsEnabled(/** @type {boolean} */ enabled) {
    const seq = ++_enableSeq;
    _requestedEnabled = enabled;
    if (!enabled) {
        _pendingOffs++;
        _offRequests++;
    }
    const done = () => {
        if (!enabled) _pendingOffs--;
        if (seq === _enableSeq) _requestedEnabled = null;
    };
    const run = queueShortcutOp(() => setShortcutsEnabledNow(enabled));
    run.then(done, done);
    return run;
}

/**
 * Shortcuts act now: on, and no "off" waiting in line. An "on" still
 * waiting does not count yet: keys an earlier "off" has not released
 * stay quiet until it is applied, even when a later "on" is queued too.
 */
function shortcutsActive() {
    return isShortcutsEnabled() && _requestedEnabled !== false && _pendingOffs === 0;
}

/**
 * Let go of an action's key. Nothing bound counts as released; the OS
 * refusing to let go is an error, since the key would stay live.
 * @param {string} action
 */
async function releaseShortcut(action) {
    try {
        await shortcutInvoke(COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT, { action });
    } catch (err) {
        if (!String(err).includes('not registered')) throw err;
    }
}

/**
 * Release an action's saved key and clear it from storage. When storage
 * fails the key stays the saved one, so it is bound again.
 * @param {string} action
 * @param {string} accelerator the key saved for it
 */
async function clearSavedShortcut(action, accelerator) {
    await releaseShortcut(action);
    try {
        saveShortcuts(action, '');
    } catch (err) {
        if (accelerator && isShortcutsEnabled()) {
            try {
                await shortcutInvoke(COMMANDS.SHORTCUTS.REGISTER_SHORTCUT, { action, accelerator });
            } catch (restoreErr) {
                apiLogger.warn(`[GlobalShortcut] Failed to restore ${action}:`, restoreErr);
            }
        }
        throw err;
    }
}

async function setShortcutsEnabledNow(/** @type {boolean} */ enabled) {
    localStorage.setItem(SHORTCUTS_ENABLED_KEY, enabled ? 'true' : 'false');
    if (!enabled) {
        // Every key is tried; one the OS keeps is reported, not hidden.
        let failure = null;
        for (const action of Object.keys(loadShortcuts())) {
            try {
                await releaseShortcut(action);
            } catch (err) {
                apiLogger.warn(`[GlobalShortcut] Failed to release ${action}:`, err);
                failure ??= err;
            }
        }
        if (failure) throw failure;
    } else {
        await registerAllNow();
    }
}

// ---------------------------------------------------------------------------
// Shortcut settings modal UI
// ---------------------------------------------------------------------------

export function initShortcutSettings() {
    const openBtn = document.getElementById('open-shortcut-settings-btn');
    if (!openBtn) return;
    openBtn.addEventListener('click', () => openShortcutModal());
}

function openShortcutModal() {
    const lang = localStorage.getItem('lang') || 'en';
    const t = getTranslations(lang);

    // A dialog still open is closed through its own teardown, so its focus
    // trap and document listener go with it.
    const existing = /** @type {any} */ (document.getElementById('shortcut-modal'));
    if (existing) {
        if (typeof existing._close === 'function') existing._close();
        else existing.remove();
    }

    const enabled = isShortcutsEnabled();

    const modal = document.createElement('div');
    modal.id = 'shortcut-modal';
    modal.className = 'fixed inset-0 z-[var(--z-modal)] flex items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md';
    // eslint-disable-next-line no-unsanitized/property -- i18n translation keys escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    modal.innerHTML = `
        <div class="glass-card dialog-card p-6 w-full max-w-md mx-4 space-y-4" role="dialog" aria-modal="true" aria-labelledby="shortcut-modal-title">
            <div class="flex items-center justify-between">
                <h3 id="shortcut-modal-title" class="dialog-title">${escapeHtml(t.globalShortcut || 'Global Shortcuts')}</h3>
                <button id="shortcut-modal-close" class="dialog-close" aria-label="${escapeHtml(t.close || 'Close')}">
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 6L6 18M6 6l12 12"/></svg>
                </button>
            </div>
            <div class="flex items-center justify-between py-2">
                <span id="shortcut-enable-label" class="text-xs text-[var(--text-tertiary)]">${escapeHtml(t.enableGlobalShortcuts || 'Enable Global Shortcuts')}</span>
                <label class="ios-switch">
                    <input type="checkbox" id="shortcut-enable-toggle" ${enabled ? 'checked' : ''} aria-labelledby="shortcut-enable-label" />
                    <span class="switch-slider"></span>
                </label>
            </div>
            <div class="h-px bg-[var(--zephyr-bg-muted)]"></div>
            <div id="shortcut-list" class="space-y-3"></div>
            <div class="flex items-center justify-between pt-2 border-t border-[var(--zephyr-border-default)]">
                <button id="shortcut-add-btn" class="btn-ghost text-xs px-3 py-1.5 text-accent">+ ${escapeHtml(t.addShortcut || 'Add Shortcut')}</button>
                <button id="shortcut-modal-done" class="btn-ghost text-xs px-3 py-1.5">${escapeHtml(t.done || 'Done')}</button>
            </div>
        </div>
    `;

    document.body.appendChild(modal);

    // Close all shortcut dropdowns when clicking outside the modal
    const closeDropdowns = (/** @type {Event} */ e) => {
        if (!modal.contains(/** @type {Node} */ (e.target))) {
            modal.querySelectorAll('.shortcut-dropdown-menu').forEach(m => m.classList.add('hidden'));
        }
    };
    document.addEventListener('click', closeDropdowns);

    // Store cleanup function on modal element
    /** @type {any} */ (modal)._cleanup = () => {
        document.removeEventListener('click', closeDropdowns);
    };

    /** Clean up event listeners and remove modal */
    function closeModal() {
        trap.deactivate();
        if (/** @type {any} */ (modal)._cleanup) /** @type {any} */ (modal)._cleanup();
        modal.remove();
    }
    /** @type {any} */ (modal)._close = closeModal;
    // Esc steps back one layer: stops recording a key, then closes an open
    // action menu, then the dialog. Tab stays inside.
    // A focused key recorder is the only text input in this dialog.
    const recorder = () => {
        const active = document.activeElement;
        return active instanceof HTMLInputElement && modal.contains(active) && active.matches('.select-common') ? active : null;
    };
    const trap = createFocusTrap(modal, {
        // Shift+Esc, Ctrl+Esc… are shortcuts to record, not "back out".
        passEscape: (e) => !!recorder() && (e.shiftKey || e.ctrlKey || e.altKey || e.metaKey),
        onEscape: () => {
            const input = recorder();
            const open = modal.querySelectorAll('.shortcut-dropdown-menu:not(.hidden)');
            if (input) stopRecording(input);
            else if (open.length) {
                // A focused option is about to be hidden: give focus back
                // to that menu's picker so the row keeps it.
                const active = document.activeElement;
                open.forEach((m) => {
                    const owned = !!active && m.contains(active);
                    m.classList.add('hidden');
                    if (owned) /** @type {HTMLElement | null} */ (m.parentElement?.querySelector('button.select-common') ?? null)?.focus();
                });
            } else closeModal();
        },
    });
    trap.activate();

    document.getElementById('shortcut-modal-close')?.addEventListener('click', () => closeModal());
    modal.addEventListener('click', (e) => { if (e.target === modal) closeModal(); });
    document.getElementById('shortcut-modal-done')?.addEventListener('click', () => closeModal());

    const enableToggle = /** @type {HTMLInputElement|null} */ (document.getElementById('shortcut-enable-toggle'));
    const shortcutList = document.getElementById('shortcut-list');
    const addBtn = /** @type {HTMLButtonElement | null} */ (document.getElementById('shortcut-add-btn'));
    if (enableToggle && shortcutList) {
        // Off: the list is dimmed and out of reach for the mouse and the
        // keyboard alike (inert also takes its rows out of the Tab order).
        /** @param {boolean} on */
        const applyEnabled = (on) => {
            shortcutList.style.opacity = on ? '1' : '0.4';
            shortcutList.style.pointerEvents = on ? 'auto' : 'none';
            shortcutList.inert = !on;
            // Add would only append rows nobody can reach while off.
            if (addBtn) addBtn.disabled = !on;
        };
        // Turning on replays the saved keys one by one: the rows open only
        // once that is done, or a key saved meanwhile could be overwritten by
        // the older one the replay reaches later. Quick flips run in order
        // (in the shared queue, so also after those of a dialog closed meanwhile).
        // Only the newest flip may open them: an earlier "on" finishing while
        // a later off and on still wait in line leaves the rows shut.
        let toggleSeq = 0;
        enableToggle.addEventListener('change', () => {
            const on = enableToggle.checked;
            const seq = ++toggleSeq;
            applyEnabled(false);
            const settle = () => { if (on && seq === toggleSeq && enableToggle.checked && modal.isConnected) applyEnabled(true); };
            setShortcutsEnabled(on).then(settle, (err) => {
                apiLogger.warn('[GlobalShortcut] Failed to switch shortcuts:', err);
                // The switch did not fully apply (storage, or a key the OS
                // would not bind or release): the switch and rows show
                // what is in effect, unless a newer flip took over. The
                // failure is still reported when the dialog was closed.
                if (seq !== toggleSeq) return;
                if (modal.isConnected) {
                    enableToggle.checked = isShortcutsEnabled();
                    applyEnabled(enableToggle.checked);
                }
                showNotification(`${t.shortcutSwitchFailed || 'Failed to switch global shortcuts'}: ${err}`, 'error');
            });
        });
        if (!enabled) applyEnabled(false);
        // Opened while changes from before (a dialog just closed) are still
        // running: the switch and rows wait for them, then show what they left.
        if (_pendingShortcutOps > 0) {
            enableToggle.disabled = true;
            applyEnabled(false);
            whenShortcutsIdle().then(() => {
                if (!modal.isConnected) return;
                enableToggle.disabled = false;
                enableToggle.checked = isShortcutsEnabled();
                renderShortcutList(t);
                applyEnabled(enableToggle.checked);
            }, (err) => apiLogger.warn('[GlobalShortcut] Waiting for shortcut changes failed:', err));
        }
    }

    renderShortcutList(t);

    document.getElementById('shortcut-add-btn')?.addEventListener('click', () => {
        addShortcutRow(t, '', '');
    });
}

/**
 * Get actions that are NOT yet in the list.
 * @returns {string[]}
 */
function _getUnboundActions() {
    const shortcuts = loadShortcuts();
    const boundActions = new Set(Object.keys(shortcuts).filter(a => shortcuts[a]));
    return SUPPORTED_ACTIONS.filter(a => !boundActions.has(a.id)).map(a => a.id);
}

function renderShortcutList(/** @type {Record<string, string>} */ t) {
    const list = document.getElementById('shortcut-list');
    if (!list) return;

    const shortcuts = loadShortcuts();
    list.replaceChildren();

    // Only show actions that have an accelerator set
    for (const actionDef of SUPPORTED_ACTIONS) {
        const accelerator = shortcuts[actionDef.id] || '';
        if (!accelerator) continue;
        addShortcutRow(t, actionDef.id, accelerator);
    }
}

/**
 * @param {Record<string, string>} t
 * @param {string} actionId
 * @param {string} [existingAccelerator]
 */
function addShortcutRow(t, actionId, existingAccelerator) {
    const list = document.getElementById('shortcut-list');
    if (!list) return;

    const row = document.createElement('div');
    row.className = 'shortcut-row flex items-center gap-3';
    row.dataset.action = actionId;
    // The action this row's key is saved under (what Delete releases).
    row.dataset.saved = actionId;

    // Track original state to detect modifications
    let originalAction = actionId;
    let originalAccelerator = existingAccelerator || '';
    let hasChanged = false;

    /** Stores the raw Tauri accelerator (e.g. "CmdOrCtrl+Shift+Z") */
    let rawAccelerator = existingAccelerator || '';

    // --- Save button (hidden by default, shown only when changed) ---
    const saveBtn = document.createElement('button');
    saveBtn.dataset.shortcutSave = '';
    saveBtn.className = 'btn-ghost text-xs px-2 py-1.5';
    saveBtn.textContent = t.save || 'Save';
    saveBtn.style.display = 'none';

    /** Check if current state differs from original */
    function checkChanged() {
        const currentAction = row.dataset.action || '';
        const currentAccel = rawAccelerator;
        hasChanged = (currentAction !== originalAction) || (currentAccel !== originalAccelerator);
        saveBtn.style.display = hasChanged ? '' : 'none';
    }

    // --- Action dropdown ---
    const selectWrap = document.createElement('div');
    selectWrap.className = 'relative flex-1';

    const selectBtn = document.createElement('button');
    selectBtn.type = 'button';
    selectBtn.className = 'select-common w-full flex items-center justify-between';
    const currentLabel = actionId ? getActionLabel(actionId, t) : (t.selectAction || 'Select action');
    // eslint-disable-next-line no-unsanitized/property -- i18n translation keys escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    selectBtn.innerHTML = `
        <span class="select-label">${escapeHtml(currentLabel)}</span>
        <svg class="w-3.5 h-3.5 text-[var(--text-muted)] transition-transform duration-[var(--zephyr-time-micro)] dropdown-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m6 9 6 6 6-6"></path></svg>
    `;

    const dropdownMenu = document.createElement('div');
    dropdownMenu.className = 'shortcut-dropdown-menu hidden absolute inset-inline-0 top-[calc(100%+6px)] rounded-lg border border-[var(--zephyr-border-default)] bg-[var(--zephyr-bg-elevated)] shadow-2xl z-30';

    const menuScroll = document.createElement('div');
    menuScroll.className = 'menu-scroll max-h-[200px]';

    // Every action is an option; the ones another row holds (saved or
    // picked there) are hidden each time the menu opens, so one action never
    // ends up on two rows with two different keys.
    for (const actionDef of SUPPORTED_ACTIONS) {
        const opt = document.createElement('button');
        opt.type = 'button';
        opt.dataset.value = actionDef.id;
        opt.className = 'dropdown-option w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors';
        if (actionDef.id === actionId) opt.classList.add('active');
        opt.textContent = getActionLabel(actionDef.id, t);
        opt.addEventListener('click', () => {
            const label = selectBtn.querySelector('.select-label');
            if (label) label.textContent = getActionLabel(actionDef.id, t);
            row.dataset.action = actionDef.id;
            // Picked with Enter: the option hides, so focus goes back to the picker.
            const hadFocus = dropdownMenu.contains(document.activeElement);
            dropdownMenu.classList.add('hidden');
            if (hadFocus) selectBtn.focus();
            checkChanged();
        });
        menuScroll.appendChild(opt);
    }

    dropdownMenu.appendChild(menuScroll);

    selectBtn.addEventListener('click', (e) => {
        e.stopPropagation();
        // Close other shortcut dropdowns
        list.querySelectorAll('.shortcut-dropdown-menu').forEach(m => {
            if (m !== dropdownMenu) m.classList.add('hidden');
        });
        if (dropdownMenu.classList.contains('hidden')) {
            const taken = new Set();
            list.querySelectorAll('.shortcut-row').forEach((r) => {
                if (r === row || !(r instanceof HTMLElement)) return;
                if (r.dataset.action) taken.add(r.dataset.action);
                if (r.dataset.saved) taken.add(r.dataset.saved);
                if (r.dataset.pending) taken.add(r.dataset.pending);
            });
            menuScroll.querySelectorAll('.dropdown-option').forEach((o) => {
                if (o instanceof HTMLElement) o.hidden = taken.has(o.dataset.value || '');
            });
        }
        dropdownMenu.classList.toggle('hidden');
    });

    selectWrap.appendChild(selectBtn);
    selectWrap.appendChild(dropdownMenu);

    // --- Key recorder input ---
    const keyInput = document.createElement('input');
    keyInput.type = 'text';
    keyInput.className = 'select-common w-28 text-center cursor-pointer';
    keyInput.readOnly = true;
    keyInput.placeholder = t.clickToRecord || 'Click to record';
    keyInput.value = existingAccelerator ? formatAccelerator(existingAccelerator) : '';

    // Focus only clears the display: the draft (a key recorded but not yet
    // saved) stays, and blur shows it again when nothing new was pressed.
    keyInput.addEventListener('focus', () => {
        keyInput.value = '';
        keyInput.placeholder = t.pressKeys || 'Press keys...';
    });

    keyInput.addEventListener('blur', () => {
        if (!keyInput.value) {
            keyInput.value = rawAccelerator ? formatAccelerator(rawAccelerator) : '';
            keyInput.placeholder = t.clickToRecord || 'Click to record';
        }
        checkChanged();
    });

    keyInput.addEventListener('keydown', (e) => {
        // Tab and Shift+Tab move on (the dialog's focus trap handles them):
        // a keyboard user must be able to leave the recorder for Save.
        if (e.key === 'Tab' && !e.ctrlKey && !e.altKey && !e.metaKey) return;
        e.preventDefault();
        e.stopPropagation();
        const accel = buildAccelerator(e);
        // Modifiers alone (Ctrl, then Shift on the way to Ctrl+Shift+P) are
        // not a shortcut yet: keep recording until a real key comes.
        if (MODIFIER_KEYS.includes(e.key)) return;
        if (accel.split('+').length >= 2) {
            rawAccelerator = accel;
            keyInput.value = formatAccelerator(accel);
            keyInput.placeholder = '';
            stopRecording(keyInput, { toSave: true });
        }
    });

    // Recording ends on keydown and moves focus here: a combination still
    // held (Shift+Enter) must not autorepeat into a Save click.
    saveBtn.addEventListener('keydown', (e) => {
        if (e.repeat && (e.key === 'Enter' || e.key === ' ')) e.preventDefault();
    });

    // --- Save button click handler ---
    /**
     * The Save in flight, if any. Save and Delete both talk to the OS for
     * this row: a second Save waits for nothing (it is ignored), and Delete
     * queues behind it, then releases whatever the row ended up saved under.
     * @type {Promise<void> | null}
     */
    let saving = null;
    /** Delete is under way: the row is going, Save no longer applies. */
    let deleting = false;
    saveBtn.addEventListener('click', () => {
        if (saving !== null || deleting) return;
        saving = save().finally(() => {
            saving = null;
            delete row.dataset.pending;
        });
    });
    async function save() {
        const currentAction = /** @type {string} */ (row.dataset.action);
        if (!currentAction) {
            showNotification(t.shortcutSelectAction || 'Please select an action', 'error');
            return;
        }
        // What this click saves: a key recorded while it runs is a new draft.
        const accelerator = rawAccelerator;
        if (!accelerator) {
            // A new row with an action but no key has nothing to clear.
            if (!originalAction) {
                showNotification(t.shortcutEmpty || 'Action and key are required', 'error');
                return;
            }
            const target = originalAction;
            try {
                await queueShortcutOp(async () => {
                    await clearSavedShortcut(target, originalAccelerator);
                    // The row holds nothing now: a Delete queued behind this has nothing to release.
                    originalAction = '';
                    originalAccelerator = '';
                });
            } catch (err) {
                // The OS kept the key or storage failed: the row stays, and
                // Save can be tried again.
                showNotification(`${t.shortcutFailed || 'Failed'}: ${err}`, 'error');
                return;
            }
            showNotification(t.shortcutCleared || 'Shortcut cleared', 'success');
            row.remove();
            return;
        }
        // The menus hide actions other rows hold, but a row may have picked
        // this one while its own save was still out: never bind it twice.
        const heldElsewhere = [...document.querySelectorAll('#shortcut-list .shortcut-row')].some((r) => r !== row && r instanceof HTMLElement
            && (r.dataset.saved === currentAction || r.dataset.pending === currentAction));
        if (heldElsewhere) {
            showNotification(`${t.shortcutFailed || 'Failed'}: ${getActionLabel(currentAction, t)}`, 'error');
            return;
        }
        // Reserve the target while the OS calls run.
        row.dataset.pending = currentAction;
        try {
            await queueShortcutOp(() => bind(currentAction, accelerator));
            // Save vanishes unless the row changed again meanwhile: keep the
            // row's focus on its picker.
            if (document.activeElement === saveBtn && row.dataset.action === currentAction && rawAccelerator === accelerator) selectBtn.focus();
            checkChanged();
            showNotification(t.shortcutSaved || 'Shortcut saved', 'success');
        } catch (err) {
            showNotification(`${t.shortcutFailed || 'Failed'}: ${err}`, 'error');
        }
    }

    /**
     * Bind (or, while shortcuts are off, only store) the row's key. Runs in
     * the shared queue, so "on" is read after every earlier switch landed.
     * @param {string} currentAction
     * @param {string} accelerator
     */
    async function bind(currentAction, accelerator) {
        // While shortcuts are off nothing is bound with the OS: the
        // binding is stored and registered when they are turned on.
        // The row moved to another action: the one it held lets go of its
        // key first (both would stay bound, and the same key could not be
        // registered twice); it gets it back if the new binding fails.
        // A new key for the same action: the backend lets go of the old
        // one before binding the new (and stops, keeping it, if the OS will
        // not), so a failure puts the old one back too.
        const moved = !!originalAction && originalAction !== currentAction;
        const enabledNow = isShortcutsEnabled();
        // The OS refusing to let go of the old key stops the move: it would
        // stay live and the move would drop it untracked.
        if (moved && enabledNow) await releaseShortcut(originalAction);
        if (enabledNow) {
            try {
                await shortcutInvoke(COMMANDS.SHORTCUTS.REGISTER_SHORTCUT, { action: currentAction, accelerator });
            } catch (err) {
                if (originalAction && originalAccelerator) {
                    try {
                        await shortcutInvoke(COMMANDS.SHORTCUTS.REGISTER_SHORTCUT, { action: originalAction, accelerator: originalAccelerator });
                    } catch (restoreErr) {
                        // The old key could not be bound again either. It
                        // stays the saved choice (a failure may be passing):
                        // turning shortcuts on or the next start retries it.
                        apiLogger.warn(`[GlobalShortcut] Failed to restore ${originalAction}:`, restoreErr);
                    }
                }
                throw err;
            }
        }
        try {
            saveShortcutChanges(moved ? { [originalAction]: '', [currentAction]: accelerator } : { [currentAction]: accelerator });
        } catch (err) {
            // Not stored: the OS goes back to the saved keys, so a restart
            // and this row's Delete agree with what is bound.
            if (enabledNow) {
                try { await shortcutInvoke(COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT, { action: currentAction }); } catch { /* not registered */ }
                const saved = loadShortcuts();
                for (const a of new Set([originalAction, currentAction])) {
                    if (!a || !saved[a]) continue;
                    try {
                        await shortcutInvoke(COMMANDS.SHORTCUTS.REGISTER_SHORTCUT, { action: a, accelerator: saved[a] });
                    } catch (restoreErr) {
                        apiLogger.warn(`[GlobalShortcut] Failed to restore ${a}:`, restoreErr);
                    }
                }
            }
            throw err;
        }
        originalAction = currentAction;
        originalAccelerator = accelerator;
        row.dataset.saved = currentAction;
    }

    // --- Clear/delete button ---
    const clearBtn = document.createElement('button');
    clearBtn.className = 'text-[var(--text-muted)] hover:text-danger transition-colors p-1';
    clearBtn.title = t.delete || 'Delete';
    clearBtn.innerHTML = '<svg class="w-4 h-4" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M18 6L6 18M6 6l12 12"/></svg>'; // nosemgrep: js-innerhtml-assignment — static HTML
    clearBtn.addEventListener('click', async () => {
        if (deleting) return;
        deleting = true;
        try {
            // Queued at once, behind a Save still talking to the OS, so the
            // key it binds is the one released here. It goes through even if
            // the dialog closes meanwhile: the click asked for it.
            await queueShortcutOp(async () => {
                // Delete releases the key this row saved, under the action it
                // was saved for: an action picked but not saved owns nothing
                // yet (it may even be another row's).
                const savedAction = originalAction;
                if (!savedAction) return;
                await clearSavedShortcut(savedAction, originalAccelerator);
                originalAction = '';
                originalAccelerator = '';
                row.dataset.saved = '';
            });
            keyInput.value = '';
            rawAccelerator = '';
            // Focus still on this row (Delete pressed from the keyboard)
            // moves to the neighbouring row's picker, else Done, so it does
            // not fall out of the dialog. Focus the user moved stays put.
            const hadFocus = row.isConnected && row.contains(document.activeElement);
            const neighbour = /** @type {HTMLElement | null} */ (row.nextElementSibling ?? row.previousElementSibling);
            row.remove();
            if (hadFocus) {
                const next = /** @type {HTMLElement | null} */ (neighbour?.querySelector('button.select-common') ?? document.getElementById('shortcut-modal-done'));
                next?.focus();
            }
        } catch (err) {
            // The OS kept the key or storage failed: the row stays, and
            // Delete can be tried again.
            showNotification(`${t.shortcutFailed || 'Failed'}: ${err}`, 'error');
        } finally {
            deleting = false;
        }
    });

    row.append(selectWrap, keyInput, saveBtn, clearBtn);
    list.appendChild(row);
}

// ---------------------------------------------------------------------------
// Event listener for global shortcuts
// ---------------------------------------------------------------------------

export async function initGlobalShortcut() {
    return listen('global-shortcut', async (/** @type {{ payload: { action: string } }} */ event) => {
        if (!shortcutsActive()) return;
        const { action } = event.payload;

        switch (action) {
            case 'toggle-window': await toggleWindow(); break;
            case 'toggle-proxy': await toggleProxy(); break;
            case 'toggle-tun': await toggleTun(); break;
            case 'mode-rule': await switchMode('rule'); break;
            case 'mode-global': await switchMode('global'); break;
            case 'mode-direct': await switchMode('direct'); break;
            default: apiLogger.warn(`[GlobalShortcut] Unknown action: ${action}`);
        }
    });
}

// ---------------------------------------------------------------------------
// Shortcut actions (with rate protection)
// ---------------------------------------------------------------------------

/** Mutex lock to prevent concurrent toggle operations */
let _actionLock = false;

/** The window toggle running now: the next one reads visibility after it. */
let _toggleChain = Promise.resolve();

/**
 * Show or hide the main window. Two quick presses run one after the other,
 * so the second sees the first one's result instead of the same visibility.
 * @returns {Promise<void>}
 */
function toggleWindow() {
    // A press waiting behind another one is dropped if shortcuts were
    // switched off meanwhile, also when they were switched on again since.
    const offs = _offRequests;
    const live = () => shortcutsActive() && offs === _offRequests;
    _toggleChain = _toggleChain.then(() => (live() ? toggleWindowNow(live) : undefined));
    return _toggleChain;
}

/** @param {() => boolean} live whether the press still counts */
async function toggleWindowNow(live) {
    try {
        const win = getCurrentWindow();
        const visible = await win.isVisible();
        if (!live()) return;
        if (visible) {
            await win.hide();
        } else {
            // Through the backend, like the tray: it also clears the mark a
            // lightweight-mode close left, so this page is not released later.
            await invoke(COMMANDS.SHOW_MAIN_WINDOW);
        }
    } catch (err) {
        apiLogger.warn('[GlobalShortcut] Failed to toggle window:', err);
    }
}

/**
 * Report a shortcut result where the user can see it: shortcuts are mostly used
 * with the window hidden in the tray or behind another app, where an in-app toast
 * would go unseen.
 * @param {string} message
 * @param {'info'|'success'|'warning'|'error'} type
 */
async function reportShortcutResult(message, type) {
    let visible = true;
    try { visible = await getCurrentWindow().isVisible(); } catch { /* non-Tauri */ }
    // A global shortcut is usually pressed in another app: a visible but unfocused
    // window may sit behind it, where a toast would go unseen too.
    const seen = visible && document.hasFocus();
    // An OS notification that fails still leaves the toast, seen once the window opens.
    if (seen || !(await sendOSNotification('Zephyr', message).catch(() => false))) showNotification(message, type);
}

async function toggleProxy() {
    if (_actionLock) return;
    _actionLock = true;
    const lang = localStorage.getItem('lang') || 'en';
    const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[lang] || /** @type {any} */ (translations).en);
    try {
        // Without a subscription the system proxy would only reach DIRECT; the
        // switches open Add subscription instead, so the shortcut must not enable it.
        if (appStore.get('noSubscription') && !appStore.get('isSysProxyEnabled')) {
            void reportShortcutResult(t.sysProxyNeedsSubscription || 'Available once a subscription is added', 'warning');
            return;
        }
        const newState = await toggleSysProxy();
        if (newState) {
            void reportShortcutResult(t.proxyActive || 'System proxy enabled', 'success');
        } else {
            void reportShortcutResult(t.proxyInactive || 'System proxy disabled', 'info');
        }
        // Update tray after toggle
        await updateTrayStatus();
        updateTrayMenu().catch(() => {});
    } catch (err) {
        void reportShortcutResult(err?.toString?.() || 'Unknown error', 'error');
    } finally {
        _actionLock = false;
    }
}

async function toggleTun() {
    if (_actionLock) return;
    if (appStore.get('isNetworkUpdating')) return;
    _actionLock = true;
    try {
        // Simulate clicking the TUN toggle to reuse the full TUN switch logic
        // (including macOS root auth, persistConfigChanges, closeAllConnections, UI/tray updates)
        const tunToggle = /** @type {HTMLInputElement|null} */ (document.getElementById('tun-proxy-toggle'));
        if (!tunToggle) {
            apiLogger.warn('[GlobalShortcut] TUN toggle element not found');
            return;
        }
        // Flip the checked state and dispatch change event to trigger tun.js handler
        tunToggle.checked = !tunToggle.checked;
        tunToggle.dispatchEvent(new Event('change', { bubbles: true }));
    } catch (err) {
        const lang = localStorage.getItem('lang') || 'en';
        const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[lang] || /** @type {any} */ (translations).en);
        showNotification(`${t.tunToggleFailed || 'TUN toggle failed'}: ${err}`, 'error');
    } finally {
        _actionLock = false;
    }
}

async function switchMode(/** @type {string} */ mode) {
    if (_actionLock) return;
    _actionLock = true;
    const lang = localStorage.getItem('lang') || 'en';
    const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[lang] || /** @type {any} */ (translations).en);
    try {
        const outcome = await applyMode(mode, { silent: true });
        if (!outcome) {
            // Another network change holds the lock; say so, the window may be hidden.
            void reportShortcutResult(t.consoleSubUpdateBusy || 'Update in progress, please wait', 'info');
            return;
        }
        const modeNames = /** @type {Record<string, string>} */ ({ rule: t.modeRule || 'Rule', global: t.modeGlobal || 'Global', direct: t.modeDirect || 'Direct' });
        const switched = `${t.switchedTo || 'Switched to'} ${modeNames[mode] || mode}`;
        // The node could not carry over: one warning, on the channel the user can see.
        if (outcome === 'partial') void reportShortcutResult(`${switched} — ${t.notifSwitchFailed || 'Failed to switch node'}`, 'warning');
        else void reportShortcutResult(switched, 'success');
        await updateTrayStatus();
        updateTrayMenu().catch(() => {});
    } catch (err) {
        void reportShortcutResult(`${t.modeSwitchFailed || 'Mode switch failed'}: ${err}`, 'error');
    } finally {
        _actionLock = false;
    }
}
