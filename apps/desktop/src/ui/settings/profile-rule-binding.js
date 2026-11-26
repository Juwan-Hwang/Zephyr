// @ts-check

import { loadPrismYaml, isCustomYamlTag, containsCustomYamlTag } from '../rule-library/yaml-schema.js';
import { isYamlCollection } from '../rule-library/yaml-utils.js';

/** @param {string} content */
function bindingDocument(content) {
    if (typeof jsyaml === 'undefined') throw new Error('The YAML parser is unavailable.');
    const doc = loadPrismYaml(content, true) ?? {};
    if (!isYamlCollection(doc) || Array.isArray(doc)) throw new Error('Invalid rule document.');
    if (isCustomYamlTag(doc) || isCustomYamlTag(doc.__prismCustomTag)) throw new Error('Edit a tagged rule-document root in the YAML editor.');
    const when = doc.__when__;
    if (containsCustomYamlTag(when)) throw new Error('Edit tagged profile conditions in the YAML editor.');
    if (when != null && (!isYamlCollection(when) || Array.isArray(when))) throw new Error('Invalid __when__ condition.');
    const value = when?.profile;
    const profiles = value == null ? null : (Array.isArray(value) ? value : [value]);
    if (profiles?.some((/** @type {unknown} */ name) => typeof name !== 'string')) throw new Error('Invalid profile binding.');
    return { doc, when: when ?? {}, profiles: /** @type {string[] | null} */ (profiles) };
}

/** @param {string} name */
function isProfilePattern(name) {
    const pattern = name.trim();
    return pattern.includes('*') || pattern.includes('?')
        || (pattern.length > 2 && pattern.startsWith('/') && pattern.endsWith('/'));
}

/** @param {string} content */
export function hasPatternRuleBinding(content) {
    return bindingDocument(content).profiles?.some(isProfilePattern) ?? false;
}

/** Null means a compiler pattern cannot be represented by this checkbox.
 * @param {string} content @param {string} profile @returns {boolean | null}
 */
export function readRuleBinding(content, profile) {
    return parsedRuleBinding(bindingDocument(content), profile);
}

/** @param {ReturnType<typeof bindingDocument>} binding @param {string} profile */
function parsedRuleBinding({ when, profiles }, profile) {
    if (when.enabled === false) return false;
    if (profiles?.some(isProfilePattern)) return null;
    return profiles === null || profiles.includes(profile);
}

/** @param {string} content */
export function hasGlobalRuleBinding(content) {
    const { when, profiles } = bindingDocument(content);
    return when.enabled !== false && profiles === null;
}

/** Classify one file for the subscription checkbox with one YAML parse.
 * @param {string} content @param {string} profile
 */
export function classifyRuleBinding(content, profile) {
    const binding = bindingDocument(content);
    return {
        checked: parsedRuleBinding(binding, profile),
        patterned: binding.profiles?.some(isProfilePattern) ?? false,
        global: binding.when.enabled !== false && binding.profiles === null,
    };
}

/** @param {Record<string, unknown>} doc */
function withoutCondition(doc) {
    const rest = { ...doc };
    delete rest.__when__;
    return jsyaml.dump(rest, { sortKeys: true, lineWidth: -1 });
}

/** @typedef {{text: string, raw: string, start: number, end: number}} SourceLine */

/** Source position immediately after a decoded __when__ key's separator.
 * @param {string} line @param {number} indent @param {string} [wanted] @returns {number|null}
 */
function conditionValueStart(line, indent, wanted = '__when__') {
    if (line.length - line.trimStart().length !== indent) return null;
    const source = line.slice(indent);
    try {
        const quoted = source.startsWith('"') || source.startsWith("'");
        const end = quoted ? quotedSourceEnd(source, 0) + 1 : source.indexOf(':');
        if (end < 0) return null;
        const separator = /^[ \t]*:/.exec(source.slice(end));
        if (!separator) return null;
        const key = source.slice(0, end);
        const decoded = quoted ? jsyaml.load(key) : key.trimEnd();
        return decoded === wanted ? indent + end + separator[0].length : null;
    } catch { return null; }
}

/** @param {string} source @param {number} start */
function quotedSourceEnd(source, start) {
    const quote = source[start];
    for (let offset = start + 1; offset < source.length; offset++) {
        if (quote === '"' && source[offset] === '\\') offset++;
        else if (source[offset] === quote) {
            if (quote === "'" && source[offset + 1] === quote) offset++;
            else return offset;
        }
    }
    throw new Error('Edit this profile binding in the YAML editor.');
}

/** Find a flow mapping's closing brace without counting quoted/comment text.
 * @param {string} source @param {number} start @returns {{close: number, hasComment: boolean, hasMerge: boolean}}
 */
function flowMappingEnd(source, start) {
    let depth = 0;
    let nodeStart = true;
    let quotedNode = false;
    let hasComment = false;
    let hasMerge = false;
    for (let offset = start; offset < source.length; offset++) {
        const ch = source[offset];
        if (/\s/.test(ch)) continue;
        const afterQuotedNode = quotedNode;
        quotedNode = false;
        if (nodeStart && (ch === '"' || ch === "'")) {
            const end = quotedSourceEnd(source, offset);
            if (jsyaml.load(source.slice(offset, end + 1)) === '<<' && /^[ \t]*:/.test(source.slice(end + 1))) hasMerge = true;
            offset = end;
            nodeStart = false;
            quotedNode = true;
        } else if (nodeStart && (ch === '!' || ch === '&')) {
            // Tags and anchors decorate the next scalar; they do not begin it.
            while (offset + 1 < source.length && !/[\s,\[\]{}]/.test(source[offset + 1])) offset++;
        } else if (ch === '#' && /\s/.test(source[offset - 1] || ' ')) {
            hasComment = true;
            const end = source.slice(offset).search(/[\r\n]/);
            offset = end < 0 ? source.length : offset + end;
        } else if (ch === '{') { depth++; nodeStart = true; }
        else if (ch === '}') {
            if (--depth === 0) return { close: offset, hasComment, hasMerge };
            nodeStart = false;
        } else if (ch === '[' || ch === ',') nodeStart = true;
        else if (ch === ':' && (afterQuotedNode || /[\s,\[\]{}]/.test(source[offset + 1] || ''))) nodeStart = true;
        else if (!(nodeStart && ch === '?' && /\s/.test(source[offset + 1] || ''))) {
            if (nodeStart && /^<<[ \t]*:/.test(source.slice(offset))) hasMerge = true;
            nodeStart = false;
        }
    }
    throw new Error('Edit this profile binding in the YAML editor.');
}

/** @param {string} source @param {SourceLine[]} lines @param {string} block @param {number} indent @param {Record<string, unknown>} next */
function replaceConditionSource(source, lines, block, indent, next) {
    const start = lines.findIndex((line) => conditionValueStart(line.text, indent) !== null);
    if (start < 0) throw new Error('Edit this profile binding in the YAML editor.');
    const valueStart = /** @type {number} */ (conditionValueStart(lines[start].text, indent));
    const headerValue = lines[start].text.slice(valueStart);
    let end = start + 1;
    let trailingComment = '';
    let flowValue = headerValue;
    let flowOffset = lines[start].start + valueStart;
    if (/^[ \t]*(?:#.*)?$/.test(headerValue)) {
        const firstValue = lines.slice(start + 1).find((line) => line.text.trim() && !/^[ \t]*#/.test(line.text));
        if (firstValue && firstValue.text.length - firstValue.text.trimStart().length > indent) {
            flowValue = firstValue.text;
            flowOffset = firstValue.start;
        }
    }
    const flow = /^[ \t]*(?:[!&][^\s{]+[ \t]+)*(\{)/.exec(flowValue);
    if (flow) {
        if (/^[ \t]*[!&]/.test(flowValue)) throw new Error('Edit this profile binding in the YAML editor.');
        const { close, hasComment, hasMerge } = flowMappingEnd(source, flowOffset + flow[0].length - 1);
        if (hasComment || hasMerge) throw new Error('Edit this profile binding in the YAML editor.');
        end = lines.findIndex((line) => line.end > close) + 1;
        trailingComment = /^[ \t]*(#[^\r\n]*)/.exec(source.slice(close + 1))?.[1] || '';
    }
    let scan = end;
    while (scan < lines.length) {
        const text = lines[scan].text;
        if (!text.trim() || /^[ \t]*#/.test(text)) { scan++; continue; }
        if (text.length - text.trimStart().length <= indent) break;
        end = ++scan;
    }
    const headerComment = /^[ \t]*(#.*)$/.exec(headerValue);
    const newline = /\r\n|\r|\n/.exec(lines[start].raw)?.[0] || '\n';
    const offset = end < lines.length ? lines[end].start : source.length;
    if (/^[ \t]*\*/.test(headerValue)) throw new Error('Edit this profile binding in the YAML editor.');
    if (!flow && /^[ \t]*(?:&[^\s[\]{},]+[ \t]*)?(?:#.*)?$/.test(headerValue)) {
        const children = lines.slice(start + 1, end);
        const firstChild = children.find((line) => line.text.trim() && !/^\s*#/.test(line.text));
        const childIndent = firstChild ? firstChild.text.length - firstChild.text.trimStart().length : indent + 2;
        let removing = false;
        const kept = children.filter((line) => {
            if (!line.text.trim() || /^\s*#/.test(line.text)) return true;
            if (line.text.length - line.text.trimStart().length === childIndent && !/^\s*(?:-\s|:(?:\s|$))/.test(line.text)) {
                /** @type {unknown} */
                let explicitKey;
                if (/^\s*\?\s/.test(line.text)) {
                    try { explicitKey = jsyaml.load(line.text.trimStart().slice(2)); } catch { /* Invalid syntax fails the document check. */ }
                }
                if (explicitKey === '<<' || conditionValueStart(line.text, childIndent, '<<') !== null) throw new Error('Edit this profile binding in the YAML editor.');
                removing = ['profile', 'enabled'].some((key) => explicitKey === key || conditionValueStart(line.text, childIndent, key) !== null);
            }
            return !removing;
        }).map((line) => line.raw).join('');
        const changed = Object.fromEntries(['profile', 'enabled'].filter((key) => Object.prototype.hasOwnProperty.call(next, key)).map((key) => [key, next[key]])); // NOSONAR — WebView compatibility
        const fields = jsyaml.dump(changed, { lineWidth: -1 }).split('\n')
            .map((line) => line ? ' '.repeat(childIndent) + line : line).join(newline);
        const before = source.slice(0, lines[start].end) + kept;
        return before + (before.endsWith('\n') || before.endsWith('\r') ? '' : newline) + fields + source.slice(offset);
    }
    if (/^[ \t]*[!&]/.test(headerValue)) throw new Error('Edit this profile binding in the YAML editor.');
    const comments = (headerComment ? ' '.repeat(indent) + headerComment[1] + newline : '')
        + (trailingComment ? ' '.repeat(indent) + trailingComment + newline : '')
        + lines.slice(start + 1, end).filter((line) => /^[ \t]*#/.test(line.text)).map((line) => line.raw).join('');
    return source.slice(0, lines[start].start) + comments + block + source.slice(offset);
}

/** Preserve source outside the changed condition and its root indentation.
 * @param {string} content @param {Record<string, unknown>} next @param {boolean} hasCondition
 */
function spliceBindingSource(content, next, hasCondition) {
    const newline = content.includes('\r\n') ? '\r\n' : '\n';
    const bom = content.startsWith('\uFEFF') ? '\uFEFF' : '';
    const source = content.slice(bom.length);
    const lines = [...source.matchAll(/[^\r\n]*(?:\r\n|\r|\n|$)/g)].filter((match) => match[0].length)
        .map((match) => ({ text: match[0].replace(/[\r\n]+$/, ''), raw: match[0], start: match.index ?? 0, end: (match.index ?? 0) + match[0].length }));
    const preamble = /^(?:\s*(?:#.*)?|%.*|---(?:[ \t]*(?:#.*)?)|\.\.\.(?:[ \t]*(?:#.*)?))$/;
    const rootLine = lines.find((line) => !preamble.test(line.text));
    const indent = rootLine ? rootLine.text.length - rootLine.text.trimStart().length : 0;
    const prefix = ' '.repeat(indent);
    const block = jsyaml.dump({ __when__: next }, { lineWidth: -1 }).split('\n')
        .map((line) => line ? prefix + line : line).join(newline);
    if (hasCondition) return bom + replaceConditionSource(source, lines, block, indent, next);
    const first = lines.findIndex((line) => !/^(?:\s*(?:#.*)?|%.*)$/.test(line.text));
    const hasMarker = first >= 0 && /^---(?:[ \t]*(?:#.*)?)$/.test(lines[first].text);
    // A document marker/directive preamble must precede the new mapping.
    const candidate = hasMarker
        ? source.slice(0, lines[first].end) + (/[\r\n]$/.test(lines[first].raw) ? '' : newline) + block + source.slice(lines[first].end)
        : block + source;
    return bom + candidate;
}

/**
 * Rewrite only the top-level condition; the rule text and other settings keep
 * their comments and layout. Unrepresentable roots fail before any file write.
 * @param {string} content
 * @param {string} profile
 * @param {boolean} enabled
 * @param {string[] | null} allProfiles null means profile enumeration failed
 */
export function setRuleBinding(content, profile, enabled, allProfiles) {
    const original = bindingDocument(content);
    const { doc, when, profiles } = original;
    if (profiles?.some(isProfilePattern)) throw new Error('PROFILE_BINDING_PATTERN: Edit profile patterns in the rule file’s YAML editor.');
    if (parsedRuleBinding(original, profile) === enabled) return content;
    const next = { ...when };
    const matches = (/** @type {string} */ name) => name === profile;
    if (enabled) {
        delete next.enabled;
        next.profile = when.enabled === false ? [profile]
            : (profiles?.some(matches) ? [...profiles] : [...(profiles ?? []), profile]);
    } else {
        const available = profiles ?? allProfiles;
        if (available === null) throw new Error('Could not list profiles. Reopen the subscription menu and retry.');
        const remaining = available.filter((name) => !matches(name));
        if (remaining.length) next.profile = remaining;
        else { delete next.profile; next.enabled = false; }
    }
    const hasCondition = Object.prototype.hasOwnProperty.call(doc, '__when__'); // NOSONAR — supported older WebViews lack Object.hasOwn
    const candidate = spliceBindingSource(content, next, hasCondition);
    const parsedCandidate = bindingDocument(candidate);
    if (parsedRuleBinding(parsedCandidate, profile) !== enabled) throw new Error('The requested profile binding could not be saved.');
    if (withoutCondition(parsedCandidate.doc) !== withoutCondition(doc)) throw new Error('The profile binding would change other rule content. Edit it in the YAML editor.');
    const unchangedConditions = (/** @type {Record<string, unknown>} */ condition) => {
        const rest = { ...condition };
        delete rest.profile;
        delete rest.enabled;
        return jsyaml.dump(rest, { sortKeys: true, lineWidth: -1 });
    };
    if (unchangedConditions(parsedCandidate.when) !== unchangedConditions(when)) throw new Error('The profile binding would change other conditions. Edit it in the YAML editor.');
    return candidate;
}
