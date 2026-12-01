// @ts-check

import { runningRulesAgree } from '../conn-rule.js';

/**
 * @typedef {{ raw: string, index: number, type?: string, payload?: string, proxy?: string }} ActiveRuleItem
 * @typedef {{ group_id: string, label: string, enabled: boolean, immutable: boolean,
 *   source: 'library' | 'runtime', rules: ActiveRuleItem[] }} ActiveRuleGroup
 */

/**
 * One rule from the core's `/rules` as a rule line.
 * @param {any} rule
 * @returns {string}
 */
function coreRuleLine(rule) {
    const type = String(rule?.type ?? '');
    const payload = String(rule?.payload ?? '');
    const proxy = String(rule?.proxy ?? '');
    return `${type},${payload},${proxy}`;
}

/**
 * Safely convert an unknown error value to a readable string without
 * producing `[object Object]` for plain objects.
 * @param {unknown} error
 * @returns {string}
 */
export function errorToText(error) {
    if (error == null) return '';
    if (typeof error === 'string') return error;
    if (error instanceof Error) return error.message || String(error);
    if (typeof error === 'object' && 'message' in error && typeof (/** @type {any} */ (error).message) === 'string') {
        return /** @type {any} */ (error).message;
    }
    if (typeof error === 'number' || typeof error === 'boolean' || typeof error === 'bigint') {
        return String(error);
    }
    try {
        return JSON.stringify(error);
    } catch {
        return '';
    }
}

/**
 * Build a map from live rule index to its owning enabled library group.
 * @param {any} snapshot
 * @param {number} liveLength
 * @param {boolean} agree
 * @returns {Map<number, any>}
 */
function buildLibraryOwnerMap(snapshot, liveLength, agree) {
    /** @type {Map<number, any>} */
    const owner = new Map();
    if (!agree || snapshot?.annotationsConfirmed !== true) return owner;
    const rawGroups = Array.isArray(snapshot?.groups) ? snapshot.groups : [];
    for (const group of rawGroups) {
        if (!group || typeof group !== 'object' || group.enabled === false || !group.group_id) continue;
        const groupRules = Array.isArray(group.rules) ? group.rules : [];
        for (const rule of groupRules) {
            if (Number.isInteger(rule?.index) && rule.index >= 0 && rule.index < liveLength) {
                owner.set(rule.index, group);
            }
        }
    }
    return owner;
}

/**
 * Turn `prism.listRuleSnapshot()` into the groups the Active Rules tab draws.
 *
 * The list is what the core is running (`activeRules`, in core order). When the
 * staged config agrees with the core and the library annotations are confirmed,
 * rows a library file added carry that file's label; everything else is grouped
 * as runtime (profile / subscription) rules. Consecutive rows from one source
 * form one group, so the order on screen is the order the core matches in.
 *
 * @param {any} snapshot
 * @param {string} runtimeLabel label for rows no library file added
 * @returns {ActiveRuleGroup[]}
 */
export function buildActiveRuleGroups(snapshot, runtimeLabel) {
    const live = Array.isArray(snapshot?.activeRules) ? snapshot.activeRules : [];
    if (live.length === 0) return [];
    const staged = Array.isArray(snapshot?.rules) ? snapshot.rules : null;
    const agree = staged !== null && runningRulesAgree(staged, live);
    const owner = buildLibraryOwnerMap(snapshot, live.length, agree);

    /** @type {ActiveRuleGroup[]} */
    const groups = [];
    /** @type {ActiveRuleGroup | null} */
    let current = null;
    /** @type {string | null} */
    let currentKey = null;
    live.forEach((/** @type {any} */ rule, /** @type {number} */ index) => {
        const lib = owner.get(index);
        const key = lib ? `lib:${lib.group_id}` : 'runtime';
        if (!current || key !== currentKey) {
            current = {
                group_id: `${lib ? lib.group_id : 'runtime'}@${index}`,
                label: lib ? String(lib.label || lib.group_id) : runtimeLabel,
                enabled: true,
                immutable: lib ? lib.immutable === true : true,
                source: lib ? 'library' : 'runtime',
                rules: [],
            };
            currentKey = key;
            groups.push(current);
        }
        const raw = agree && typeof staged[index] === 'string' ? staged[index] : coreRuleLine(rule);
        current.rules.push({
            raw,
            index,
            type: typeof rule?.type === 'string' ? rule.type : undefined,
            payload: typeof rule?.payload === 'string' ? rule.payload : undefined,
            proxy: typeof rule?.proxy === 'string' ? rule.proxy : undefined,
        });
    });
    return groups;
}

/**
 * Why the core's rules could not be read, as the empty state should say it.
 * @param {unknown} error
 * @returns {'stopped' | 'busy' | 'restart' | 'error'}
 */
export function activeRulesErrorKind(error) {
    const text = errorToText(error);
    if (/Core is stopped/i.test(text)) return 'stopped';
    if (/until the core is restarted/i.test(text)) return 'restart';
    if (/core start or configuration reload/i.test(text)) return 'busy';
    return 'error';
}
