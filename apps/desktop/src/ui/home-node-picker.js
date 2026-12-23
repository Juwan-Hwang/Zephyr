// @ts-check
/**
 * Minimal home: the node list that opens upward from the current-node bar.
 * One row per node of the main group; a click switches to it.
 */

import { SWITCH_BUSY, abortLatencyTests, isLatestSwitch, coreReplacements } from '../api.js';
import { getProxies, getProxiesMerged, switchProxyResult, closeAllConnections } from '../kernel-client.js';
import { noNetworkChangeSince } from './network-change.js';
import { homeNodePickerLogger } from '../utils/logger.js';
import { t } from '../i18n.js';
import { fetchProxyGroups, providerMembersPending } from './proxy-groups.js';
import { syncCoreConfig, renderProxies, notifySwitchFailed, resolveLeafNode } from './proxies.js';
import { appStore } from './state.js';
import { invalidateProxiesCache } from './cache.js';
import { readRunningProfile } from './running-profile.js';
import { saveProxySelection } from './proxy-memory.js';
import { resetObservedGroup } from './observed-group.js';
import { getDelayColorClass } from '../utils/format.js';
import { splitFlag } from './home-stats.js';
import { showNotification } from './notifications.js';
import { Bus, Events } from './events.js';

/**
 * The profile a node switch is filed under, read in the switch's turn and
 * again when its selection is saved: a failed read is no profile, and then
 * nothing is saved.
 * @returns {Promise<string>}
 */
async function profileForSwitch() {
    // Live: a cached read could still name the profile a switch replaced.
    return (await readRunningProfile()) ?? '';
}


/** @param {number} ms */
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** Bound a display read without treating its timeout as cancellation of a write.
 * @template T
 * @param {Promise<T>} reading @param {number} deadline
 * @returns {Promise<T | null>}
 */
async function readBeforeDeadline(reading, deadline) {
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    try {
        /** @type {Promise<null>} */
        const expired = new Promise((resolve) => {
            timer = setTimeout(() => resolve(null), Math.max(0, deadline - performance.now()));
        });
        return await Promise.race([reading, expired]);
    } finally { clearTimeout(timer); }
}

/**
 * @param {string} groupName
 * @returns {Promise<string | null>}
 */
const getCurrentNodeForGroup = async (groupName) => {
    const data = await getProxies();
    /** @type {any} */
    const d = data;
    return d?.proxies?.[groupName]?.now || null;
};

/**
 * @param {string} groupName
 * @param {string | null} expectedName
 * @param {() => boolean} canContinue
 * @param {number} [maxRetries]
 * @param {number} [intervalMs]
 * @returns {Promise<string | null>}
 */
const waitForCurrentNode = async (groupName, expectedName, canContinue, maxRetries = 10, intervalMs = 250) => {
    for (let i = 0; i < maxRetries; i++) {
        if (!canContinue()) return null;
        const current = await getCurrentNodeForGroup(groupName).catch((error) => {
            if (error?.name === 'ProxyConfigurationPending') return null;
            throw error;
        });
        if (!expectedName) return current;
        if (current === expectedName) return current;
        await sleep(intervalMs);
    }
    if (!canContinue()) return null;
    const finalCurrent = await getCurrentNodeForGroup(groupName);
    return finalCurrent;
};

/** @type {number} Session counter to prevent race conditions on rapid switches */
let _switchSessionCounter = 0;
/** Session of the newest switch the core accepted; drives which selection is saved. */
let _acceptedSession = 0;
/** Bumped when the outer group's selection changes so queued/in-flight nested switches drop. */
let _outerSelectionVersion = 0;
Bus.on(Events.PROXY_SELECTED, (/** @type {{ group?: string }} */ detail = {}) => {
    const mode = appStore.get('currentOutboundMode');
    const effectiveOuter = appStore.get('uiGroupName')
        || (mode === 'global' ? 'GLOBAL' : (appStore.get('uiPrimaryGroupName') || ''));
    if (!detail?.group || detail.group === effectiveOuter) {
        _outerSelectionVersion++;
    }
});
/** Tail of the serialized proxy-selection saves. */
let _selectionSave = Promise.resolve();
/** Last node name the pill showed outside a pending switch (rollback target). */
let _lastSettledName = '';
/** The "switching…" text as last written, in the language of that moment. */
let _pendingLabel = '';

/**
 * Whether the pill shows the pending "switching…" label, even when the
 * language changed since it was written.
 * @param {string | null | undefined} text
 */
function isPendingLabel(text) {
    return document.getElementById('current-node-name')?.dataset.homeSwitchPending === '1'
        && !!text && (text === t('switching') || text === _pendingLabel);
}
/** @param {Element} element @param {string|null} text */
function setSettledLabel(element, text) {
    element.removeAttribute('data-home-switch-pending');
    element.textContent = text;
}
/** Sessions whose switch request has not answered yet. */
const _pendingSessions = new Set();

/**
 * Whether an accepted switch may redraw the pill: it is the newest switch the core
 * accepted, and no newer click is still waiting for its answer.
 * @param {number} session
 */
function ownsDisplay(session) {
    if (_acceptedSession !== session) return false;
    for (const pending of _pendingSessions) if (pending > session) return false;
    return true;
}

/**
 * Whether the group a home picker click targeted is still active.
 * @param {string | null} selectedGroup
 * @param {string | undefined} modeAtClick
 * @param {string | null} primaryGroupAtClick
 * @param {string} targetGroup
 * @param {boolean} nested
 */
function isTargetGroupStillCurrent(selectedGroup, modeAtClick, primaryGroupAtClick, targetGroup, nested) {
    if (appStore.get('currentOutboundMode') !== modeAtClick) return false;
    if ((appStore.get('uiGroupName') || null) !== selectedGroup) return false;
    if (selectedGroup) return selectedGroup === targetGroup || nested;
    if (modeAtClick === 'global') return targetGroup === 'GLOBAL' || nested;
    return (appStore.get('uiPrimaryGroupName') || null) === primaryGroupAtClick
        && (!primaryGroupAtClick || primaryGroupAtClick === targetGroup || nested);
}

/**
 * Handle a node switch picked in the list, including UI updates and recovery.
 * @param {HTMLElement} trigger
 * @param {string} mainGroup
 * @param {string} name
 * @param {boolean} skipIfCurrent a row of the list: a click on the node in use does nothing
 * @param {string|null} [selectedGroup] selected group when the row was drawn
 * @param {string|undefined} [selectedMode] mode when the picker opened
 */
async function handlePickerSwitch(trigger, mainGroup, name, skipIfCurrent, selectedGroup = appStore.get('uiGroupName') || null, selectedMode = appStore.get('currentOutboundMode'), nested = false) {
    // A mode switch, TUN toggle or profile change may still carry the previous node over
    // when it finishes; a switch now would race it and could be undone.
    if (appStore.get('isNetworkUpdating')) {
        closePicker();
        showNotification(t('consoleSubUpdateBusy'), 'info');
        return;
    }
    const nameEl = trigger.querySelector('#current-node-name');
    const shownName = nameEl ? nameEl.textContent : '';
    // While an earlier switch is in flight the pill reads "switching…"; roll back to the
    // last real name instead of that transient label.
    const previousName = isPendingLabel(shownName) ? _lastSettledName : shownName;
    _lastSettledName = previousName;
    if (nameEl) {
        nameEl.setAttribute('data-home-switch-pending', '1');
        nameEl.textContent = t('switching');
        _pendingLabel = nameEl.textContent;
    }
    closePicker();

    // Use session counter to prevent race conditions on rapid switches
    // Increment BEFORE async operations to maintain click order
    const currentSession = ++_switchSessionCounter;
    _pendingSessions.add(currentSession);
    if (!nested) _outerSelectionVersion++;
    const outerVersionAtClick = _outerSelectionVersion;
    const outerStillValid = () => !nested || outerVersionAtClick === _outerSelectionVersion;
    // The core the switch was made on: one that replaced it meanwhile runs
    // its own selection and keeps its connections.
    const coreAtClick = coreReplacements();

    // The group the row came from: a render that changed the store's group
    // since the list loaded must not send this node to another group.
    const targetGroup = mainGroup || appStore.get('uiGroupName');
    const primaryGroupAtClick = appStore.get('uiPrimaryGroupName') || null;
    const modeAtClick = selectedMode;
    const networkUnchanged = noNetworkChangeSince();
    let success = false;
    let unchanged = false;
    let selectionUnchanged = false;
    /** @type {unknown} */
    let failure = null;
    /** The switch reached the core and went unanswered. */
    let maybeApplied = false;
    // The profile the click was made under, read in the switch's turn so a
    // later click cannot go out first: a profile switch while the request
    // runs must not file this node under the one that replaced it.
    let profileAtClick = '';
    /** @type {number | undefined} */
    let switchSeq;
    try {
        ({ ok: success, reason: failure, maybeApplied = false, prepared: profileAtClick = '', seq: switchSeq, unchanged = false, selectionUnchanged = false } = await switchProxyResult(targetGroup, name, {
            prepare: profileForSwitch,
            // The queue reads the actual selection; the displayed label can lag it.
            skipIfCurrent,
            beforeSend: abortLatencyTests,
            // A change that began meanwhile could carry its own node over
            // this switch, or take it to the core that replaces this one.
            canSend: () => networkUnchanged() && outerStillValid()
                && isTargetGroupStillCurrent(selectedGroup, modeAtClick, primaryGroupAtClick, targetGroup, nested),
        }));
    } catch (error) {
        failure = error;
        homeNodePickerLogger.error('Node switch failed:', error);
    }
    if (failure === SWITCH_BUSY) {
        _pendingSessions.delete(currentSession);
        if (_switchSessionCounter === currentSession && nameEl && isPendingLabel(nameEl.textContent)) {
            setSettledLabel(nameEl, previousName);
        }
        showNotification(t('consoleSubUpdateBusy'), 'info');
        // An earlier click the core took may have left its redraw to this
        // one (it no longer owned the display): the label follows the core.
        syncCoreConfig(() => _pendingSessions.size === 0).catch(() => {});
        return;
    }
    _pendingSessions.delete(currentSession);
    if (unchanged) {
        if (_switchSessionCounter === currentSession && nameEl && isPendingLabel(nameEl.textContent)) {
            setSettledLabel(nameEl, previousName);
        }
        syncCoreConfig(() => _pendingSessions.size === 0).catch(() => {});
        return;
    }
    if (success) {
        // Responses can land out of order: only a newer accepted switch supersedes this one.
        if (currentSession > _acceptedSession) _acceptedSession = currentSession;
        if (coreReplacements() !== coreAtClick) {
            invalidateProxiesCache();
            if (_switchSessionCounter === currentSession && nameEl && isPendingLabel(nameEl.textContent)) {
                setSettledLabel(nameEl, previousName);
            }
            syncCoreConfig(() => _pendingSessions.size === 0).catch(() => {});
            return;
        }
        await afterPickerSwitch(targetGroup, name, currentSession, profileAtClick, {
            switchSeq, coreAtClick, networkUnchanged, selectionUnchanged, nested, outerStillValid,
        });
        return;
    }
    // A GLOBAL selection is routed through the backend and reported as a
    // rejected request instead of a thrown error, so surface it here rather
    // than failing silently on a user-initiated switch.
    homeNodePickerLogger.warn('Node switch was not applied');
    // A newer switch owns the display now; restoring the pill, reporting this
    // one as failed or resyncing from it would describe the wrong selection.
    if (_switchSessionCounter !== currentSession) {
        const error = /** @type {any} */ (failure);
        if (maybeApplied || failure instanceof TypeError || (error?.name === 'ApiError' && error.status == null)) {
            // An unanswered older request may have landed after the newer
            // click's refresh. Read live state without replaying its notification.
            invalidateProxiesCache();
            syncCoreConfig(() => _pendingSessions.size === 0).catch(() => {});
        }
        return;
    }
    // Never leave the pill on "switching…": put the old name back, then resync.
    if (nameEl && isPendingLabel(nameEl.textContent)) setSettledLabel(nameEl, previousName);
    // The cards notifySwitchFailed may redraw read what the core runs.
    invalidateProxiesCache();
    // An unknown outcome is re-read by notifySwitchFailed itself.
    if (!notifySwitchFailed(failure, maybeApplied, () => _pendingSessions.size === 0)) syncCoreConfig(() => _pendingSessions.size === 0).catch(() => {});
}

/**
 * Bookkeeping after an accepted switch from the node list: drop stale caches, save the
 * selection, then let syncCoreConfig() redraw once the core reports the node.
 * @param {string} targetGroup
 * @param {string} name
 * @param {number} currentSession
 * @param {string} profileAtClick the profile the switch was clicked under
 * @param {{
 *   switchSeq?: number,
 *   coreAtClick?: number,
 *   networkUnchanged?: () => boolean,
 *   selectionUnchanged?: boolean,
 *   nested?: boolean,
 *   outerStillValid?: () => boolean,
 * }} [options]
 */
async function afterPickerSwitch(targetGroup, name, currentSession, profileAtClick, {
    switchSeq,
    coreAtClick = coreReplacements(),
    networkUnchanged = () => true,
    selectionUnchanged = false,
    nested = false,
    outerStillValid = () => true,
} = {}) {
    invalidateProxiesCache();
    // A later switch the core took (any group, any surface) already closed
    // the connections: closing them again would cut the ones opened on its
    // node. The display follows what the core runs instead.
    if (!networkUnchanged() || !outerStillValid() || !isLatestSwitch(targetGroup, switchSeq)) {
        const pill = document.getElementById('current-node-name');
        if (_switchSessionCounter === currentSession && pill && isPendingLabel(pill.textContent)) {
            setSettledLabel(pill, _lastSettledName);
        }
        syncCoreConfig(() => _pendingSessions.size === 0).catch(() => {});
        return;
    }
    // The observed exit node described the old selection; drop it so the pill
    // and home figures follow the new node (the watcher re-confirms it if active).
    resetObservedGroup();
    Bus.emit(Events.PROXY_SELECTED, { node: name, group: targetGroup });
    // The core already took the switch: a failed cleanup must not stop the rest.
    if (!selectionUnchanged) {
        try { await closeAllConnections(); } catch (e) { homeNodePickerLogger.warn('Failed to close connections after switch', e); }
    }
    // Replaced while the connections closed: the core running now has its
    // own selection, so nothing of this switch is recorded or waited for.
    if (coreReplacements() !== coreAtClick || !networkUnchanged() || !outerStillValid()) {
        invalidateProxiesCache();
        // Never left on "switching…": the label shows what the new core runs.
        const pill = document.getElementById('current-node-name');
        if (_switchSessionCounter === currentSession && pill && isPendingLabel(pill.textContent)) {
            setSettledLabel(pill, _lastSettledName);
        }
        syncCoreConfig(() => _pendingSessions.size === 0).catch(() => {});
        return;
    }

    // Save proxy selection for restore after core restart. Saves run one at a time and
    // only for the newest accepted switch, so an older selection can never be written last.
    _selectionSave = _selectionSave.then(async () => {
        // A later click that fails must not drop this save: the core still runs this
        // node. Only a newer switch the core also accepted makes it stale.
        if (_acceptedSession !== currentSession || !networkUnchanged() || !outerStillValid()) return;
        const profileName = await profileForSwitch();
        // A later switch from another surface (a node card) stands over this one too.
        if (profileName && profileName === profileAtClick && _acceptedSession === currentSession && networkUnchanged()
            && outerStillValid() && isLatestSwitch(targetGroup, switchSeq)) {
            await saveProxySelection(profileName, { node: name, group: targetGroup });
        }
    }).catch((e) => {
        homeNodePickerLogger.warn('Failed to save proxy selection', e);
    });
    await _selectionSave;

    // Wait for node switch to complete, then let syncCoreConfig() handle display
    // Run as non-blocking IIFE to prevent UI lag
    const acceptedPill = document.getElementById('current-node-name');
    const confirmationDeadline = performance.now() + 30_000;
    void (async () => {
        const stillAccepted = () => coreReplacements() === coreAtClick
            && networkUnchanged() && outerStillValid() && _acceptedSession === currentSession && isLatestSwitch(targetGroup, switchSeq);
        const samePill = () => Boolean(acceptedPill?.isConnected) && document.getElementById('current-node-name') === acceptedPill;
        const visible = () => !document.hidden && !acceptedPill?.closest('[data-page]')?.classList.contains('hidden');
        for (;;) {
            if (!samePill()) return;
            if (performance.now() >= confirmationDeadline && stillAccepted() && ownsDisplay(currentSession)) {
                const pill = /** @type {HTMLElement} */ (acceptedPill);
                delete pill.dataset.group;
                setSettledLabel(pill, '—');
                _lastSettledName = '';
                showNotification(t('unknown'), 'warning');
                return;
            }
            if (!stillAccepted()) {
                const pill = document.getElementById('current-node-name');
                if (_switchSessionCounter === currentSession && pill && isPendingLabel(pill.textContent)) setSettledLabel(pill, _lastSettledName);
                const canResync = () => _acceptedSession === currentSession
                    && _switchSessionCounter === currentSession && _pendingSessions.size === 0;
                if (canResync()) syncCoreConfig(canResync).catch(() => {});
                return;
            }
            if (!ownsDisplay(currentSession)) {
                // A newer click can still be rejected. Keep this accepted
                // worker available until that click has a definitive answer.
                await sleep(250);
                continue;
            }
            if (!visible()) {
                await sleep(1000);
                continue;
            }
            let observed = null;
            try {
                observed = await readBeforeDeadline(waitForCurrentNode(targetGroup, name, () => stillAccepted() && ownsDisplay(currentSession) && samePill() && visible() && performance.now() < confirmationDeadline), confirmationDeadline);
            } catch (error) {
                homeNodePickerLogger.debug('Node confirmation is not ready', error);
            }
            if (!stillAccepted() || !ownsDisplay(currentSession) || !samePill() || !visible() || performance.now() >= confirmationDeadline) continue;
            if (observed !== name) { await sleep(1000); continue; }
            const syncExpectation = nested ? { expectedLeaf: name } : { expectedNode: name };
            try { await readBeforeDeadline(syncCoreConfig(() => stillAccepted() && ownsDisplay(currentSession) && samePill() && visible() && performance.now() < confirmationDeadline, syncExpectation), confirmationDeadline); }
            catch (error) { homeNodePickerLogger.debug('Node display sync is not ready', error); }
            if (!stillAccepted() || !ownsDisplay(currentSession) || !samePill() || !visible() || performance.now() >= confirmationDeadline) continue;
            const shown = document.getElementById('current-node-name')?.textContent || '';
            const confirmedDisplay = nested
                ? acceptedPill?.dataset.leaf === name || acceptedPill?.dataset.group === name
                : acceptedPill?.dataset.group === name;
            if (shown && !isPendingLabel(shown) && confirmedDisplay) {
                _lastSettledName = shown;
                await renderVisibleProxyPage();
                return;
            }
            // Ordinary syncs leave this marker to its owner. Keep retrying
            // while this accepted choice owns the view, without showing the
            // old node as if the core had rejected the switch.
            await sleep(1000);
        }
    })().catch((error) => homeNodePickerLogger.warn('Node reconciliation failed', error));
}

async function renderVisibleProxyPage() {
    const page = document.querySelector('[data-page="proxies"]');
    if (page && !page.classList.contains('hidden')) await renderProxies();
}

/**
 * Switch the selected group to `name` from outside the list (the home
 * page's lower-latency nodes), with the same bookkeeping as a pick in it.
 * @param {string} name
 * @param {string} [fromGroup] the group the button was drawn for
 * @param {string} [outerGroup] the outer top group the button was drawn under
 */
export function switchNodeFromHome(name, fromGroup = '', outerGroup = '') {
    const trigger = document.getElementById('home-node-trigger');
    const mode = appStore.get('currentOutboundMode');
    const selected = appStore.get('uiGroupName') || null;
    const effectiveOuter = selected || (mode === 'global' ? 'GLOBAL' : (appStore.get('uiPrimaryGroupName') || null));
    const group = /** @type {string} */ (fromGroup || effectiveOuter || '');
    if (!trigger || !group || !name) return;
    // A node of a Selector nested under the effective outer group is only valid
    // when the button explicitly carries the matching outer group; a stale
    // top-level group from another mode/group without matching outerGroup must
    // still be rejected by canSend.
    const nested = !!fromGroup && !!outerGroup && outerGroup === effectiveOuter && fromGroup !== outerGroup;
    void handlePickerSwitch(trigger, group, name, true, selected, mode, nested);
}

const CHECK_PATH = 'M20 6 9 17l-5-5';

/** True from the moment an open starts (including while nodes load) until closePicker(). */
let isOpen = false;
/**
 * Bumped by every closePicker(). An open that awaited the node list under an
 * older generation was cancelled meanwhile and must not show the list.
 */
let openGeneration = 0;
/** @type {(() => void) | null} Removes the listeners that only live while the list is shown. */
let teardownOpenGuards = null;
/** @type {(() => void) | null} Installs those listeners; set by initHomeNodePicker. */
let installOpenGuards = null;

/**
 * Last measured latency of a node. A group (Auto, Fallback) shows the node it
 * ends up on, following nested groups the way the proxy cards do; its own
 * figure is only a fallback.
 * @param {string} name
 * @param {any} proxies
 * @returns {number | null}
 */
function latencyOf(name, proxies) {
    const proxy = proxies?.[name];
    const own = proxy?.history;
    const leaf = proxy?.now ? resolveLeafNode(name, proxies) : null;
    const leafHistory = leaf ? proxies?.[leaf]?.history : null;
    for (const history of [leafHistory, own]) {
        const delay = Array.isArray(history) ? history[history.length - 1]?.delay : null;
        if (typeof delay === 'number' && delay > 0 && delay < 999999) return delay;
    }
    return null;
}

/**
 * One row of the list: flag, name, latency and a check on the current node.
 * @param {string} name
 * @param {boolean} selected
 * @param {number | null} delay
 * @returns {HTMLElement}
 */
function createRow(name, selected, delay) {
    const row = document.createElement('div');
    row.className = 'dz-picker-node home-picker-node' + (selected ? ' active' : '');
    row.setAttribute('role', 'option');
    row.setAttribute('aria-selected', selected ? 'true' : 'false');
    row.tabIndex = -1;
    row.dataset.node = name;
    row.setAttribute('aria-label', delay === null ? name : `${name}, ${delay} ms`);

    const { flag, label } = splitFlag(name);
    const flagEl = document.createElement('span');
    flagEl.className = 'home-picker-flag' + (flag ? '' : ' is-empty');
    flagEl.setAttribute('aria-hidden', 'true');
    flagEl.textContent = flag;

    const nameEl = document.createElement('span');
    nameEl.className = 'dz-picker-node-name home-picker-name';
    nameEl.textContent = label;
    nameEl.title = name;

    row.append(flagEl, nameEl);
    if (delay !== null) {
        const ms = document.createElement('span');
        ms.className = `home-picker-ms ${getDelayColorClass(delay)}`;
        ms.textContent = `${delay} ms`;
        row.append(ms);
    }

    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.setAttribute('class', 'dz-picker-check');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('fill', 'none');
    svg.setAttribute('stroke', 'currentColor');
    svg.setAttribute('stroke-width', '2.5');
    svg.setAttribute('stroke-linecap', 'round');
    svg.setAttribute('stroke-linejoin', 'round');
    svg.setAttribute('aria-hidden', 'true');
    const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
    path.setAttribute('d', CHECK_PATH);
    svg.appendChild(path);
    row.append(svg);
    return row;
}

/**
 * Show the (already populated) list under the trigger.
 * @param {HTMLElement} trigger
 * @param {HTMLElement} popup
 */
function showPopup(trigger, popup) {
    sizePopup(trigger, popup);
    popup.classList.remove('dz-hidden');
    trigger.setAttribute('aria-expanded', 'true');
    installOpenGuards?.();
}

/** @param {HTMLElement} trigger @param {HTMLElement} popup */
function sizePopup(trigger, popup) {
    const scale = Number.parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--ui-scale')) || 1;
    const rect = trigger.getBoundingClientRect();
    const rtl = getComputedStyle(trigger).direction === 'rtl';
    const available = (rtl ? rect.right : window.innerWidth - rect.left) / scale - 8;
    popup.style.maxWidth = `${Math.max(0, available)}px`;
}

/**
 * Put the nodes in the list, fastest first.
 * @param {HTMLElement} trigger
 * @param {HTMLElement} list
 * @param {string} uiGroupName
 * @param {string[]} proxies
 * @param {any} data
 * @param {string} current
 * @param {string|null} selectedGroup selected before the node read started
 * @param {string|undefined} selectedMode
 */
function fillRows(trigger, list, uiGroupName, proxies, data, current, selectedGroup, selectedMode) {
    /** @type {any} */
    const map = /** @type {any} */ (data)?.proxies || {};
    // Ordered by the figure each row shows (a group's is its node's);
    // unmeasured rows keep their order after the measured ones.
    const delays = new Map(proxies.map((n) => [n, latencyOf(n, map)]));
    const order = new Map(proxies.map((n, i) => [n, i]));
    const rank = (/** @type {string} */ n) => delays.get(n) ?? Number.POSITIVE_INFINITY;
    proxies.sort((a, b) => (rank(a) - rank(b)) || ((order.get(a) ?? 0) - (order.get(b) ?? 0)));
    const fragment = document.createDocumentFragment();
    for (const name of proxies) {
        const selected = name === current;
        const row = createRow(name, selected, delays.get(name) ?? null);
        row.addEventListener('click', () => { void handlePickerSwitch(trigger, uiGroupName, name, true, selectedGroup, selectedMode); });
        fragment.appendChild(row);
    }
    list.replaceChildren(fragment);
}

/** @param {any} result */
async function mergePickerData(result) {
    if (!result?.data) return result;
    const data = await getProxiesMerged(result.data).catch(() => result.data);
    return { ...result, data };
}

/** @param {any} result */
function pickerProvidersLoading(result) {
    return result?.providerLoading === true || (result?.uiGroupUsesProviders === true
        && providerMembersPending(result.proxies || [], result.data?.proxies));
}

/** Reads of a group whose provider is still loading, and the wait between them. */
const LOADING_RETRIES = 5;
const LOADING_RETRY_MS = 1500;

/**
 * The list opened while the provider had no nodes yet: read the group again
 * until they arrive, then show them; after a few tries say there are none.
 * @param {HTMLElement} trigger
 * @param {HTMLElement} list
 * @param {HTMLElement} hint
 * @param {string | null} preferredGroupName
 * @param {() => boolean} cancelled the list was closed (or opened again)
 * @param {any} initial first successful read, retained if retries fail
 * @param {string|undefined} selectedMode
 */
async function refillWhileLoading(trigger, list, hint, preferredGroupName, cancelled, initial, selectedMode) {
    /** @param {any} result */
    const show = (result) => {
        const resolvedGroup = result.uiGroupName || result.mainGroup || '';
        if (preferredGroupName && resolvedGroup !== preferredGroupName) {
            closePicker();
            return;
        }
        const hadFocus = hint === document.activeElement;
        fillRows(trigger, list, result.uiGroupName || result.mainGroup || '', [...result.proxies], result.data, result.current, preferredGroupName, selectedMode);
        const sel = /** @type {HTMLElement | null} */ (list.querySelector('[aria-selected="true"]') || list.firstElementChild);
        sel?.scrollIntoView?.({ block: 'nearest' });
        if (hadFocus) sel?.focus({ preventScroll: true });
    };
    /** The last list read while the provider was still loading (DIRECT alone, say). @type {any} */
    let partial = initial?.proxies?.length ? initial : null;
    for (let i = 0; i < LOADING_RETRIES; i++) {
        await new Promise((r) => { setTimeout(r, LOADING_RETRY_MS); });
        if (cancelled() || !hint.isConnected) return;
        /** @type {any} */
        let result = null;
        try { result = await mergePickerData(await fetchProxyGroups({ preferredGroupName: preferredGroupName ?? undefined })); } catch { result = null; }
        if (cancelled() || !hint.isConnected) return;
        if (result && !pickerProvidersLoading(result) && !result.proxies?.length) {
            hint.textContent = t('noNodesYet');
            return;
        }
        if (result?.proxies?.length) {
            if (!pickerProvidersLoading(result)) {
                show(result);
                return;
            }
            partial = result;
        }
    }
    if (cancelled() || !hint.isConnected) return;
    // The provider never finished: what the group does have beats nothing.
    if (partial) show(partial);
    else hint.textContent = t('noNodesYet');
}

/**
 * Load the main group's nodes into the list and show it.
 * @param {HTMLElement} trigger
 * @param {HTMLElement} popup
 * @param {HTMLElement} list
 * @returns {Promise<boolean>} whether the list is now shown
 */
async function populateAndShow(trigger, popup, list) {
    if (isOpen) return false;
    isOpen = true;
    const generation = openGeneration;
    let preferredGroupName = appStore.get('uiGroupName') || null;
    const selectedMode = appStore.get('currentOutboundMode');
    /** Closed (Escape, page switch…) while the nodes were loading: stay closed. */
    const cancelled = () => {
        if (generation !== openGeneration || !isOpen) return true;
        if ((appStore.get('uiGroupName') || null) === preferredGroupName
            && appStore.get('currentOutboundMode') === selectedMode) return false;
        closePicker();
        return true;
    };

    // Escape, blur and navigation must cancel an open that is still loading.
    installOpenGuards?.();

    try {
        const result = await mergePickerData(await fetchProxyGroups({ preferredGroupName }));
        if (cancelled()) return false;
        if (trigger.closest('[data-page]')?.classList.contains('hidden')) {
            closePicker();
            return false;
        }
        if (!result) {
            // Nothing to show: release the open state so the next click can retry.
            isOpen = false;
            teardownOpenGuards?.();
            teardownOpenGuards = null;
            showNotification(t('failedToConnect'), 'error');
            return false;
        }

        const uiGroupName = result.uiGroupName || result.mainGroup || '';
        if (uiGroupName && uiGroupName !== preferredGroupName) {
            appStore.set('uiGroupName', uiGroupName);
            preferredGroupName = uiGroupName;
        }
        const { data, current } = result;
        /** @type {string[]} */
        const proxies = [...result.proxies];

        list.replaceChildren();
        // Provider still loading (the group may list DIRECT alone until it does).
        const providersLoading = pickerProvidersLoading(result);
        if (proxies.length === 0 || providersLoading) {
            // Provider still loading: a short hint instead of an empty list.
            const hint = document.createElement('div');
            hint.className = 'home-picker-hint';
            hint.textContent = t(providersLoading ? 'loadingNodes' : 'noNodesYet');
            // Focusable so a keyboard open has somewhere to land.
            hint.tabIndex = -1;
            hint.dataset.pickerHint = '';
            hint.setAttribute('role', 'status');
            list.appendChild(hint);
            showPopup(trigger, popup);
            if (providersLoading) void refillWhileLoading(trigger, list, hint, preferredGroupName, cancelled, result, selectedMode);
            return true;
        }

        fillRows(trigger, list, uiGroupName, proxies, data, current || '', preferredGroupName, selectedMode);
        showPopup(trigger, popup);
        /** @type {HTMLElement | null} */ (list.querySelector('[aria-selected="true"]'))?.scrollIntoView?.({ block: 'nearest' });
        return true;
    } catch (err) {
        homeNodePickerLogger.error('Failed to load nodes', err);
        if (!cancelled()) {
            closePicker();
            showNotification(t('failedToConnect'), 'error');
        }
        return false;
    }
}

/**
 * Close the list. Safe to call at any time and any number of times: it
 * invalidates an open that is still loading nodes and always puts the bar
 * back into the closed look.
 */
export function closePicker() {
    openGeneration++;
    const wasOpen = isOpen;
    isOpen = false;
    teardownOpenGuards?.();
    teardownOpenGuards = null;
    const popup = document.getElementById('home-node-picker');
    const trigger = document.getElementById('home-node-trigger');
    const shown = !!popup && !popup.classList.contains('dz-hidden');
    if (!wasOpen && !shown) return;
    // Don't leave keyboard focus on a row that is about to disappear.
    if (popup && trigger && popup.contains(document.activeElement)) {
        /** @type {HTMLElement} */ (trigger).focus({ preventScroll: true });
    }
    popup?.classList.add('dz-hidden');
    trigger?.setAttribute('aria-expanded', 'false');
}

/** @returns {boolean} */
export function isNodePickerOpen() {
    return isOpen;
}

export function initHomeNodePicker() {
    const trigger = document.getElementById('home-node-trigger');
    const popup = document.getElementById('home-node-picker');
    const list = document.getElementById('home-node-list');
    const container = document.getElementById('home-node-current');
    if (!trigger || !popup || !list || !container) return;

    // The static placeholder in index.html is English; localise it until the first node arrives.
    const nameEl = trigger.querySelector('#current-node-name');
    if (nameEl?.textContent === 'Loading...') nameEl.textContent = t('loading');

    list.setAttribute('role', 'listbox');
    list.setAttribute('aria-label', t('consoleNodePicker'));
    trigger.setAttribute('aria-controls', list.id);
    trigger.setAttribute('aria-expanded', 'false');

    const rows = () => /** @type {HTMLElement[]} */ (Array.from(list.querySelectorAll('[role="option"]')));
    let focusRequestedFor = -1;

    /** @param {HTMLElement | undefined} row */
    const focusRow = (row) => {
        if (!row) return;
        row.focus({ preventScroll: true });
        row.scrollIntoView?.({ block: 'nearest' });
    };

    installOpenGuards = () => {
        teardownOpenGuards?.();
        /** @param {MouseEvent} e */
        const onDocClick = (e) => {
            const target = /** @type {Node | null} */ (e.target);
            if (target && container.contains(target)) return;
            closePicker();
        };
        const onBlur = () => closePicker();
        const onVisibility = () => { if (document.visibilityState === 'hidden') closePicker(); };
        /** @param {KeyboardEvent} e */
        const onKeyDown = (e) => {
            if (e.key !== 'Escape') return;
            const hadFocus = container.contains(document.activeElement);
            closePicker();
            if (hadFocus) trigger.focus({ preventScroll: true });
        };
        // Close when navigation hides the home page.
        const page = container.closest('[data-page]');
        const observer = typeof MutationObserver === 'function' && page
            ? new MutationObserver(() => { if (page.classList.contains('hidden')) closePicker(); })
            : null;
        if (observer && page) observer.observe(page, { attributes: true, attributeFilter: ['class'] });

        // A reload (another profile) may bring a group of the same name:
        // the rows shown are not its nodes.
        const offReload = Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => { if (data?.reloaded || data?.restoreRuntime) closePicker(); });
        const offRestart = Bus.on(Events.CORE_RESTARTED, closePicker);
        const offDiagnostics = Bus.on(Events.DIAGNOSTICS_INVALIDATED, closePicker);
        const onResize = () => sizePopup(trigger, popup);
        document.addEventListener('click', onDocClick, true);
        document.addEventListener('keydown', onKeyDown, true);
        document.addEventListener('visibilitychange', onVisibility);
        window.addEventListener('blur', onBlur);
        window.addEventListener('resize', onResize);
        teardownOpenGuards = () => {
            offReload();
            offRestart();
            offDiagnostics();
            document.removeEventListener('click', onDocClick, true);
            document.removeEventListener('keydown', onKeyDown, true);
            document.removeEventListener('visibilitychange', onVisibility);
            window.removeEventListener('blur', onBlur);
            window.removeEventListener('resize', onResize);
            observer?.disconnect();
        };
    };

    trigger.addEventListener('click', (e) => {
        if (isOpen) {
            closePicker();
            return;
        }
        // No core running: there is no node list to show or switch.
        if (document.getElementById('app-main-container')?.classList.contains('core-down')) return;
        // detail === 0 means Enter/Space rather than a pointer click.
        const opening = openGeneration;
        focusRequestedFor = e.detail === 0 ? opening : -1;
        populateAndShow(trigger, popup, list).then((shown) => {
            if (!shown || !isOpen || opening !== openGeneration || focusRequestedFor !== opening || document.activeElement !== trigger) return;
            const current = /** @type {HTMLElement | undefined} */ (list.querySelector('[aria-selected="true"]') || rows()[0]);
            if (current) focusRow(current);
            else /** @type {HTMLElement | null} */ (list.querySelector('[data-picker-hint]'))?.focus({ preventScroll: true });
        }).catch((err) => homeNodePickerLogger.error('Failed to open the node list', err));
    });

    // Arrow keys from the bar open the list too, landing on the current node.
    trigger.addEventListener('keydown', (e) => {
        if (e.key !== 'ArrowUp' && e.key !== 'ArrowDown') return;
        e.preventDefault();
        if (!isOpen) {
            trigger.dispatchEvent(new MouseEvent('click', { bubbles: true, detail: 0 }));
            return;
        }
        // Opened with the pointer: focus stayed here, so step into the list.
        focusRequestedFor = openGeneration;
        if (popup.classList.contains('dz-hidden')) return;
        const current = /** @type {HTMLElement | undefined} */ (list.querySelector('[aria-selected="true"]') || rows()[0]);
        if (current) focusRow(current);
        else /** @type {HTMLElement | null} */ (list.querySelector('[data-picker-hint]'))?.focus({ preventScroll: true });
    });

    // Keyboard: arrows move through nodes, Enter/Space picks one, Tab leaves.
    list.addEventListener('keydown', (e) => {
        const items = rows();
        const active = /** @type {HTMLElement | null} */ (document.activeElement);
        const index = active ? items.indexOf(active) : -1;
        /** @type {HTMLElement | undefined} */
        let next;
        switch (e.key) {
            case 'ArrowDown': next = items[Math.min(items.length - 1, index + 1)]; break;
            case 'ArrowUp': next = items[Math.max(0, index - 1)]; break;
            case 'Home': next = items[0]; break;
            case 'End': next = items[items.length - 1]; break;
            case 'Enter':
            case ' ':
                if (active?.getAttribute('role') === 'option') {
                    e.preventDefault();
                    trigger.focus({ preventScroll: true });
                    active.click();
                }
                return;
            default: return;
        }
        e.preventDefault();
        focusRow(next);
    });

    // Focus leaving the bar and list entirely (Tab away) closes it.
    container.addEventListener('focusout', (e) => {
        if (!isOpen) return;
        const to = /** @type {Node | null} */ (e.relatedTarget);
        if (!to || container.contains(to)) return;
        closePicker();
    });
}
