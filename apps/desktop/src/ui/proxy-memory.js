// @ts-check
/**
 * Proxy memory v2 - persist and restore proxy selection per profile.
 * Stores profile + group + node triplet for accurate restoration.
 *
 * @module ui/proxy-memory
 */

import { invoke, proxySwitchMark, proxySwitchedSince, coreReplacements } from '../api.js';
import { getConfig, switchProxyResult } from '../kernel-client.js';
import { COMMANDS } from '@zephyr/shared';
import { fetchProxyGroups, isWritableGroupType } from './proxy-groups.js';
import { invalidateSettingsCache } from './cache.js';
import { proxyMemoryLogger } from '../utils/logger.js';
import { appStore } from './state.js';
import { noteKnownSelection, knownSelection, knownSelectionRevision, knownSelectionChangedSince } from './known-selection.js';

/** Maximum retries for waiting mihomo to be ready. */
const MAX_READY_RETRIES = 50;
/** Delay between retries in ms. */
const READY_RETRY_DELAY = 100;

// ── Provider-loading wait constants ─────────────────────────────────────
//
// When a config uses proxy-providers (e.g., substore subscriptions),
// mihomo's /proxies API is immediately available after start, but the
// actual proxy nodes are downloaded asynchronously via separate HTTP
// requests.  Groups with `include-all: true` have empty `all[]` arrays
// until the downloads complete.
//
// restoreProxySelection() must wait for these downloads before attempting
// node restoration — otherwise the saved node cannot be found in any
// group's `all[]` and restoration silently fails.

/** Maximum retries for waiting proxy-providers (≈30 s at 1.5 s interval). */
const PROVIDER_WAIT_MAX = 20;
/** Delay between provider-loading retries in ms. */
const PROVIDER_WAIT_DELAY = 1500;
/**
 * Extra retries after providerLoading clears, for staggered provider
 * downloads where some providers finish after others (≈4.5 s at 1.5 s).
 */
const PROVIDER_STAGGER_RETRIES = 3;

/** Selection writes reach the backend one at a time, in call order. */
let selectionWriteTail = Promise.resolve();

/**
 * Save current proxy selection for a profile (v2: group + node).
 * Uses atomic backend command to avoid Read-Modify-Write race conditions.
 * Invalidates settings cache to ensure subsequent reads get fresh data.
 * @param {string} profileName - Profile filename (e.g., "my-sub.yaml")
 * @param {{ node?: string, group?: string|null }} [selection]
 */
export async function saveProxySelection(profileName, { node, group } = {}) {
    // Known even if the write below fails, so a later profile switch can retry it.
    noteKnownSelection(profileName, { group, node });
    // Two writes in flight at once commit in whichever order they take the
    // settings lock: chained, an older save cannot land after a newer one
    // and name the node the user left.
    const write = selectionWriteTail.then(async () => {
        try {
            await invoke(COMMANDS.UPDATE_PROXY_SELECTION, {
                profileName,
                nodeName: node,
                groupName: group || null,
            });
            // Invalidate cache so subsequent restoreProxySelection reads fresh data
            invalidateSettingsCache();
        } catch (e) {
            proxyMemoryLogger.warn('Failed to save proxy selection:', e);
        }
    });
    selectionWriteTail = write;
    await write;
}

/**
 * Save primary group preference for a profile.
 * @param {string} profileName
 * @param {string} groupName
 */
export async function savePrimaryGroupPreference(profileName, groupName) {
    try {
        await invoke(COMMANDS.UPDATE_PRIMARY_GROUP_PREFERENCE, {
            profileName,
            groupName,
        });
        invalidateSettingsCache();
    } catch (e) {
        proxyMemoryLogger.warn('Failed to save primary group preference:', e);
    }
}

/**
 * Get the primary group preference for a profile.
 * @param {string} profileName
 * @returns {Promise<string|null>}
 */
export async function getPrimaryGroupPreference(profileName) {
    try {
        const settings = await invoke(COMMANDS.GET_SETTINGS);
        return settings.primary_group_preference?.[profileName] || null;
    } catch {
        return null;
    }
}

/**
 * Parse a stored proxy selection value.
 * Handles migration from legacy format (plain string) to v2 ({group, node}).
 * @param {string|undefined|null} raw
 * @returns {{ group: string|null, node: string|null }}
 */
function parseSelection(raw) {
    if (!raw) return { group: null, node: null };
    // v2: JSON { group, node }
    if (raw.startsWith('{')) {
        try {
            const parsed = JSON.parse(raw);
            if (parsed && typeof parsed === 'object' && 'node' in parsed) {
                return { group: parsed.group || null, node: parsed.node || null };
            }
        } catch {
            // Malformed JSON, fall through to legacy treatment
        }
    }
    // Legacy: plain node name string
    return { group: null, node: raw };
}

/**
 * Wait for mihomo to be ready by polling proxy groups.
 * Considers the API ready if proxy groups are returned (even with empty proxy list,
 * e.g., in DIRECT mode where no proxy candidates exist).
 * @returns {Promise<boolean>} Whether mihomo is ready
 */
export async function waitForMihomoReady() {
    for (let i = 0; i < MAX_READY_RETRIES; i++) {
        try {
            const result = await fetchProxyGroups();
            // API is ready if we get a valid response — regardless of whether
            // writable groups exist (some profiles only have non-writable groups).
            // The key signal is that /proxies responded successfully.
            if (result) {
                return true;
            }
        } catch {
            // Ignore errors, keep retrying
        }
        await new Promise((r) => setTimeout(r, READY_RETRY_DELAY));
    }
    return false;
}

/**
 * Poll `fetchProxyGroups` once, swallowing transient API errors.
 * Returns the result, or `null` if the call threw.
 * @param {string|undefined} groupName
 * @returns {Promise<any>}
 */
async function pollFetchProxyGroups(groupName) {
    try {
        return await fetchProxyGroups({ preferredGroupName: groupName });
    } catch {
        // Transient API errors (e.g., mihomo briefly unreachable) should
        // not abort the wait — caller keeps polling until budget is exhausted.
        return null;
    }
}

/**
 * Wait for proxy-providers to finish downloading nodes.
 *
 * Two-phase poller with **separate budgets** so that the stagger phase
 * always runs in full, regardless of when `providerLoading` clears:
 *
 * - Phase 1 (up to `PROVIDER_WAIT_MAX` polls): wait while
 *   `providerLoading` is true; break as soon as it becomes false.
 * - Phase 2 (exactly `PROVIDER_STAGGER_RETRIES` polls): additional
 *   delayed polls to catch out-of-order provider downloads.
 *
 * If `savedNode` is provided, returns early as soon as the node appears
 * in any writable group (checked on every poll in both phases).
 *
 * @param {string|null} preferredGroupName - Group to target for resolution
 * @param {string} [savedNode] - If provided, returns early when this node appears
 * @returns {Promise<any>} The final `fetchProxyGroups` result, or the
 *   last non-null result on timeout/failure (may still have `providerLoading: true`)
 */
async function waitForProvidersLoaded(preferredGroupName, savedNode) {
    let lastResult = null;
    // fetchProxyGroups expects `preferredGroupName: string | undefined`, not `null`
    const groupName = preferredGroupName || undefined;

    // ── Phase 1: wait for providerLoading to become false ────────────
    for (let i = 0; i < PROVIDER_WAIT_MAX; i++) {
        const result = await pollFetchProxyGroups(groupName);
        if (!result) {
            await new Promise((r) => setTimeout(r, PROVIDER_WAIT_DELAY));
            continue;
        }
        lastResult = result;

        // Check for early return on every poll.  `providerLoading` only
        // reflects the resolved UI group's `all[]`; the saved node may
        // already exist in a different writable group.
        if (savedNode && nodeInWritableGroup(result, savedNode)) {
            return result;
        }

        if (!result.providerLoading) {
            break; // Phase 1 done — proceed to stagger phase
        }

        await new Promise((r) => setTimeout(r, PROVIDER_WAIT_DELAY));
    }

    // ── Phase 2: guaranteed stagger polls ───────────────────────────
    // Each iteration sleeps first, then polls — producing exactly
    // PROVIDER_STAGGER_RETRIES delayed polls (~4.5 s at 1.5 s each).
    for (let i = 0; i < PROVIDER_STAGGER_RETRIES; i++) {
        await new Promise((r) => setTimeout(r, PROVIDER_WAIT_DELAY));
        const result = await pollFetchProxyGroups(groupName);
        if (!result) continue;
        lastResult = result;

        if (savedNode && nodeInWritableGroup(result, savedNode)) {
            return result;
        }
    }

    return lastResult;
}

/**
 * Find the first writable (selector) group that contains `node`.
 * @param {Record<string, any>|undefined|null} proxyMap - `/proxies` response map
 * @param {string} node - Node name to find
 * @param {string|null} [skip] - Group to leave out (already tried)
 * @returns {string|null} Group name, or null if not found
 */
function findWritableGroupWithNode(proxyMap, node, skip = null) {
    return findWritableGroupsWithNode(proxyMap, node, skip)[0] ?? null;
}

/**
 * Every visible writable group that lists the node, in the order the core
 * lists them (/proxies does not keep config order), with the built-in
 * GLOBAL group last: it lists every node but only routes traffic in global
 * mode, so in rule mode switching it would restore nothing and point the
 * UI at a group no rule uses. It stays as the last resort, for global mode
 * (switchToSaved drops it in any other mode).
 * @param {Record<string, any>|null|undefined} proxyMap
 * @param {string} node
 * @param {string|null} [skip]
 * @returns {string[]}
 */
function findWritableGroupsWithNode(proxyMap, node, skip = null) {
    if (!proxyMap) return [];
    const found = Object.keys(proxyMap).filter((groupName) => {
        if (groupName === skip) return false;
        const group = proxyMap[groupName];
        return isWritableGroupType(group?.type) && !group.hidden
            && Array.isArray(group.all) && group.all.includes(node);
    });
    return [...found.filter((g) => g !== 'GLOBAL'), ...found.filter((g) => g === 'GLOBAL')];
}

/**
 * Check if a node exists in any writable (selector) group of the result.
 * @param {any} result - `fetchProxyGroups` result
 * @param {string} node - Node name to find
 * @returns {boolean}
 */
function nodeInWritableGroup(result, node) {
    // Check the resolved UI group's candidates first (fast path)
    if (result.proxies?.includes(node)) return true;
    // Check all writable groups (node may be in a different selector)
    return findWritableGroupWithNode(
        /** @type {any} */ (result.data)?.proxies, node,
    ) !== null;
}

/**
 * Restore proxy selection for a profile after core restart.
 * Uses polling to wait for mihomo to be ready instead of hardcoded delay.
 * Reads directly from backend (bypasses cache) to ensure fresh data.
 * @param {string} profileName - Profile filename
 * @returns {Promise<boolean>} Whether restoration succeeded
 */
export async function restoreProxySelection(profileName) {
    return (await restoreProxySelectionResult(profileName)) === 'restored';
}

/**
 * Like restoreProxySelection, but tells "nothing to restore" (no saved node,
 * or the saved node is no longer in the profile) apart from a restore that
 * failed (core not ready, providers never loaded, the switch was refused).
 * @param {string} profileName - Profile filename
 * @returns {Promise<'restored' | 'nothing' | 'failed'>}
 */
export async function restoreProxySelectionResult(profileName) {
    // A choice recorded for this profile from here on (the user picking a
    // node while the settings, the core or the groups are read, or while the
    // switch runs) is newer than the restored one and stays known.
    const revisionBefore = knownSelectionRevision();
    // So is a node switch sent from here on, or one still waiting for the
    // core: it records its node only once the core answers, and the switches
    // of a group go out in order, so a restore switch sent after it would
    // land last and replace it.
    const switchMark = proxySwitchMark();
    // The core this restore is for: the waits below can take many seconds,
    // and a core started meanwhile (another profile, say) is not switched
    // to this profile's node, nor is that node recorded for this profile.
    const coreBefore = coreReplacements();
    // The group open now: one the user opens from here on (while the
    // settings, the core or the groups are read) stays open.
    const groupBefore = appStore.get('uiGroupName');
    try {
        // Read directly from backend to avoid stale cache
        const settings = await invoke(COMMANDS.GET_SETTINGS);
        const raw = settings.last_proxy_selection?.[profileName];
        // Every choice saved in this session is recorded first, so a recorded
        // one is at least as new as the saved one; it is also the one to
        // restore when writing it to the settings failed.
        const known = knownSelection(profileName);
        const saved = known ? { group: known.group, node: known.node } : parseSelection(raw);

        // Always wait for mihomo to be ready, even if no saved node exists.
        // Callers removed their hardcoded delays and rely on this function
        // to ensure the core is ready before proceeding.
        const ready = await waitForMihomoReady();
        if (!ready) {
            proxyMemoryLogger.warn('Mihomo not ready after retries');
            return 'failed';
        }

        if (!saved.node) return 'nothing';

        // Defensive: if saved.node === saved.group, the node was saved
        // incorrectly by a previous version of switchToConfig (which fetched
        // from the effective group instead of the preferred group, causing the
        // group name to be saved as the node).  Clear the stale entry and
        // skip restoration.  This check is precise: a valid group-as-node
        // selection always has different group and node names (e.g.,
        // group="兜底分流", node="手动切换"), so legitimate restorations
        // are never blocked.
        if (saved.node === saved.group) {
            proxyMemoryLogger.warn(
                `[restoreProxySelection] saved.node "${saved.node}" equals saved.group — stale data from previous bug, clearing and skipping restoration`,
            );
            // Clear the stale entry to prevent repeated warnings on every run.
            // Use empty strings because the Rust backend's update_proxy_selection
            // requires node_name as String (not Option<String>).
            // parseSelection() treats "" as null via the `|| null` check.
            // A choice made since the settings were read replaced the
            // stale entry already: clearing now would erase it.
            // So would a node switch sent since: it records its choice once
            // the core answers, and a clear landing after that erases it.
            if (knownSelectionChangedSince(revisionBefore, profileName)
                || proxySwitchedSince(switchMark)) return 'nothing';
            try {
                await saveProxySelection(profileName, { node: '', group: '' });
            } catch { /* ignore cleanup errors */ }
            return 'nothing';
        }

        // Resolve preferred group: primary preference > saved group > current UI group
        const primaryGroup = settings.primary_group_preference?.[profileName] || null;
        const preferredGroupName = primaryGroup || saved.group || appStore.get('uiGroupName') || null;

        const proxyGroupsResult = await loadGroupsForRestore(preferredGroupName, saved.node);
        if (!proxyGroupsResult) return 'failed';
        // Checked before each switch: a node the user picked meanwhile is
        // newer than the saved one and is not switched away from.
        const { outcome, group } = await switchToSaved(
            proxyGroupsResult,
            saved.node,
            (own, ownInFlight = 0) => knownSelectionChangedSince(revisionBefore, profileName)
                || proxySwitchedSince(switchMark, own, { ownInFlight })
                || coreReplacements() !== coreBefore,
        );
        if (outcome === 'restored' && coreReplacements() === coreBefore) {
            if (appStore.get('uiGroupName') === groupBefore) appStore.set('uiGroupName', group);
            if (!knownSelectionChangedSince(revisionBefore, profileName)) {
                // A recorded choice whose write to the settings failed is
                // written now, so the next app start restores it too.
                const onDisk = parseSelection(raw);
                if (known && (onDisk?.node !== saved.node || onDisk?.group !== group)) {
                    await saveProxySelection(profileName, { group, node: saved.node });
                } else {
                    noteKnownSelection(profileName, { group, node: saved.node });
                }
            }
        }
        return outcome;
    } catch (e) {
        proxyMemoryLogger.warn('Failed to restore proxy selection:', e);
        return 'failed';
    }
}

/**
 * Proxy groups to restore `node` into, once proxy-providers that may hold it
 * have loaded; null when the core gave none or providers never finished.
 * @param {string | null} preferredGroupName
 * @param {string} node
 */
async function loadGroupsForRestore(preferredGroupName, node) {
    let proxyGroupsResult = await fetchProxyGroups({
        preferredGroupName: /** @type {any} */ (preferredGroupName),
    });
    if (!proxyGroupsResult) return null;

    // If proxy-providers are still downloading (e.g., substore configs),
    // wait for nodes to arrive before attempting restoration.
    // Also wait if the config HAS proxy-providers but the saved node
    // isn't found yet — `providerLoading` only signals an empty UI
    // group, but other providers may still be downloading even after
    // the UI group has some nodes.
    const needsProviderWait = proxyGroupsResult.providerLoading
        || (proxyGroupsResult.hasProxyProviders
            && !nodeInWritableGroup(proxyGroupsResult, node));
    if (!needsProviderWait) return proxyGroupsResult;
    proxyMemoryLogger.info(
        '[restoreProxySelection] proxy-providers still loading, waiting…',
    );
    proxyGroupsResult = await waitForProvidersLoaded(preferredGroupName, node);
    // If providers never finished loading (timeout), abort — unless
    // the saved node was already found in another writable group
    // (providerLoading only reflects the resolved UI group's all[]).
    // In that case, the fallback search will still locate and
    // switch to the correct group.
    if (!proxyGroupsResult
        || (proxyGroupsResult.providerLoading
            && !nodeInWritableGroup(proxyGroupsResult, node))) {
        proxyMemoryLogger.warn(
            '[restoreProxySelection] providers still loading after timeout, aborting restoration',
        );
        return null;
    }
    return proxyGroupsResult;
}

/**
 * Whether the core runs in global mode; null when the mode can't be read.
 * @returns {Promise<boolean | null>}
 */
async function inGlobalMode() {
    try {
        const config = /** @type {any} */ (await getConfig());
        return String(config?.mode ?? '').toLowerCase() === 'global';
    } catch {
        return null;
    }
}

/**
 * The groups to switch, in order: the resolved group, then the other
 * writable groups listing the node.
 * GLOBAL routes traffic only in global mode: in rule mode a switch there
 * succeeds yet changes nothing, so it must not count as restored. With
 * the mode unread, a node listed only there may still be restorable:
 * that is a failure (`modeUnknown`), not a node gone from the profile.
 * In global mode it is the other way round: GLOBAL alone routes, so it is
 * the only group tried (also when the resolver picked another group listing
 * the node), and a refused GLOBAL switch is not made good by another group.
 * The resolver may have picked GLOBAL while the core was in global mode
 * and the mode changed since: the mode read here decides for it too, and
 * when it cannot be read, a GLOBAL pick is not restorable elsewhere.
 * @param {string | null} preferred
 * @param {string[]} fallback
 * @returns {Promise<{ groups: string[], modeUnknown: boolean }>}
 */
async function groupsToTry(preferred, fallback) {
    if (preferred !== 'GLOBAL' && !fallback.includes('GLOBAL')) {
        return { groups: /** @type {string[]} */ ([preferred, ...fallback].filter(Boolean)), modeUnknown: false };
    }
    const globalMode = await inGlobalMode();
    // Global mode: GLOBAL alone routes, so it is the only group whose switch
    // counts, even when the resolver picked another group listing the node.
    if (globalMode === true) return { groups: ['GLOBAL'], modeUnknown: false };
    // GLOBAL resolved, mode unread: the core may still be in global mode,
    // where switching another group changes no routing, so none counts.
    if (globalMode === null && preferred === 'GLOBAL') return { groups: [], modeUnknown: true };
    const groups = [preferred, ...fallback].filter((g) => g && g !== 'GLOBAL');
    return { groups: /** @type {string[]} */ (groups), modeUnknown: globalMode === null };
}

/**
 * Switch to the saved node: in the resolved UI group when it lists the node,
 * otherwise in any writable group that does.
 * Stops ('nothing') once `superseded` says a newer choice was made (it is
 * told how many switches this restore sent so far, all answered).
 * @param {any} proxyGroupsResult
 * @param {string} node
 * @param {(own: number, ownInFlight?: number) => boolean} [superseded]
 *   own: this restore's switches started so far; ownInFlight: how many of
 *   them are still running
 * @returns {Promise<{ outcome: 'restored' | 'nothing' | 'failed', group: string|null }>}
 *   the group switched in, when restored
 */
async function switchToSaved(proxyGroupsResult, node, superseded = () => false) {
    // Use the resolved uiGroupName (from resolver) instead of the old
    // keyword-guessed mainGroup.  This fixes the core bug where the
    // restored selection was applied to the wrong group.
    const uiGroupName = proxyGroupsResult.uiGroupName
        || proxyGroupsResult.mainGroup || '';
    // Fallback: search all writable groups for the saved node.
    // After profile/core switches, the saved node may belong to a different
    // selector group than the resolved primary.
    const preferred = uiGroupName && proxyGroupsResult.proxies?.includes(node) ? uiGroupName : null;
    const proxyMap = /** @type {any} */ (proxyGroupsResult.data)?.proxies;
    // Try the resolved group first; if the core refuses that switch, every
    // other writable group that lists the node is still worth a try.
    const fallback = findWritableGroupsWithNode(proxyMap, node, preferred);
    const { groups, modeUnknown } = await groupsToTry(preferred, fallback);
    // The saved node is no longer in this profile.
    // With the mode unknown nothing could be tried, unless a newer choice
    // took over meanwhile: then there is nothing to restore.
    if (groups.length === 0) return { outcome: modeUnknown && !superseded(0) ? 'failed' : 'nothing', group: null };
    let sent = 0;
    for (const group of groups) {
        if (superseded(sent)) return { outcome: 'nothing', group: null };
        // An error answer is a refusal of this group, so the next one still
        // gets its try. A newer choice made while the switch waited for its
        // turn (a pick recorded meanwhile) drops it unsent.
        let switched = false;
        // Dropped unsent because a newer choice was made: that choice wins,
        // so no other group gets the saved node either.
        let dropped = false;
        // Sent without an answer (a timeout, a lost reply, an unconfirmed
        // GLOBAL switch): the core may run the node in this group, so it is
        // not also sent to another group.
        let unknown = false;
        try {
            sent += 1;
            const own = sent;
            // Checked in its turn, when this switch is the one running: it
            // does not count as a newer switch itself.
            const result = await switchProxyResult(group, node, {
                canSend: () => {
                    dropped = superseded(own, 1);
                    return !dropped;
                },
            });
            if (result.error) throw result.error;
            switched = result.ok;
            unknown = !result.ok && Boolean(result.maybeApplied);
        } catch (err) {
            // An error answer is a refusal; anything else thrown came after
            // the request went out.
            if (/** @type {any} */ (err)?.status == null) unknown = true;
            proxyMemoryLogger.warn(`Restoring ${node} in ${group} failed:`, err);
        }
        if (dropped) return { outcome: 'nothing', group: null };
        if (unknown) return { outcome: superseded(sent) ? 'nothing' : 'failed', group: null };
        // A user switch that started while this one ran is the newer
        // choice: the saved node is not recorded over it.
        if (switched) return superseded(sent) ? { outcome: 'nothing', group: null } : { outcome: 'restored', group };
    }
    // A newer choice made while the last switch ran wins over the refusal.
    if (superseded(sent)) return { outcome: 'nothing', group: null };
    return { outcome: 'failed', group: null };
}

/**
 * Get the saved proxy selection for a profile.
 * Reads directly from backend to avoid stale cache.
 * @param {string} profileName
 * @returns {Promise<{group: string|null, node: string|null}>}
 */
export async function getProxySelection(profileName) {
    try {
        const settings = await invoke(COMMANDS.GET_SETTINGS);
        const raw = settings.last_proxy_selection?.[profileName];
        return parseSelection(raw);
    } catch {
        return { group: null, node: null };
    }
}
