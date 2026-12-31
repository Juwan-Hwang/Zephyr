// @ts-check
/**
 * Mode selector logic - switch between Rule/Global/Direct modes.
 * Extracted from ui.js for modularity.
 */

import {
    invoke,
    SPECIAL_PROXY_NAMES,
    proxySwitchMark,
    proxySwitchedSince,
    settleProxySwitches,
    coreReplacements,
    bundledWriteRun,
    ownsWriteRun,
} from '../api.js';
import { fetchProxyGroups } from './proxy-groups.js';
import { showNotification } from './notifications.js';
import { translations, currentLang } from '../i18n.js';
import { invalidateSettingsCache, invalidateProxiesCache, invalidateConfigCacheOnly } from './cache.js';
import { Bus, Events } from './events.js';
import { modesLogger } from '../utils/logger.js';
import { toError } from '../types/guards.js';
import { appStore } from './state.js';
import { COMMANDS } from '@zephyr/shared';
import { readRunningProfile } from './running-profile.js';
import { knownSelectionRevision, knownSelectionChangedSince, knownSelection } from './known-selection.js';

export function initModeSelector() {
    const buttons = document.querySelectorAll('[data-mode]');
    buttons.forEach((btn) => {
        /** @type {HTMLElement} */ (btn).onclick = () => {
            const mode = /** @type {string} */ (btn.getAttribute('data-mode'));
            applyMode(mode).catch((err) => {
                showNotification(toError(err).toString(), 'error');
            });
        };
    });
}

/**
 * Switch the core to `mode` and bring every surface along (mode buttons, proxies page,
 * tray via MODE_CHANGED). Shared by the mode buttons and the global shortcut so both
 * paths behave identically. The backend confirms any carried selection before
 * enabling the requested mode. Stale actions leave the newer choice alone.
 * @param {string} mode
 * @returns {Promise<false | 'ok'>}
 */
export async function applyMode(mode) {
    if (appStore.get('isNetworkUpdating')) return false;
    const run = bundledWriteRun();
    if (!run) return false;
    const coreBefore = coreReplacements();
    const currentRun = () => coreReplacements() === coreBefore && ownsWriteRun(run);
    const container = document.getElementById('mode-selector-container');
    /** @type {Record<string, string>} */
    const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[currentLang] || /** @type {any} */ (translations).en);
    appStore.set('isNetworkUpdating', true);
    if (container) container.classList.add('opacity-50', 'cursor-not-allowed');

    try {
        // A choice recorded from here on (the user picking a node while the
        // node is read, the mode switches or the groups load) is newer than
        // the carried node and stays.
        const revisionBefore = knownSelectionRevision();
        // Likewise a node switch sent from here on, or one still on its way.
        const switchMark = proxySwitchMark();
        // The group the node is read from: the carry targets it, and one the
        // user opens from here on stays open.
        const groupBefore = appStore.get('uiGroupName');
        // The profile the node belongs to, read before the node: the carry
        // does nothing once another one runs (a resume restart that loaded
        // a fallback profile, say). null: unreadable, nothing is carried.
        const profileBefore = await readRunningProfile();
        if (!currentRun()) return false;
        const preferredGroupName = groupBefore || null;
        const before = mode === 'direct' ? null : await fetchProxyGroups({ preferredGroupName });
        if (!currentRun()) return false;
        if (!before && mode !== 'direct') throw new Error(t.modeSwitchFailed);
        const current = before?.current;
        if (mode === 'rule' && before?.uiGroupName === 'GLOBAL' && !current) throw new Error(t.notifSwitchFailed);
        const node = current && !SPECIAL_PROXY_NAMES.has(current.toUpperCase()) ? current : null;
        const globalTarget = mode === 'global' ? node : null;
        let ruleCarry = null;
        if (mode === 'rule' && before?.uiGroupName === 'GLOBAL' && node) {
            // Resolve the rule selector against the same controller sample.
            // No mode change or second HTTP read is needed to see the group.
            const rule = await fetchProxyGroups({
                preferredGroupName, existingData: before.data, existingConfig: { mode: 'rule' },
            });
            if (!currentRun()) return false;
            if (!rule) throw new Error(t.notifSwitchFailed);
            const group = rule.uiGroupName || rule.mainGroup;
            // A profile with no ordinary selector has nothing to inherit.
            if (group && group !== 'GLOBAL') {
                if (!rule.current) throw new Error(t.notifSwitchFailed);
                ruleCarry = { group, previous: rule.current, target: node };
            }
        }
        const newerSelection = () => proxySwitchedSince(switchMark, 0, { landedOnly: true })
            || Boolean(profileBefore && node && newerChoiceSince(revisionBefore, profileBefore, node));
        if (globalTarget || ruleCarry) {
            if (profileBefore === null) throw new Error(t.notifSwitchFailed);
            if (!await settleProxySwitches(3000) || !currentRun()
                || await readRunningProfile() !== profileBefore || newerSelection()) return false;
        }

        // Routed through the backend so the user-mode generation bump
        // happens under the restore lock; otherwise an in-flight
        // fallback restore could overwrite the user's choice. The
        // backend persists the accepted mode to settings.json itself.
        if (!currentRun()) return false;
        try {
            await invoke(COMMANDS.SWITCH_MODE, { mode, run, globalTarget, ...(ruleCarry && { ruleCarry }) });
        } catch (err) {
            if (!currentRun()) return false;
            // The backend can apply the mode to the core and still fail
            // (e.g. the settings write failed after the core PUT), so
            // reconcile the buttons with the live core instead of leaving
            // the previous mode highlighted. Awaited while the switch guard
            // is still held, so a later switch cannot be overwritten by
            // this older snapshot. A read of the groups begun before the
            // switch may describe the old mode: it is dropped, and so is the
            // cached /configs the redraw would take the old mode from.
            invalidateProxiesCache();
            invalidateConfigCacheOnly();
            try {
                const m = await import('./proxies.js');
                await m.syncCoreConfig();
                // The node list follows the mode the core now runs (a
                // background read only repaints figures, not another mode's groups).
                void m.refreshProxies();
            } catch (e) {
                modesLogger.warn('Failed to reconcile mode after switch failure', e);
            }
            throw err;
        }
        // Publish the new mode before any further await, so a
        // syncCoreConfig() already in flight sees the switch and does
        // not roll the UI and tray back to the old mode.
        if (!currentRun()) return false;
        appStore.set('currentOutboundMode', mode);
        // The backend writes settings.json, so drop the cached snapshot:
        // other readers take the mode from `getSettingsCached()`.
        invalidateSettingsCache();
        invalidateProxiesCache();
        // The node list picks its groups by the mode in the cached /configs.
        invalidateConfigCacheOnly();
        updateModeUI(mode);

        // The mode command has already verified the selection. A second PUT
        // here could replace a newer choice made while awaiting its reply.
        const group = mode === 'global' ? 'GLOBAL' : ruleCarry?.group;
        if (group && appStore.get('uiGroupName') === groupBefore) appStore.set('uiGroupName', group);
        if (group && node && node !== group && profileBefore && !newerSelection()) {
            const { saveProxySelection } = await import('./proxy-memory.js');
            if (currentRun() && await readRunningProfile() === profileBefore && currentRun() && !newerSelection()) {
                await saveProxySelection(profileBefore, { group, node });
            }
        }
        if (!currentRun()) return false;
        import('./proxies.js').then(m => m.refreshProxies()).catch(() => {});
        // Reactive: subscribe() in initReactiveBindings() handles tray menu update
        Bus.emit(Events.MODE_CHANGED, mode);
        return 'ok';
    } finally {
        appStore.set('isNetworkUpdating', false);
        if (container) container.classList.remove('opacity-50', 'cursor-not-allowed');
    }
}

/**
 * Whether a choice other than `node` was recorded for `profile` since
 * `revisionBefore`. A late record of `node` itself (a card switch to it that
 * landed before the mode change and saved during it) is no newer choice:
 * that node is still the one to carry.
 * @param {number} revisionBefore
 * @param {string} profile
 * @param {string} node
 * @returns {boolean}
 */
function newerChoiceSince(revisionBefore, profile, node) {
    if (!knownSelectionChangedSince(revisionBefore, profile)) return false;
    return knownSelection(profile)?.node !== node;
}

/** Outbound modes in selector order. */
const MODES = ['rule', 'global', 'direct'];

/**
 * Reflect `mode` on the home mode selector (slider, highlight, aria-pressed).
 * @param {string} mode
 */
export function updateModeUI(mode) {
    const target = String(mode ?? '').toLowerCase();
    const idx = MODES.indexOf(target);
    if (idx === -1) return;

    const slider = document.getElementById('mode-slider');
    if (slider) slider.style.transform = `translateX(calc(var(--rtl-sign, 1) * ${idx * 100}%))`;

    // Only the home mode selector: other [data-mode] elements (connection rows,
    // the console's own selector) must not pick up these classes.
    document.querySelectorAll('#mode-selector-container button[data-mode]').forEach((b) => {
        const active = b.getAttribute('data-mode') === target;
        b.classList.toggle('text-[var(--text-primary)]', active);
        b.classList.toggle('text-[var(--text-secondary)]', !active);
        b.setAttribute('aria-pressed', String(active));
    });
}
