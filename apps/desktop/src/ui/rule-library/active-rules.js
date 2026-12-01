// @ts-check

import { runningRulesAgree } from '../conn-rule.js';

/**
 * @typedef {{ group_id: string, label: string, enabled: boolean, immutable: boolean,
 *   source: 'library' | 'runtime', rules: Array<{ raw: string, index: number }> }} ActiveRuleGroup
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

    /** @type {Map<number, any>} */
    const owner = new Map();
    if (agree && snapshot?.annotationsConfirmed === true) {
        for (const group of Array.isArray(snapshot?.groups) ? snapshot.groups : []) {
            if (!group || typeof group !== 'object' || group.enabled === false || !group.group_id) continue;
            for (const rule of group.rules || []) {
                if (Number.isInteger(rule?.index) && rule.index >= 0 && rule.index < live.length) owner.set(rule.index, group);
            }
        }
    }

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
        current.rules.push({ raw, index });
    });
    return groups;
}

/**
 * Why the core's rules could not be read, as the empty state should say it.
 * @param {unknown} error
 * @returns {'stopped' | 'busy' | 'error'}
 */
export function activeRulesErrorKind(error) {
    const text = String(error ?? '');
    if (/Core is stopped|Confirmed rule details are unavailable/i.test(text)) return 'stopped';
    if (/core start or configuration reload|until the core is restarted/i.test(text)) return 'busy';
    return 'error';
}
