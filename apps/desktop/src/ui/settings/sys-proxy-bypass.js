// @ts-check
/**
 * Settings row "Ignored Hosts & Domains" and its dialog (#1477): edits the
 * system proxy bypass list, saves it to settings.json and, when Zephyr's
 * system proxy is on, applies it right away.
 *
 * @module ui/settings/sys-proxy-bypass
 */

import { t } from '../../i18n.js';
import { settingsLogger } from '../../utils/logger.js';
import { createFocusTrap } from '../../utils/focus-trap.js';
import { showNotification } from '../notifications.js';
import { Bus, Events } from '../events.js';
import { loadBypassSettings, parseBypassEntries, saveBypassSettings } from '../sysproxy-bypass.js';
import { reapplySysProxyBypass } from '../sysproxy.js';

/**
 * Wire the row and its dialog. Safe to call when the elements are missing.
 * @returns {{ refresh: () => Promise<void>, destroy: () => void }}
 */
export function initSysProxyBypassSetting() {
    const openBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('bypass-config-btn'));
    const display = document.getElementById('current-bypass-display');
    const modal = document.getElementById('bypass-config-modal');
    const input = /** @type {HTMLTextAreaElement|null} */ (document.getElementById('bypass-custom-input'));
    const localToggle = /** @type {HTMLInputElement|null} */ (document.getElementById('bypass-local-toggle'));
    const cancelBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('bypass-config-cancel'));
    const saveBtn = /** @type {HTMLButtonElement|null} */ (document.getElementById('bypass-config-save'));

    /** Entries shown on the row; null until the first read. @type {number|null} */
    let count = null;
    /** Monotonic counters preventing stale reads/saves from clobbering newer UI state. */
    let refreshSeq = 0;
    let openSeq = 0;
    let dialogSession = 0;
    let destroyed = false;
    /** @type {ReturnType<typeof createFocusTrap> | null} */
    let trap = null;
    /** Settles when the latest save write settles; open() waits before reading. @type {Promise<void>} */
    let pendingSave = Promise.resolve();

    const renderCount = () => {
        if (display) display.textContent = count === null ? '' : t('sysProxyBypassCount', count);
    };

    const refresh = async () => {
        if (destroyed) return;
        const seq = ++refreshSeq;
        try {
            const nextCount = (await loadBypassSettings()).custom.length;
            if (destroyed || seq !== refreshSeq) return;
            count = nextCount;
        } catch (err) {
            if (destroyed || seq !== refreshSeq) return;
            settingsLogger.warn('Failed to read the system proxy bypass list', err);
        }
        renderCount();
    };

    const close = () => {
        if (!modal) return;
        dialogSession++;
        openSeq++;
        trap?.deactivate();
        modal.classList.add('hidden');
        modal.classList.remove('flex');
    };

    const open = async () => {
        if (!modal || destroyed) return;
        const seq = ++openSeq;
        let prefs;
        try {
            await pendingSave;
            if (destroyed || seq !== openSeq) return;
            prefs = await loadBypassSettings();
        } catch (err) {
            if (destroyed || seq !== openSeq) return;
            // Not opened on a failed read: saving blank fields would erase the list.
            settingsLogger.warn('Failed to read the system proxy bypass list', err);
            showNotification(t('failedSaveSettings'), 'error');
            return;
        }
        if (destroyed || seq !== openSeq) return;
        dialogSession++;
        if (input) input.value = prefs.custom.join('\n');
        if (localToggle) localToggle.checked = prefs.includeLocal;
        modal.classList.remove('hidden');
        modal.classList.add('flex');
        trap?.destroy();
        trap = createFocusTrap(modal, { onEscape: close });
        trap.activate();
        input?.focus();
    };

    const save = async () => {
        if (destroyed || !saveBtn || saveBtn.disabled) return;
        const sessionAtSave = dialogSession;
        saveBtn.disabled = true;
        saveBtn.setAttribute('aria-busy', 'true');
        if (input) input.disabled = true;
        if (localToggle) localToggle.disabled = true;
        try {
            let saved;
            try {
                const write = saveBypassSettings({
                    custom: parseBypassEntries(input?.value ?? ''),
                    includeLocal: localToggle?.checked ?? true,
                });
                pendingSave = write.then(() => {}, () => {});
                saved = await write;
            } catch (err) {
                settingsLogger.error('Failed to save the system proxy bypass list', err);
                showNotification(`${t('failedSaveSettings')}: ${err}`, 'error');
                return;
            }
            if (!destroyed) {
                // Invalidate any earlier in-flight refresh() so it cannot overwrite the new count.
                refreshSeq++;
                count = saved.custom.length;
                renderCount();
                if (dialogSession === sessionAtSave) close();
            }
            try {
                await reapplySysProxyBypass();
            } catch (err) {
                settingsLogger.error('Failed to apply the system proxy bypass list', err);
                showNotification(`${t('sysProxyBypassApplyFailed')}: ${err}`, 'error');
            }
        } finally {
            saveBtn.disabled = false;
            saveBtn.removeAttribute('aria-busy');
            if (input) input.disabled = false;
            if (localToggle) localToggle.disabled = false;
        }
    };

    /** @param {MouseEvent} e */
    const onBackdrop = (e) => {
        if (e.target === modal) close();
    };
    const onOpen = () => { void open(); };
    const onSave = () => { void save(); };

    openBtn?.addEventListener('click', onOpen);
    cancelBtn?.addEventListener('click', close);
    saveBtn?.addEventListener('click', onSave);
    modal?.addEventListener('click', onBackdrop);
    const offLang = Bus.on(Events.LANGUAGE_CHANGED, renderCount);

    void refresh();

    return {
        refresh,
        destroy: () => {
            destroyed = true;
            refreshSeq++;
            close();
            openBtn?.removeEventListener('click', onOpen);
            cancelBtn?.removeEventListener('click', close);
            saveBtn?.removeEventListener('click', onSave);
            modal?.removeEventListener('click', onBackdrop);
            if (typeof offLang === 'function') offLang();
            trap?.destroy();
            trap = null;
        },
    };
}
