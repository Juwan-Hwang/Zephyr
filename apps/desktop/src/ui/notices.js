// @ts-check
/**
 * Official notices from the Zephyr project, such as a security reminder.
 *
 * Checked about 15 seconds after start and then every 4 hours, on its own
 * timer, while Settings → Data & Security → "Receive official notices" is on.
 * The backend fetches and verifies the signed list; this module keeps the
 * notices that apply to this install and have not been acknowledged, and
 * shows them one at a time when the window is in view. With none, nothing is
 * shown at all.
 *
 * @module ui/notices
 */

import { invoke, openUrl, getCurrentWindow } from '../api.js';
import { COMMANDS } from '@zephyr/shared';
import { translations } from '../i18n.js';
import { appStore } from './state.js';
import { satisfiesRange } from '../utils/version-utils.js';
import { uiLogger } from '../utils/logger.js';
import { getSettingsCached } from './cache.js';
import { saveSettingsChecked } from './settings-helpers.js';
import { showNotification } from './notifications.js';
import {
    ICONS, notesHtml, statusHead, actionsHtml,
    createDialogShell, mountDialog, unmountDialog, otherDialogOpen, handleNotesLinkClick,
} from './dialog-notes.js';

const DIALOG_ID = 'notice-dialog';
const READ_KEY = 'zephyr.noticesRead';
const READ_LIMIT = 200;
export const FIRST_CHECK_MS = 15_000;
export const CHECK_INTERVAL_MS = 4 * 60 * 60 * 1000;
const LINK_PREFIX = 'https://github.com/Juwan-Hwang/';
const LINK_PATH = '/Juwan-Hwang/';

/**
 * @typedef {'info'|'warning'|'critical'} NoticeSeverity
 * @typedef {{
 *   id: string, severity: NoticeSeverity,
 *   title: Record<string, string>, body?: Record<string, string>,
 *   versions?: string, platforms?: string[], install?: string[],
 *   build?: 'official'|'unofficial'|'any',
 *   starts_at?: string, expires_at?: string, link?: string,
 * }} Notice
 * @typedef {{ version: string, platform: string, install: string, official: boolean, now: number }} NoticeEnv
 * @typedef {{ document: string, official_build: boolean, install: string, platform: string }} NoticesPayload
 */

/** @type {Notice[]} */
let queue = [];
/** @type {HTMLElement | null} */
let dialog = null;
/** @type {ReturnType<typeof mountDialog> | null} */
let trap = null;
let checking = false;
/** A check was asked for while one ran: run it once that one settles. */
let recheck = false;
/** @type {(() => void) | null} */
let stopWaiting = null;
/** Bumped when notices are turned off, so a check already under way shows nothing. */
let epoch = 0;
/** The switch was just turned off; its save may still be under way. */
let switchedOff = false;
/** Checks started so far, and how many had started when the user last closed the dialog. */
let checks = 0;
let dismissedAt = 0;
/** Times the user closed the dialog; a visibility wait across one is stale. */
let dismissals = 0;
/** @type {(() => void) | null} */
let stopTimers = null;

/** @param {string} key @param {string} fallback */
function t(key, fallback) {
    const all = /** @type {any} */ (translations);
    const v = (all[appStore.get('currentLang')] || all.en)[key];
    return typeof v === 'string' && v ? v : fallback;
}

/**
 * The text for `lang` from a per-language map: the language, then its base
 * ("zh" for "zh-TW"), then English, then the first one given.
 * @param {unknown} map
 * @param {string} lang
 */
export function pickText(map, lang) {
    if (!map || typeof map !== 'object') return '';
    const m = /** @type {Record<string, unknown>} */ (map);
    const ok = (/** @type {unknown} */ v) => typeof v === 'string' && v.trim() !== '';
    const code = String(lang || '');
    for (const key of [code, code.split('-')[0], 'en']) {
        if (key && ok(m[key])) return /** @type {string} */ (m[key]);
    }
    const first = Object.values(m).find(ok);
    return typeof first === 'string' ? first : '';
}

/**
 * The details link a notice may carry, or '' when it has none or it points
 * outside the project's GitHub account.
 * @param {unknown} link
 */
export function noticeLink(link) {
    if (typeof link !== 'string' || !link.startsWith(LINK_PREFIX)) return '';
    try {
        const url = new URL(link);
        // The path is checked after parsing too: "/Juwan-Hwang/../x" resolves elsewhere.
        return url.protocol === 'https:' && url.host === 'github.com' && url.pathname.startsWith(LINK_PATH) ? url.href : '';
    } catch {
        return '';
    }
}

/** @param {unknown} n @returns {n is Notice} */
function isNotice(n) {
    if (!n || typeof n !== 'object') return false;
    const o = /** @type {Record<string, unknown>} */ (n);
    return typeof o.id === 'string' && o.id !== ''
        && (o.severity === 'info' || o.severity === 'warning' || o.severity === 'critical')
        && pickText(o.title, 'en') !== '';
}

/**
 * The well-formed notices in a document; anything unreadable yields none.
 * @param {string} document
 * @returns {Notice[]}
 */
export function parseNotices(document) {
    try {
        const doc = JSON.parse(document);
        if (!doc || doc.schema !== 1 || !Array.isArray(doc.notices)) return [];
        return doc.notices.filter(isNotice);
    } catch {
        return [];
    }
}

/**
 * Whether a list field (platforms, install) admits `value`. Missing admits
 * everything; anything but a list admits nothing.
 * @param {unknown} list @param {string} value
 */
function listAdmits(list, value) {
    if (list === undefined || list === null) return true;
    return Array.isArray(list) && list.includes(value);
}

/**
 * Whether a notice is meant for this install right now.
 * @param {Notice} n
 * @param {NoticeEnv} env
 */
export function noticeApplies(n, env) {
    if (!satisfiesRange(env.version, n.versions)) return false;
    if (!listAdmits(n.platforms, env.platform)) return false;
    if (!listAdmits(n.install, env.install)) return false;
    const build = n.build ?? 'any';
    if (build === 'official' && !env.official) return false;
    if (build === 'unofficial' && env.official) return false;
    if (build !== 'any' && build !== 'official' && build !== 'unofficial') return false;
    return inWindow(n, env.now);
}

/**
 * Whether `now` is inside a notice's starts_at / expires_at window.
 * @param {Notice} n @param {number} now
 */
export function inWindow(n, now) {
    if (n.starts_at !== undefined) {
        const start = Date.parse(n.starts_at);
        if (Number.isNaN(start) || now < start) return false;
    }
    if (n.expires_at !== undefined) {
        const end = Date.parse(n.expires_at);
        if (Number.isNaN(end) || now >= end) return false;
    }
    return true;
}

/** Drop queued notices whose time window has passed (the window may have sat hidden). */
function pruneQueue() {
    const now = Date.now();
    queue = queue.filter((n) => inWindow(n, now));
}

/** @returns {string[]} */
function readIds() {
    try {
        const ids = JSON.parse(localStorage.getItem(READ_KEY) || '[]');
        return Array.isArray(ids) ? ids.filter((id) => typeof id === 'string') : [];
    } catch {
        return [];
    }
}

/** @param {string} id */
function markRead(id) {
    const ids = readIds().filter((x) => x !== id);
    ids.push(id);
    try { localStorage.setItem(READ_KEY, JSON.stringify(ids.slice(-READ_LIMIT))); } catch { /* storage unavailable */ }
}

/**
 * The notices from a fetched payload that apply here and are not acknowledged.
 * @param {NoticesPayload} payload
 * @param {string} version
 * @param {number} now
 */
export function selectNotices(payload, version, now) {
    /** @type {NoticeEnv} */
    const env = {
        version, now,
        platform: String(payload?.platform || ''),
        install: String(payload?.install || ''),
        official: payload?.official_build === true,
    };
    const read = new Set(readIds());
    return parseNotices(String(payload?.document || ''))
        .filter((n) => !read.has(n.id) && noticeApplies(n, env));
}

/** Whether the user can see the window now (not hidden to the tray or minimized). */
async function windowSeen() {
    if (document.visibilityState === 'hidden') return false;
    try { return await getCurrentWindow().isVisible(); } catch { return true; /* non-Tauri */ }
}

/**
 * Show the queue once the window is in view and no other dialog is up; wait
 * for that otherwise.
 */
async function showWhenSeen() {
    pruneQueue();
    if (!queue.length) { closeDialog(); return; }
    if (dialog) { render(); return; }
    const seen = dismissals;
    const visible = !otherDialogOpen() && await windowSeen();
    // Closed by the user while this call waited: wait for the next check.
    if (seen !== dismissals) return;
    if (visible) {
        pruneQueue();
        if (!dialog && queue.length && !otherDialogOpen()) openDialog();
    }
    // A newer call may have opened the dialog while this one awaited.
    if (dialog || !queue.length || stopWaiting) return;
    const retry = () => {
        if (document.visibilityState === 'hidden' || otherDialogOpen()) return;
        stopWaiting?.();
        void showWhenSeen();
    };
    // Modals hide by class or attribute; the update dialog leaves the body.
    const observer = new MutationObserver(retry);
    observer.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['class', 'hidden'] });
    window.addEventListener('focus', retry);
    document.addEventListener('visibilitychange', retry);
    stopWaiting = () => {
        observer.disconnect();
        window.removeEventListener('focus', retry);
        document.removeEventListener('visibilitychange', retry);
        stopWaiting = null;
    };
}

/** @param {NoticeSeverity} severity */
function headTone(severity) {
    if (severity === 'critical') return { tone: /** @type {const} */ ('danger'), icon: ICONS.alert };
    if (severity === 'warning') return { tone: /** @type {const} */ ('warning'), icon: ICONS.alert };
    return { tone: /** @type {const} */ ('accent'), icon: ICONS.info };
}

function render() {
    if (!dialog) return;
    const n = queue[0];
    const body = dialog.querySelector('#ntc-body');
    const foot = dialog.querySelector('#ntc-actions');
    if (!n || !body || !foot) return;
    const lang = String(appStore.get('currentLang') || 'en');
    const hadFocus = dialog.contains(document.activeElement);
    const { tone, icon } = headTone(n.severity);
    const title = pickText(n.title, lang);
    const more = queue.length - 1;
    const sub = more > 0 ? t('noticeRemaining', '@@n@@ more after this one').replace('@@n@@', String(more)) : '';
    const notes = notesHtml(pickText(n.body, lang));
    dialog.dataset.severity = n.severity;
    dialog.dataset.notice = n.id;
    const html = statusHead(tone, icon, title, sub) + (notes ? `<div class="upd-notes custom-scrollbar" tabindex="0">${notes}</div>` : '');
    // eslint-disable-next-line no-unsanitized/property -- title escaped by statusHead, notes sanitized by notesHtml
    body.innerHTML = html; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    const status = dialog.querySelector('#ntc-status');
    if (status) status.textContent = title;
    /** @type {{ id: string, label: string, kind: 'primary'|'ghost' }[]} */
    const actions = [];
    if (noticeLink(n.link)) actions.push({ id: 'ntc-link', label: t('noticeDetails', 'View details'), kind: 'ghost' });
    actions.push({ id: 'ntc-ack', label: t('noticeAck', 'Got it'), kind: 'primary' });
    // eslint-disable-next-line no-unsanitized/property -- labels escaped via actionsHtml
    foot.innerHTML = actionsHtml(actions); // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    if (hadFocus) /** @type {HTMLElement | null} */ (foot.querySelector('.btn-primary'))?.focus();
}

/** Closed by the user without acknowledging: back at the next check started from now. */
function dismiss() {
    dismissedAt = checks;
    dismissals++;
    stopWaiting?.();
    closeDialog();
}

/** Take the dialog down; the queue stays. */
function closeDialog() {
    if (!dialog) return;
    trap?.deactivate();
    trap = null;
    unmountDialog(dialog);
    dialog = null;
}

function acknowledge() {
    const n = queue.shift();
    if (n) markRead(n.id);
    pruneQueue();
    if (queue.length) render();
    else closeDialog();
}

function openDialog() {
    const el = createDialogShell({ id: DIALOG_ID, prefix: 'ntc', title: t('noticeDialogTitle', 'Notice from Zephyr'), closeLabel: t('close', 'Close') });
    el.addEventListener('click', (e) => {
        const target = /** @type {HTMLElement} */ (e.target);
        if (target === el) { dismiss(); return; }
        if (handleNotesLinkClick(e)) return;
        const id = target.closest('button')?.id;
        if (id === 'ntc-x') dismiss();
        else if (id === 'ntc-ack') acknowledge();
        else if (id === 'ntc-link') {
            const href = noticeLink(queue[0]?.link);
            if (href) openUrl(href).catch((err) => uiLogger.warn('Failed to open notice link', err));
        }
    });
    stopWaiting?.();
    dialog = el;
    trap = mountDialog(el, () => dismiss());
    render();
    trap.activate();
}

/**
 * Fetch the notices once and show the new ones that apply. Does nothing while
 * the setting is off, or while a check is already running.
 */
export async function checkNotices() {
    if (checking) return;
    checking = true;
    const started = epoch;
    const seq = ++checks;
    try {
        const settings = await invoke(COMMANDS.GET_SETTINGS);
        // Turned off here but not saved yet: the stored value is still on.
        if (settings?.notices_enabled === false || switchedOff) return;
        const [payload, version] = await Promise.all([
            invoke(COMMANDS.FETCH_NOTICES),
            invoke(COMMANDS.GET_APP_VERSION),
        ]);
        if (started !== epoch || switchedOff) return;
        const found = selectNotices(payload, String(version || ''), Date.now());
        // The latest signed list wins: withdrawn notices leave the queue and
        // edited ones take their new text, in the order already shown.
        const latest = new Map(found.map((n) => [n.id, n]));
        const kept = queue.flatMap((n) => latest.get(n.id) ?? []);
        const keptIds = new Set(kept.map((n) => n.id));
        queue = [...kept, ...found.filter((n) => !keptIds.has(n.id))];
    } catch (err) {
        uiLogger.info('[notices] check skipped', err);
        return;
    } finally {
        checking = false;
        if (recheck) { recheck = false; void checkNotices(); }
    }
    // Dismissed while this check ran: wait for the next one.
    if (seq <= dismissedAt) return;
    await showWhenSeen();
}

/**
 * Start the checks: once shortly after start, then every 4 hours.
 * @returns {() => void} stops them
 */
export function startNotices() {
    if (stopTimers) return stopTimers;
    const first = setTimeout(() => { void checkNotices(); }, FIRST_CHECK_MS);
    const every = setInterval(() => { void checkNotices(); }, CHECK_INTERVAL_MS);
    stopTimers = () => {
        clearTimeout(first);
        clearInterval(every);
        stopTimers = null;
    };
    return stopTimers;
}

/**
 * Settings → Data & Security → "Receive official notices" (on by default).
 * Not clickable until the saved value is read; a failed save puts it back.
 * @returns {() => void}
 */
export function initNoticesToggle() {
    const toggle = /** @type {HTMLInputElement | null} */ (document.getElementById('setting-notices-enabled'));
    if (!toggle) return () => {};
    toggle.disabled = true;
    let saved = true;
    let changes = 0;
    void getSettingsCached().then((s) => {
        if (changes) return;
        saved = /** @type {any} */ (s)?.notices_enabled !== false;
        toggle.checked = saved;
    }).catch(() => {
        toggle.checked = true;
    }).finally(() => {
        toggle.disabled = false;
    });
    const onChange = async () => {
        const on = toggle.checked;
        const mine = ++changes;
        switchedOff = !on;
        if (!on) stopShowing();
        try {
            await saveSettingsChecked({ notices_enabled: on });
            saved = on;
            // Back on: fetch what turning off cleared, or what was never fetched.
            if (on && mine === changes) requestCheck();
        } catch {
            if (mine === changes) {
                toggle.checked = saved;
                switchedOff = !saved;
                // Back to off: drop what a check showed in between.
                if (!saved) stopShowing();
                // Turning off did not stick: bring back what it cleared.
                if (!on && saved) requestCheck();
            }
            showNotification(t('saveFailed', 'Save failed'), 'error');
        }
    };
    toggle.addEventListener('change', onChange);
    return () => toggle.removeEventListener('change', onChange);
}

/** Turned off: forget what is queued, close the dialog and ignore a check under way. */
function stopShowing() {
    epoch++;
    queue = [];
    recheck = false;
    stopWaiting?.();
    closeDialog();
}

/** Check now, or once the check under way settles (its result may be stale). */
function requestCheck() {
    if (checking) recheck = true;
    else void checkNotices();
}

/** Test hook: drop the dialog, the queue and the timers. */
export function _resetNoticesForTests() {
    stopTimers?.();
    stopWaiting?.();
    closeDialog();
    queue = [];
    checking = false;
    recheck = false;
    switchedOff = false;
    checks = 0;
    dismissedAt = 0;
}
