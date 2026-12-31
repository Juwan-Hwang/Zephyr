// @ts-check
/**
 * Settings > Proxy: "Latency Test Address" and "Download Speed Test".
 *
 * The download speed test is off until its switch is turned on; only then do
 * the proxies page show its buttons and sort, and can its file and time limit
 * be edited here.
 *
 * Each row shows its current value; the value opens a small dialog. The four
 * common latency addresses and the three test files are choice cards (four or
 * more single-choice options with a line of detail each); the per-node time
 * limit is a segmented control (three short options).
 *
 * @module ui/settings/speed-settings
 */

import { setLatencyTestUrl } from '../../api.js';
import { DEFAULT_LATENCY_TEST_URL, normalizeLatencyTestUrl, effectiveLatencyUrl } from '../../latency-defaults.js';
import { t } from '../../i18n.js';
import { escapeHtml } from '../../utils/sanitize.js';
import { createFocusTrap } from '../../utils/focus-trap.js';
import { dialogLeave } from '../dialog-motion.js';
import { getSettingsCached } from '../cache.js';
import { saveSettingsChecked } from '../settings-helpers.js';
import { showNotification } from '../notifications.js';
import { resetExitIp } from '../exit-ip.js';
import { Bus, Events } from '../events.js';
import { appStore } from '../state.js';
import {
    SPEED_TEST_FILES, SPEED_TEST_SECS, DEFAULT_SPEED_TEST_URL,
    speedTestSettingsOf, saveSpeedTestSettings, isValidSpeedTestUrl,
} from '../speed-test.js';

/** Exit of the settings dialogs, the shared fast motion (--motion-fast). */
const LEAVE_MS = 120;

/** Common latency test addresses; the first is the built-in default. */
export const LATENCY_PRESETS = Object.freeze([
    { id: 'google', labelKey: 'latencyPresetGoogle', label: 'Google', host: 'www.gstatic.com', url: DEFAULT_LATENCY_TEST_URL },
    { id: 'cloudflare', labelKey: '', label: 'Cloudflare', host: 'cp.cloudflare.com', url: 'https://cp.cloudflare.com/generate_204' },
    { id: 'apple', labelKey: '', label: 'Apple', host: 'captive.apple.com', url: 'https://captive.apple.com/hotspot-detect.html' },
    { id: 'xiaomi', labelKey: 'latencyPresetXiaomi', label: 'Xiaomi', host: 'connect.rom.miui.com', url: 'https://connect.rom.miui.com/generate_204' },
]);

/** @param {typeof LATENCY_PRESETS[number]} p */
const presetLabel = (p) => (p.labelKey ? t(p.labelKey) || p.label : p.label);

/** @param {string} url */
function hostOf(url) {
    try { return new URL(url).host; } catch { return url; }
}

/** @param {string} url */
function isHttpUrl(url) {
    try {
        const u = new URL(url);
        return (u.protocol === 'http:' || u.protocol === 'https:') && !!u.hostname;
    } catch {
        return false;
    }
}

/** @param {any} s the saved settings @returns {string} */
function latencyUrlOf(s) {
    return normalizeLatencyTestUrl(s?.latency_test_url);
}

/**
 * @param {string} id
 * @param {string} text
 */
function setValue(id, text) {
    const span = document.querySelector(`#${id} > span`);
    if (span) span.textContent = text;
}

/** Show the current values on the two rows. */
let renderSeq = 0;
export async function renderSpeedSettingRows() {
    // A render that started earlier and finishes later must not show older values.
    const seq = ++renderSeq;
    /** @type {any} */
    let saved = null;
    try { saved = await getSettingsCached(); } catch {
        if (seq === renderSeq) {
            setValue('btn-latency-test-url', '—');
            setValue('btn-speed-test-setting', '—');
        }
        return;
    }
    const configured = latencyUrlOf(saved);
    const lat = effectiveLatencyUrl(configured, appStore.get('kernelInfo'));
    const { url, maxSecs, file } = speedTestSettingsOf(saved);
    if (seq !== renderSeq) return;
    const p = LATENCY_PRESETS.find((x) => x.url === lat);
    setValue('btn-latency-test-url', lat !== configured ? t('kernelHttpsDelay') : p ? presetLabel(p) : hostOf(lat));
    setValue('btn-speed-test-setting', `${file ? file.label : hostOf(url)} · ${t('speedTestSecs', { secs: String(maxSecs) })}`);
}

/** The close of each open dialog, by id. */
/** @type {Map<string, () => void>} */
const openDialogs = new Map();
/** @type {Set<Promise<boolean>>} */
const pendingDialogSaves = new Set();
let dialogReadEpoch = 0;
const settingsVisible = () => !document.querySelector('[data-page="settings"]')?.classList.contains('hidden');
/** A successful reset invalidates editors, pending reads and queued editor saves. */
let settingsResetEpoch = 0;

/**
 * Open a dialog with `body` and Cancel / Save. `onSave` returns false to keep
 * it open (an invalid address).
 * @param {{ id: string, title: string, sub?: string, body: string, onReady?: (root: HTMLElement) => void, onSave: (root: HTMLElement) => Promise<boolean> }} opts
 */
function openDialog({ id, title, sub = '', body, onReady, onSave }) {
    // Opened again before the first one closed: close that one properly
    // (its focus trap with it), not just its markup.
    openDialogs.get(id)?.();
    document.getElementById(id)?.remove();
    const modal = document.createElement('div');
    modal.id = id;
    modal.className = 'fixed inset-0 z-[var(--z-modal)] flex items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md';
    // eslint-disable-next-line no-unsanitized/property -- every dynamic part is escaped by the callers
    modal.innerHTML = `
        <div class="glass-card dialog-card speed-dialog-panel w-[440px] max-w-[90vw] p-6" role="dialog" aria-modal="true" aria-labelledby="${id}-title">
            <h3 id="${id}-title" class="dialog-title mb-1">${escapeHtml(title)}</h3>
            ${sub ? `<p class="text-xs text-[var(--text-secondary)] mb-5">${escapeHtml(sub)}</p>` : '<div class="mb-4"></div>'}
            ${body}
            <div class="flex gap-3 justify-end mt-6">
                <button type="button" class="btn-ghost" data-act="cancel">${escapeHtml(t('cancel') || 'Cancel')}</button>
                <button type="button" class="btn-primary" data-act="save">${escapeHtml(t('save') || 'Save')}</button>
            </div>
        </div>`; // nosemgrep: js-innerhtml-assignment — escaped above
    document.body.appendChild(modal);
    let closing = false;
    const close = () => {
        if (closing) return;
        closing = true;
        if (openDialogs.get(id) === close) openDialogs.delete(id);
        trap.deactivate();
        // The shared dialog exit: the card fades and shrinks, the backdrop
        // fades. It is no longer this dialog (a reopen builds a new one)
        // and takes no input while it goes.
        modal.removeAttribute('id');
        // Its inner ids too: a reopen inside the fade builds the same ids,
        // and a label or aria reference must resolve to the new dialog.
        modal.querySelectorAll('[id]').forEach((el) => el.removeAttribute('id'));
        modal.inert = true;
        dialogLeave(modal.querySelector('.dialog-card'));
        modal.style.pointerEvents = 'none';
        modal.style.transition = `opacity ${LEAVE_MS}ms ease-in`;
        modal.style.opacity = '0';
        setTimeout(() => modal.remove(), LEAVE_MS);
    };
    openDialogs.set(id, close);
    // The checked choice takes focus first, so arrow keys start from it.
    const checked = /** @type {HTMLElement|null} */ (modal.querySelector('[role="radio"][aria-checked="true"]'));
    const trap = createFocusTrap(modal, { onEscape: close, ...(checked ? { initialFocus: checked } : {}) });
    modal.addEventListener('click', (e) => { if (e.target === modal) close(); });
    modal.querySelector('[data-act="cancel"]')?.addEventListener('click', close);
    const saveBtn = /** @type {HTMLButtonElement | null} */ (modal.querySelector('[data-act="save"]'));
    saveBtn?.addEventListener('click', async () => {
        // One write at a time: a second Save waits for the first to report.
        if (saveBtn.disabled) return;
        saveBtn.disabled = true;
        const editable = [...modal.querySelectorAll('input, select, textarea, button[role="radio"]')]
            .filter((control) => !(/** @type {HTMLInputElement} */ (control)).disabled);
        /** @type {HTMLElement | null} */
        let invalidFocus = null;
        let saved = false;
        try {
            const saving = onSave(modal);
            pendingDialogSaves.add(saving);
            const focused = document.activeElement;
            if (focused instanceof HTMLElement && editable.includes(focused)) invalidFocus = focused;
            editable.forEach((control) => { /** @type {HTMLInputElement} */ (control).disabled = true; });
            try { saved = await saving; }
            finally { pendingDialogSaves.delete(saving); }
            if (saved) close();
        } finally {
            saveBtn.disabled = false;
            editable.forEach((control) => { /** @type {HTMLInputElement} */ (control).disabled = false; });
            if (!saved && modal.isConnected && invalidFocus
                && (document.activeElement === document.body || document.activeElement === saveBtn)) invalidFocus.focus();
        }
    });
    // Choice cards / segmented radios: clicking one checks it.
    modal.querySelectorAll('[role="radiogroup"]').forEach((group) => {
        group.querySelectorAll('[role="radio"]').forEach((r) => r.addEventListener('click', () => {
            group.querySelectorAll('[role="radio"]').forEach((x) => {
                x.setAttribute('aria-checked', x === r ? 'true' : 'false');
                x.classList.toggle('active', x === r);
            });
            group.dispatchEvent(new CustomEvent('choice', { detail: /** @type {HTMLElement} */ (r).dataset.value }));
        }));
    });
    onReady?.(modal);
    trap.activate();
}

/**
 * @param {{ value: string, title: string, desc: string, checked: boolean }[]} items
 * @param {string} label
 */
function choiceGrid(items, label) {
    return `<div class="choice-grid" role="radiogroup" aria-label="${escapeHtml(label)}">${items.map((i) => `<button type="button" role="radio" class="choice-card" aria-checked="${i.checked}" data-value="${escapeHtml(i.value)}"><span class="choice-card-title">${escapeHtml(i.title)}</span><span class="choice-card-desc">${escapeHtml(i.desc)}</span></button>`).join('')}</div>`;
}

/**
 * Whether the saved settings can be read now. A dialog opened on defaults
 * after a failed read would save them over the user's own values.
 * @param {() => boolean} isCurrent
 */
async function readSettingsOrWarn(isCurrent) {
    try {
        // A dismissed editor may still be persisting. Read only after it has
        // finished so the next editor compares changes with accepted values.
        await Promise.allSettled([...pendingDialogSaves]);
        return { s: /** @type {any} */ (await getSettingsCached()) };
    } catch (e) {
        if (isCurrent()) showNotification(String(e), 'error');
        return null;
    }
}

export async function openLatencyUrlDialog() {
    const openedAt = settingsResetEpoch;
    const readAt = ++dialogReadEpoch;
    // Read once: a second read that failed would open on the default and
    // save it over the user's own address.
    const read = await readSettingsOrWarn(() => openedAt === settingsResetEpoch && readAt === dialogReadEpoch && settingsVisible());
    if (!read || openedAt !== settingsResetEpoch || readAt !== dialogReadEpoch || !settingsVisible()) return;
    const current = latencyUrlOf(read.s);
    const id = 'latency-url-modal';
    openDialog({
        id,
        title: t('latencyTestUrl'),
        sub: t('latencyTestUrlDesc'),
        body: `
            <span class="speed-setting-label">${escapeHtml(t('latencyTestUrlCommon'))}</span>
            ${choiceGrid(LATENCY_PRESETS.map((p) => ({ value: p.url, title: presetLabel(p), desc: p.host, checked: p.url === current })), t('latencyTestUrlCommon'))}
            <label class="speed-setting-label mt-4" for="${id}-input">${escapeHtml(t('latencyTestUrlField'))}</label>
            <input id="${id}-input" type="text" spellcheck="false" autocomplete="off" class="form-control form-control-md form-control-mono w-full text-xs" value="${escapeHtml(current === DEFAULT_LATENCY_TEST_URL ? '' : current)}" placeholder="${escapeHtml(DEFAULT_LATENCY_TEST_URL)}" aria-describedby="${id}-hint">
            <p id="${id}-hint" class="edit-field-hint mt-1.5">${escapeHtml(t('latencyTestUrlHint'))}</p>`,
        onReady: (root) => {
            const input = /** @type {HTMLInputElement} */ (root.querySelector(`#${id}-input`));
            root.querySelector('.choice-grid')?.addEventListener('choice', (e) => {
                const v = /** @type {CustomEvent} */ (e).detail;
                input.value = v === DEFAULT_LATENCY_TEST_URL ? '' : v;
            });
            input.addEventListener('input', () => {
                const v = input.value.trim() || DEFAULT_LATENCY_TEST_URL;
                root.querySelectorAll('.choice-card').forEach((c) => c.setAttribute('aria-checked', String(/** @type {HTMLElement} */ (c).dataset.value === v)));
            });
        },
        onSave: async (root) => {
            if (openedAt !== settingsResetEpoch) return true;
            const input = /** @type {HTMLInputElement} */ (root.querySelector(`#${id}-input`));
            const v = input.value.trim();
            if (v && !isHttpUrl(v)) {
                showNotification(t('testUrlInvalid'), 'warning');
                input.focus();
                return false;
            }
            // Saved as parsed (`https:example.com` → `https://example.com/`), the
            // form the test itself accepts, so the row shows what is tested.
            const url = v ? new URL(v).href : '';
            if ((url || DEFAULT_LATENCY_TEST_URL) === current) return true;
            try {
                await saveSettingsChecked({ latency_test_url: !url || url === DEFAULT_LATENCY_TEST_URL ? null : url }, () => openedAt === settingsResetEpoch);
            } catch {
                showNotification(t('saveFailed') || 'Save failed', 'error');
                return false;
            }
            if (openedAt !== settingsResetEpoch) return true;
            setLatencyTestUrl(url);
            await renderSpeedSettingRows();
            return true;
        },
    });
}

export async function openSpeedTestDialog() {
    const openedAt = settingsResetEpoch;
    const readAt = ++dialogReadEpoch;
    const read = await readSettingsOrWarn(() => openedAt === settingsResetEpoch && readAt === dialogReadEpoch && settingsVisible());
    if (!read || openedAt !== settingsResetEpoch || readAt !== dialogReadEpoch || !settingsVisible()) return;
    // Turned off while the settings were read: the row is unavailable now.
    if (/** @type {HTMLButtonElement | null} */ (document.getElementById('btn-speed-test-setting'))?.disabled) return;
    const { url, maxSecs, file } = speedTestSettingsOf(read.s);
    const id = 'speed-test-modal';
    const custom = file ? '' : url;
    openDialog({
        id,
        title: t('speedTestSetting'),
        body: `
            <span class="speed-setting-label">${escapeHtml(t('speedTestFile'))}</span>
            ${choiceGrid([
                ...SPEED_TEST_FILES.map((f) => ({ value: f.url, title: f.label, desc: f.host, checked: file?.url === f.url })),
                { value: 'custom', title: t('speedTestCustom'), desc: custom ? hostOf(custom) : t('speedTestCustomDesc'), checked: !file },
            ], t('speedTestFile'))}
            <div id="${id}-custom" class="${file ? 'hidden' : ''} mt-3">
                <input id="${id}-input" type="text" spellcheck="false" autocomplete="off" class="form-control form-control-md form-control-mono w-full text-xs" value="${escapeHtml(custom)}" placeholder="https://" aria-label="${escapeHtml(t('speedTestCustomDesc'))}">
            </div>
            <span class="speed-setting-label mt-4">${escapeHtml(t('speedTestMaxSecs'))}</span>
            <div class="seg-tabs w-full" role="radiogroup" aria-label="${escapeHtml(t('speedTestMaxSecs'))}">
                ${SPEED_TEST_SECS.map((s) => `<button type="button" role="radio" class="seg-tab flex-1 justify-center${s === maxSecs ? ' active' : ''}" aria-checked="${s === maxSecs}" data-value="${s}">${escapeHtml(t('speedTestSecs', { secs: String(s) }))}</button>`).join('')}
            </div>`,
        onReady: (root) => {
            const wrap = root.querySelector(`#${id}-custom`);
            root.querySelector('.choice-grid')?.addEventListener('choice', (e) => {
                const isCustom = /** @type {CustomEvent} */ (e).detail === 'custom';
                wrap?.classList.toggle('hidden', !isCustom);
            });
        },
        onSave: async (root) => {
            if (openedAt !== settingsResetEpoch) return true;
            const pick = /** @type {HTMLElement|null} */ (root.querySelector('.choice-grid [aria-checked="true"]'))?.dataset.value || DEFAULT_SPEED_TEST_URL;
            const secs = Number(/** @type {HTMLElement|null} */ (root.querySelector('.seg-tabs [aria-checked="true"]'))?.dataset.value) || maxSecs;
            let chosen = pick;
            if (pick === 'custom') {
                const input = /** @type {HTMLInputElement} */ (root.querySelector(`#${id}-input`));
                chosen = input.value === url ? url : input.value.trim();
                if (chosen !== url && !isValidSpeedTestUrl(chosen)) {
                    showNotification(t('testUrlInvalid'), 'warning');
                    input.focus();
                    return false;
                }
                if (chosen !== url) chosen = new URL(chosen).href;
            }
            /** @type {{ url?: string, maxSecs?: number }} */
            const patch = {};
            if (chosen !== url) patch.url = chosen;
            if (secs !== maxSecs) patch.maxSecs = secs;
            if (Object.keys(patch).length === 0) return true;
            try {
                await saveSpeedTestSettings(patch, () => openedAt === settingsResetEpoch);
            } catch {
                showNotification(t('saveFailed') || 'Save failed', 'error');
                return false;
            }
            await renderSpeedSettingRows();
            return true;
        },
    });
}

/**
 * @typedef {{ exitIp: number, speedTest: number }} SpeedSettingsResetToken
 */

/**
 * Taken when Restore Defaults queues its settings write: a move of the IP
 * switch or the speed-test switch after this lands after that write, so the
 * reset must not undo it.
 * @returns {SpeedSettingsResetToken}
 */
export function speedSettingsResetToken() {
    return { exitIp: exitIpToggleEpoch, speedTest: speedTestToggleEpoch };
}

/**
 * Restore Defaults saved the defaults of these settings: use them now.
 * @param {SpeedSettingsResetToken} [token] from speedSettingsResetToken() when the write was queued
 */
export function afterSpeedSettingsReset(token = speedSettingsResetToken()) {
    settingsResetEpoch += 1;
    for (const close of [...openDialogs.values()]) close();
    setLatencyTestUrl('');
    // The reset stored off, even when a newer move is still queued: a failed
    // newer save then puts the switch back to what is stored.
    exitIpSaved = false;
    // The persisted reset invalidates work immediately, even if a newer
    // toggle save still owns the eventual displayed value.
    resetExitIp();
    // The switch moved after the reset's write was queued: that save lands
    // after the reset's and reports itself, so the switch is left as it is.
    if (exitIpToggleEpoch === token.exitIp) {
        const toggle = /** @type {HTMLInputElement | null} */ (document.getElementById('setting-show-exit-ip'));
        exitIpResetEpoch = ++exitIpToggleEpoch;
        exitIpUnpublished = false;
        // The saved value is known now (off), even when the first read failed.
        if (toggle) {
            toggle.checked = false;
            toggle.disabled = false;
        }
        // Always: a lookup the switch started while the reset ran must not land.
        Bus.emit(Events.EXIT_IP_SETTING_CHANGED, false);
    } else {
        // The stored off applies now; the newer save still owns the checkbox.
        Bus.emit(Events.EXIT_IP_SETTING_CHANGED, false);
        exitIpUnpublished = true;
    }
    // The download speed test, the same way: stored off, a newer move keeps its switch.
    speedTestSaved = false;
    if (speedTestToggleEpoch === token.speedTest) {
        const toggle = /** @type {HTMLInputElement | null} */ (document.getElementById('setting-speed-test-enabled'));
        speedTestResetEpoch = ++speedTestToggleEpoch;
        speedTestUnpublished = false;
        if (toggle) {
            toggle.checked = false;
            toggle.disabled = false;
        }
        syncSpeedTestRow(false);
        publishSpeedTest(false);
    } else {
        publishSpeedTest(false);
        speedTestUnpublished = true;
    }
    void renderSpeedSettingRows();
}

/** Bumped by every change of the switch (and a reset): an older read must not overwrite it. */
let exitIpToggleEpoch = 0;
/** The epoch of the last reset. */
let exitIpResetEpoch = 0;
/** The value last saved, which a failed save puts back. */
let exitIpSaved = false;
/** A save succeeded but left telling the pages to a newer move, which has not told them yet. */
let exitIpUnpublished = false;

/** The download speed test switch, kept the way the IP switch is (see above). */
let speedTestToggleEpoch = 0;
let speedTestResetEpoch = 0;
let speedTestSaved = false;
let speedTestUnpublished = false;

/**
 * The file and time-limit row needs the test: unavailable while the switch
 * is off (as the scheduled test is while scoring is off), its editor closed.
 * @param {boolean} on
 */
function syncSpeedTestRow(on) {
    const btn = /** @type {HTMLButtonElement | null} */ (document.getElementById('btn-speed-test-setting'));
    if (btn) btn.disabled = !on;
    document.getElementById('row-speed-test')?.classList.toggle('opacity-50', !on);
    if (!on) openDialogs.get('speed-test-modal')?.();
}

/**
 * Tell the app the saved value: the store for synchronous reads, the bus for
 * the pages that follow it live (the proxies page, the running test).
 * @param {boolean} on
 */
function publishSpeedTest(on) {
    appStore.set('speedTestEnabled', on);
    Bus.emit(Events.SPEED_TEST_SETTING_CHANGED, on);
}

/** Wire the two rows. Returns a cleanup function. */
export function initSpeedSettings() {
    const lat = document.getElementById('btn-latency-test-url');
    const spd = document.getElementById('btn-speed-test-setting');
    const onLat = () => { void openLatencyUrlDialog(); };
    const onSpd = () => { void openSpeedTestDialog(); };
    lat?.addEventListener('click', onLat);
    spd?.addEventListener('click', onSpd);
    void renderSpeedSettingRows();
    // The values are written here, not by the translation pass: redraw them in the new language.
    const offLang = Bus.on(Events.I18N_APPLIED, () => { void renderSpeedSettingRows(); });
    const offSession = appStore.watchEach('kernelInfo', () => { void renderSpeedSettingRows(); });
    const stopIp = initExitIpToggle();
    const stopSpeedTestToggle = initSpeedTestToggle();
    const page = document.querySelector('[data-page="settings"]');
    const visibility = new MutationObserver(() => {
        if (settingsVisible()) return;
        dialogReadEpoch++;
        for (const close of [...openDialogs.values()]) close();
    });
    if (page) visibility.observe(page, { attributes: true, attributeFilter: ['class'] });
    return () => {
        dialogReadEpoch++;
        visibility.disconnect();
        lat?.removeEventListener('click', onLat);
        spd?.removeEventListener('click', onSpd);
        if (typeof offLang === 'function') offLang();
        offSession();
        stopIp();
        stopSpeedTestToggle();
        // A dialog still open goes with the page (its focus trap too).
        for (const close of [...openDialogs.values()]) close();
    };
}

/**
 * "Show IP address": the home pages show the address websites see, under
 * the current node.
 * @returns {() => void}
 */
export function initExitIpToggle() {
    const toggle = /** @type {HTMLInputElement | null} */ (document.getElementById('setting-show-exit-ip'));
    if (!toggle) return () => {};
    const readAt = exitIpToggleEpoch;
    // Not clickable until the saved value is known: a failed save puts that
    // value back, so a guessed one could turn a saved "on" off on screen only.
    toggle.disabled = true;
    let stopped = false;
    void (async () => {
        // Tried until it answers (more slowly after a few misses): the switch
        // must not stay dead for the rest of the session.
        let attempt = 0;
        while (!stopped && exitIpToggleEpoch === readAt) {
            if (attempt) await new Promise((r) => setTimeout(r, attempt < 3 ? 2000 : 10_000));
            if (stopped || exitIpToggleEpoch !== readAt) return;
            try {
                const s = await getSettingsCached();
                if (stopped) return;
                if (exitIpToggleEpoch === readAt) { // a reset meanwhile is newer
                    const on = !!(/** @type {any} */ (s)?.show_exit_ip);
                    exitIpSaved = on;
                    toggle.checked = on;
                }
                toggle.disabled = false;
                return;
            } catch { /* tried again below */ }
            attempt++;
        }
    })();
    const onChange = async () => {
        const on = toggle.checked;
        const mine = ++exitIpToggleEpoch;
        try {
            await saveSettingsChecked({ show_exit_ip: on });
            // Queued before the reset's write, so the reset's "off" landed
            // after it and is what is stored and shown.
            if (exitIpResetEpoch > mine) return;
            // Saved, so a later failed save puts this value back.
            exitIpSaved = on;
            if (!on) {
                // Stop and hide lookups as soon as off is durable, even if a
                // newer on choice is still waiting to save. Its checkbox stays.
                exitIpUnpublished = false;
                resetExitIp();
                Bus.emit(Events.EXIT_IP_SETTING_CHANGED, false);
                return;
            }
            // A newer move is on screen: its own save reports.
            if (mine !== exitIpToggleEpoch) {
                exitIpUnpublished = true;
                return;
            }
            exitIpUnpublished = false;
            resetExitIp();
            Bus.emit(Events.EXIT_IP_SETTING_CHANGED, on);
        } catch {
            // Put back what is saved, unless the switch has been moved again since.
            if (mine === exitIpToggleEpoch) {
                toggle.checked = exitIpSaved;
                // An earlier save left reporting to this one: report what is saved.
                if (exitIpUnpublished) {
                    exitIpUnpublished = false;
                    resetExitIp();
                    Bus.emit(Events.EXIT_IP_SETTING_CHANGED, exitIpSaved);
                }
            }
            showNotification(t('saveFailed'), 'error');
        }
    };
    toggle.addEventListener('change', onChange);
    return () => {
        stopped = true;
        toggle.removeEventListener('change', onChange);
    };
}

/**
 * "Download Speed Test": off by default. Works as "Show IP address" does: the
 * switch is not clickable until the saved value is known, a failed save puts
 * the saved value back, and the pages follow the saved value, not the click.
 * @returns {() => void}
 */
export function initSpeedTestToggle() {
    const toggle = /** @type {HTMLInputElement | null} */ (document.getElementById('setting-speed-test-enabled'));
    if (!toggle) return () => {};
    const readAt = speedTestToggleEpoch;
    toggle.disabled = true;
    let stopped = false;
    void (async () => {
        let attempt = 0;
        while (!stopped && speedTestToggleEpoch === readAt) {
            if (attempt) await new Promise((r) => setTimeout(r, attempt < 3 ? 2000 : 10_000));
            if (stopped || speedTestToggleEpoch !== readAt) return;
            try {
                const s = await getSettingsCached();
                if (stopped) return;
                if (speedTestToggleEpoch === readAt) { // a reset or a move meanwhile is newer
                    const on = !!(/** @type {any} */ (s)?.speed_test_enabled);
                    speedTestSaved = on;
                    toggle.checked = on;
                    syncSpeedTestRow(on);
                    // The store may hold an older guess (localStorage): the saved value wins.
                    publishSpeedTest(on);
                }
                toggle.disabled = false;
                return;
            } catch { /* tried again below */ }
            attempt++;
        }
    })();
    const onChange = async () => {
        const on = toggle.checked;
        const mine = ++speedTestToggleEpoch;
        syncSpeedTestRow(on);
        try {
            await saveSettingsChecked({ speed_test_enabled: on });
            // Queued before the reset's write: the reset's "off" is what is stored and shown.
            if (speedTestResetEpoch > mine) return;
            speedTestSaved = on;
            if (!on) {
                // Off is durable: stop a running test and hide it now, even if
                // a newer "on" is still waiting to save. Its checkbox stays.
                speedTestUnpublished = false;
                publishSpeedTest(false);
                return;
            }
            // A newer move is on screen: its own save reports.
            if (mine !== speedTestToggleEpoch) {
                speedTestUnpublished = true;
                return;
            }
            speedTestUnpublished = false;
            publishSpeedTest(true);
        } catch {
            // Put back what is saved, unless the switch has been moved again since.
            if (mine === speedTestToggleEpoch) {
                toggle.checked = speedTestSaved;
                syncSpeedTestRow(speedTestSaved);
                if (speedTestUnpublished) {
                    speedTestUnpublished = false;
                    publishSpeedTest(speedTestSaved);
                }
            }
            showNotification(t('saveFailed'), 'error');
        }
    };
    toggle.addEventListener('change', onChange);
    return () => {
        stopped = true;
        toggle.removeEventListener('change', onChange);
    };
}
