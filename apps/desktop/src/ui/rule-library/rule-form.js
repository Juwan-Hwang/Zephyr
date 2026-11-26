// @ts-check
/**
 * Shared pieces of the rule forms (Insert Rule dialog, inline rule editor):
 * rule types, policy list, the custom dropdown markup and rule-line helpers.
 *
 * @module ui/rule-library/rule-form
 */

import { escapeHtml, escapeAttr } from '../../utils/sanitize.js';

/** Rule types offered in the forms, most common first. Value = Clash keyword, key = i18n key. */
export const RULE_TYPES = Object.freeze([
    { value: 'DOMAIN-SUFFIX', key: 'ruleTypeDomainSuffix', fallback: 'Domain suffix' },
    { value: 'DOMAIN', key: 'ruleTypeDomain', fallback: 'Domain' },
    { value: 'DOMAIN-KEYWORD', key: 'ruleTypeDomainKeyword', fallback: 'Domain keyword' },
    { value: 'GEOSITE', key: 'ruleTypeGeosite', fallback: 'GeoSite' },
    { value: 'IP-CIDR', key: 'ruleTypeIpCidr', fallback: 'IP range' },
    { value: 'IP-CIDR6', key: 'ruleTypeIpCidr6', fallback: 'IPv6 range' },
    { value: 'GEOIP', key: 'ruleTypeGeoip', fallback: 'GeoIP' },
    { value: 'PROCESS-NAME', key: 'ruleTypeProcessName', fallback: 'Process name' },
    { value: 'DST-PORT', key: 'ruleTypeDstPort', fallback: 'Destination port' },
    { value: 'SRC-IP-CIDR', key: 'ruleTypeSrcIpCidr', fallback: 'Source IP range' },
    { value: 'RULE-SET', key: 'ruleTypeRuleSet', fallback: 'Rule set' },
    { value: 'MATCH', key: 'ruleTypeMatch', fallback: 'Fallback (MATCH)' },
]);

/** Built-in policies that are always valid targets. */
export const BUILTIN_POLICIES = Object.freeze(['DIRECT', 'REJECT', 'REJECT-DROP', 'PASS']);

/**
 * Display label for a rule type.
 * @param {string} value
 * @param {Record<string, string>} t
 * @returns {string}
 */
export function ruleTypeLabel(value, t) {
    const def = RULE_TYPES.find((r) => r.value === value);
    if (!def) return value;
    return t[def.key] || def.fallback;
}

/**
 * Split on commas outside parentheses, so a logical rule
 * ("AND,((DOMAIN,a),(NETWORK,UDP)),REJECT") keeps its condition in one field.
 * Within regex payloads, escaped delimiters and character classes are text.
 * @param {string} line
 * @returns {string[]}
 */
function splitTopLevel(line) {
    const type = line.slice(0, line.indexOf(',') < 0 ? line.length : line.indexOf(',')).trim().toUpperCase();
    if (type.endsWith('-REGEX') && line.lastIndexOf(',') > line.indexOf(',')) {
        const first = line.indexOf(',');
        let end = line.length;
        const extras = [];
        for (;;) {
            const last = regexPolicySeparator(line.slice(0, end), first);
            const value = line.slice(last + 1, end).trim();
            if (last > first && ['no-resolve', 'src'].includes(value.toLowerCase())
                && regexPolicySeparator(line.slice(0, last), first) > first) {
                extras.unshift(line.slice(last + 1, end));
                end = last;
            } else return [line.slice(0, first), line.slice(first + 1, last), line.slice(last + 1, end), ...extras];
        }
    }
    if (!['AND', 'OR', 'NOT', 'SUB-RULE'].includes(type) && !type.endsWith('-REGEX')) return line.split(',');
    /** @type {string[]} */
    const parts = [];
    let depth = 0;
    let start = 0;
    let fieldStart = 0;
    let typeField = true;
    /** @type {number|null} Parenthesis depth at a regex payload's start. */
    let regexDepth = null;
    let characterClass = false;
    for (let i = 0; i < line.length; i++) {
        const ch = line[i];
        const inRegex = regexDepth !== null;
        if (inRegex) {
            if (ch === '\\') { i++; continue; }
            if (characterClass) {
                const named = ch === '[' ? /^\[:\^?[a-z]+:\]/i.exec(line.slice(i)) : null;
                if (named) i += named[0].length - 1;
                else if (ch === ']') characterClass = false;
                continue;
            }
            if (ch === '[') { characterClass = true; continue; }
            if ((ch === ',' || ch === ')') && depth === regexDepth) regexDepth = null;
        }
        if (ch === '(') {
            depth += 1;
            if (regexDepth === null) { fieldStart = i + 1; typeField = true; }
        } else if (ch === ')') {
            depth = Math.max(0, depth - 1);
            if (regexDepth === null) { fieldStart = i + 1; typeField = false; }
        }
        else if (ch === ',') {
            if (typeField && !inRegex && /^[A-Z][A-Z0-9-]*-REGEX$/i.test(line.slice(fieldStart, i).trim())) regexDepth = depth;
            typeField = false;
            fieldStart = i + 1;
            if (depth === 0) { parts.push(line.slice(start, i)); start = i + 1; }
        }
    }
    parts.push(line.slice(start));
    return parts;
}

/** Locate a standalone regex's policy. Saved strings contain no comments.
 * @param {string} line @param {number} first @param {boolean} [rawComment] @returns {number}
 */
function regexPolicySeparator(line, first, rawComment = false) {
    let separator = first;
    let depth = 0;
    let braces = 0;
    let characterClass = false;
    for (let index = first + 1; index < line.length; index++) {
        const ch = line[index];
        if (ch === '\\') { index++; continue; }
        if (characterClass) {
            const named = ch === '[' ? /^\[:\^?[a-z]+:\]/i.exec(line.slice(index)) : null;
            if (named) index += named[0].length - 1;
            else if (ch === ']') characterClass = false;
            continue;
        }
        if (ch === '[') characterClass = true;
        else if (ch === '(') depth++;
        else if (ch === ')') depth = Math.max(0, depth - 1);
        else if (ch === '{') braces++;
        else if (ch === '}') braces = Math.max(0, braces - 1);
        else if (depth === 0 && braces === 0) {
            if (rawComment && ch === '#' && /\s/.test(line[index - 1]) && separator > first && line.slice(separator + 1, index).trim()) {
                if (line.slice(index).includes(',') && !BUILTIN_POLICIES.includes(line.slice(separator + 1, index).trim())) {
                    throw new Error('This regex rule has an ambiguous inline comment. Use an explicit quoted YAML rules list item.');
                }
                return separator;
            }
            if (ch === ',') separator = index;
        }
    }
    return separator;
}

/**
 * True for the catch-all rule types whose only field is the policy ("MATCH,Proxy", "FINAL,Proxy").
 * @param {string} type
 * @returns {boolean}
 */
export function isPolicyOnlyType(type) {
    const ty = String(type || '').toUpperCase();
    return ty === 'MATCH' || ty === 'FINAL';
}

/** Strip an inline rule comment only after the top-level policy begins.
 * Regex payloads may themselves contain whitespace followed by #.
 * @param {string} line @returns {string}
 */
export function stripRuleComment(line) {
    const first = line.indexOf(',');
    if (first >= 0 && line.slice(0, first).trim().toUpperCase().endsWith('-REGEX')) {
        const separator = regexPolicySeparator(line, first, true);
        const comment = /\s#/.exec(line.slice(separator + 1));
        return comment ? line.slice(0, separator + 1 + comment.index).trimEnd() : line;
    }
    const parts = splitTopLevel(line);
    const policyIndex = isPolicyOnlyType((parts[0] || '').trim()) ? 1 : 2;
    if (parts.length <= policyIndex) return line;
    const policyStart = parts.slice(0, policyIndex).reduce((offset, field) => offset + field.length + 1, 0);
    const comment = /\s#/.exec(line.slice(policyStart));
    return comment ? line.slice(0, policyStart + comment.index).trimEnd() : line;
}

/**
 * Split a rule line into its parts. `extra` keeps trailing options such as `no-resolve`.
 * @param {string} line
 * @returns {{type: string, value: string, policy: string, extra: string[]}}
 */
export function parseRuleLine(line) {
    const parts = splitTopLevel(String(line || '')).map((s) => s.trim());
    const type = (parts[0] || '').toUpperCase();
    if (isPolicyOnlyType(type)) {
        return { type, value: '', policy: parts[1] || '', extra: parts.slice(2) };
    }
    return { type, value: parts[1] || '', policy: parts[2] || '', extra: parts.slice(3) };
}

/**
 * Join form fields back into one rule line.
 * @param {string} type
 * @param {string} value
 * @param {string} policy
 * @param {string[]} [extra]
 * @returns {string}
 */
export function buildRuleLine(type, value, policy, extra = []) {
    const tail = extra.filter(Boolean);
    const head = isPolicyOnlyType(type) ? [type, policy] : [type, value.trim(), policy];
    return [...head, ...tail].join(',');
}

/**
 * True when the text already is a whole rule line ("DOMAIN-SUFFIX,example.com,Proxy")
 * or a JSON rule object — the form then uses it as is.
 * @param {string} text
 * @returns {boolean}
 */
export function looksLikeFullRule(text) {
    const s = String(text || '').trim();
    if (s.startsWith('{')) return true;
    // Logical rules carry their comma-separated conditions in parentheses.
    if (/^(AND|OR|NOT),\(.*\),[^,()]+/i.test(s)) return true;
    return /^[A-Z][A-Z0-9-]*,[^,]*,[^,]+/i.test(s) || /^(MATCH|FINAL),[^,]+$/i.test(s);
}

/**
 * A whole rule line with its type upper-cased ("domain,x,Proxy" → "DOMAIN,x,Proxy"),
 * since the core only knows upper-case rule types. JSON rules are returned as is.
 * @param {string} text
 * @returns {string}
 */
export function normalizeFullRule(text) {
    const s = String(text || '').trim();
    if (s.startsWith('{')) return s;
    const comma = s.indexOf(',');
    return comma > 0 ? s.slice(0, comma).toUpperCase() + s.slice(comma) : s;
}

/**
 * Policy targets: proxy groups in config order, then DIRECT / REJECT.
 * @param {() => Promise<{orderedGroupNames?: string[], groups?: string[]}|null>} fetchGroups
 * @returns {Promise<string[]>}
 */
export async function loadPolicyNames(fetchGroups) {
    /** @type {string[]} */
    let names = [];
    try {
        const r = await fetchGroups();
        names = (r?.orderedGroupNames?.length ? r.orderedGroupNames : r?.groups) || [];
    } catch {
        names = [];
    }
    const out = names.filter((n) => n && n !== 'GLOBAL' && !BUILTIN_POLICIES.includes(n));
    return [...new Set(out), ...BUILTIN_POLICIES];
}

/**
 * Markup for a custom dropdown (mirrors a hidden native <select>, see ui/dropdown.js).
 * Only elements whose `id` survives the modal sanitizer carry ids (div / button / select).
 * @param {string} id - prefix; produces `${id}-wrap/-trigger/-label/-menu/-select`
 * @param {{value: string, label: string}[]} options
 * @param {string} selected
 * @param {string} [ariaLabel]
 * @returns {string}
 */
export function dropdownHtml(id, options, selected, ariaLabel = '') {
    const current = options.find((o) => o.value === selected) || options[0] || { value: '', label: '' };
    const items = options.map((o) => `<button type="button" data-value="${escapeAttr(o.value)}" data-label="${escapeAttr(o.label)}" class="dropdown-option w-full text-start px-3 py-2 rounded-[var(--radius-dropdown-option)] text-xs text-[var(--text-secondary)] hover:bg-[var(--zephyr-bg-muted)] transition-colors ${o.value === current.value ? 'active' : ''}">${escapeHtml(o.label)}</button>`).join('');
    const opts = options.map((o) => `<option value="${escapeAttr(o.value)}" ${o.value === current.value ? 'selected' : ''}>${escapeHtml(o.label)}</option>`).join('');
    return `
        <div id="${id}-wrap" class="relative rl-form-dropdown">
            <button id="${id}-trigger" type="button" class="select-common rl-form-select w-full flex items-center justify-between" aria-label="${escapeAttr(ariaLabel)}" aria-haspopup="listbox">
                <div id="${id}-label" class="truncate min-w-0 text-start">${escapeHtml(current.label)}</div>
                <svg class="w-3.5 h-3.5 shrink-0 text-[var(--text-muted)] transition-transform duration-[var(--zephyr-time-micro)] dropdown-arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m6 9 6 6 6-6"></path></svg>
            </button>
            <div id="${id}-menu" class="hidden absolute inset-inline-0 top-[calc(100%+6px)] rounded-lg border border-[var(--zephyr-border-default)] bg-[var(--zephyr-bg-elevated)] shadow-2xl z-30">
                <div class="menu-scroll rl-form-menu custom-scrollbar">${items}</div>
            </div>
            <select id="${id}-select" class="hidden">${opts}</select>
        </div>
    `;
}
