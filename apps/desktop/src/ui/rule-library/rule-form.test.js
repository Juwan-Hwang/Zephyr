// @vitest-environment happy-dom
import { describe, it, expect } from 'vitest';
import {
    parseRuleLine, buildRuleLine, looksLikeFullRule, normalizeFullRule, loadPolicyNames, ruleTypeLabel, dropdownHtml, stripRuleComment,
} from './rule-form.js';

describe('rule-form helpers', () => {
    it('parses and rebuilds rule lines, keeping trailing options', () => {
        expect(parseRuleLine('DOMAIN-SUFFIX, openai.com ,OpenAI')).toEqual({ type: 'DOMAIN-SUFFIX', value: 'openai.com', policy: 'OpenAI', extra: [] });
        expect(parseRuleLine('MATCH,Proxy')).toEqual({ type: 'MATCH', value: '', policy: 'Proxy', extra: [] });
        const ip = parseRuleLine('IP-CIDR,10.0.0.0/8,DIRECT,no-resolve');
        expect(ip.extra).toEqual(['no-resolve']);
        expect(buildRuleLine(ip.type, ip.value, ip.policy, ip.extra)).toBe('IP-CIDR,10.0.0.0/8,DIRECT,no-resolve');
        expect(buildRuleLine('MATCH', 'ignored', 'Proxy')).toBe('MATCH,Proxy');
        expect(parseRuleLine('FINAL,Proxy')).toEqual({ type: 'FINAL', value: '', policy: 'Proxy', extra: [] });
        expect(buildRuleLine('FINAL', '', 'Proxy')).toBe('FINAL,Proxy');
        expect(looksLikeFullRule('FINAL,DIRECT')).toBe(true);
        expect(buildRuleLine('DOMAIN', ' a.com ', 'REJECT')).toBe('DOMAIN,a.com,REJECT');
    });

    it('recognises a pasted whole rule or JSON object', () => {
        expect(looksLikeFullRule('DOMAIN-SUFFIX,example.com,Proxy')).toBe(true);
        expect(looksLikeFullRule('MATCH,DIRECT')).toBe(true);
        expect(looksLikeFullRule('AND,((DOMAIN,a.com),(NETWORK,UDP)),REJECT')).toBe(true);
        expect(looksLikeFullRule('domain-suffix,example.com,Proxy')).toBe(true);
        expect(normalizeFullRule('domain-suffix,example.com,Proxy')).toBe('DOMAIN-SUFFIX,example.com,Proxy');
        expect(looksLikeFullRule('{"type":"DOMAIN"}')).toBe(true);
        expect(looksLikeFullRule('example.com')).toBe(false);
        expect(looksLikeFullRule('a,b')).toBe(false);
    });

    it('lists groups in config order, then DIRECT / REJECT / REJECT-DROP / PASS, without GLOBAL or duplicates', async () => {
        const names = await loadPolicyNames(async () => ({ orderedGroupNames: ['🔰 手动选择', 'GLOBAL', 'DIRECT', 'OpenAI', 'OpenAI'] }));
        expect(names).toEqual(['🔰 手动选择', 'OpenAI', 'DIRECT', 'REJECT', 'REJECT-DROP', 'PASS']);
        expect(await loadPolicyNames(async () => { throw new Error('core down'); })).toEqual(['DIRECT', 'REJECT', 'REJECT-DROP', 'PASS']);
    });

    it('labels types from translations with fallbacks', () => {
        expect(ruleTypeLabel('DOMAIN-SUFFIX', { ruleTypeDomainSuffix: '域名后缀' })).toBe('域名后缀');
        expect(ruleTypeLabel('DOMAIN-SUFFIX', {})).toBe('Domain suffix');
        expect(ruleTypeLabel('AND', {})).toBe('AND');
    });

    it('renders an escaped dropdown with the selected option', () => {
        const html = dropdownHtml('x', [{ value: 'a', label: 'A' }, { value: '<b>', label: '<b>' }], '<b>');
        const host = document.createElement('div');
        // eslint-disable-next-line no-unsanitized/property -- test fixture: markup from dropdownHtml(), values escaped
        host.innerHTML = html; // nosemgrep: js-innerhtml-assignment
        expect(host.querySelector('#x-label')?.textContent).toBe('<b>');
        expect(/** @type {HTMLSelectElement} */ (host.querySelector('#x-select')).value).toBe('<b>');
        expect(host.querySelector('b')).toBeNull();
    });
    it('keeps a logical rule condition in one field', () => {
        const parsed = parseRuleLine('AND,((DOMAIN,a),(NETWORK,UDP)),REJECT');
        expect(parsed).toMatchObject({ type: 'AND', value: '((DOMAIN,a),(NETWORK,UDP))', policy: 'REJECT' });
        expect(buildRuleLine(parsed.type, parsed.value, 'DIRECT', parsed.extra)).toBe('AND,((DOMAIN,a),(NETWORK,UDP)),DIRECT');
    });

    it('keeps SUB-RULE conditions intact when changing the destination', () => {
        const parsed = parseRuleLine('SUB-RULE,(NETWORK,tcp),work');
        expect(parsed).toEqual({ type: 'SUB-RULE', value: '(NETWORK,tcp)', policy: 'work', extra: [] });
        expect(buildRuleLine(parsed.type, parsed.value, 'other')).toBe('SUB-RULE,(NETWORK,tcp),other');
    });

    it.each([
        String.raw`^(?: foo\()$`,
        String.raw`^(?: foo\))$`,
        '^(?: foo[(])$',
        '^(?: foo[()])$',
        '^(?: foo[(,])$',
        '^[[:alpha:](]+$',
        '^[[:^alpha:](,]+$',
        String.raw`^(?: foo[\](])$`,
    ])('preserves regex delimiters while locating the policy: %s', (value) => {
        const raw = `DOMAIN-REGEX,${value},DIRECT`;
        const parsed = parseRuleLine(raw);
        expect(parsed).toEqual({ type: 'DOMAIN-REGEX', value, policy: 'DIRECT', extra: [] });
        expect(buildRuleLine(parsed.type, parsed.value, parsed.policy, parsed.extra)).toBe(raw);
        const condition = `((DOMAIN-REGEX,${value}),(NETWORK,UDP))`;
        expect(parseRuleLine(`AND,${condition},REJECT`))
            .toEqual({ type: 'AND', value: condition, policy: 'REJECT', extra: [] });
    });

    it('does not interpret ordinary process names as regex character classes', () => {
        expect(parseRuleLine('PROCESS-NAME,[app,DIRECT'))
            .toEqual({ type: 'PROCESS-NAME', value: '[app', policy: 'DIRECT', extra: [] });
        const condition = String.raw`((PROCESS-NAME,[app),(DOMAIN-REGEX,^(?: foo\()$))`;
        expect(parseRuleLine(`AND,${condition},REJECT`))
            .toEqual({ type: 'AND', value: condition, policy: 'REJECT', extra: [] });
        const literal = parseRuleLine('PROCESS-NAME,agent(.exe,OldProxy');
        expect(literal).toEqual({ type: 'PROCESS-NAME', value: 'agent(.exe', policy: 'OldProxy', extra: [] });
        expect(buildRuleLine(literal.type, literal.value, 'NewProxy')).toBe('PROCESS-NAME,agent(.exe,NewProxy');
    });

    it.each(['DIRECT', 'Work'])('keeps quantifier commas in standalone regex payloads with %s policy', (policy) => {
        const raw = `DOMAIN-REGEX,^a{1,3}$,${policy}`;
        expect(parseRuleLine(raw)).toEqual({ type: 'DOMAIN-REGEX', value: '^a{1,3}$', policy, extra: [] });
    });

    it.each(['^curl$', '^a{1,3}$', '^curl #local$', '^(?:curl #local)$', '^[ #]{1,3}$'])('strips an unambiguous comment after a standalone regex policy: %s', (value) => {
        const rule = `PROCESS-NAME-REGEX,${value},DIRECT`;
        expect(stripRuleComment(`${rule} # note`)).toBe(rule);
        expect(parseRuleLine(stripRuleComment(`${rule} # note`)))
            .toEqual({ type: 'PROCESS-NAME-REGEX', value, policy: 'DIRECT', extra: [] });
    });

    it('preserves saved regex payloads with a comma and literal hash', () => {
        const rule = 'PROCESS-NAME-REGEX,^curl,work #tag$,DIRECT';
        expect(parseRuleLine(rule)).toEqual({ type: 'PROCESS-NAME-REGEX', value: '^curl,work #tag$', policy: 'DIRECT', extra: [] });
        expect(() => stripRuleComment(rule)).toThrow('explicit quoted YAML');
        expect(stripRuleComment('PROCESS-NAME-REGEX,^curl$,DIRECT # note, more')).toBe('PROCESS-NAME-REGEX,^curl$,DIRECT');
        expect(() => stripRuleComment('PROCESS-NAME-REGEX,^curl$,Work # note, more')).toThrow('explicit quoted YAML');
    });

    it.each(['no-resolve', 'src', 'no-resolve,src'])('keeps standalone regex options after its policy: %s', (options) => {
        const rule = `DOMAIN-REGEX,^a,b{1,3}$,DIRECT,${options}`;
        const parsed = parseRuleLine(rule);
        expect(parsed).toEqual({ type: 'DOMAIN-REGEX', value: '^a,b{1,3}$', policy: 'DIRECT', extra: options.split(',') });
        expect(buildRuleLine(parsed.type, parsed.value, 'Work', parsed.extra)).toBe(`DOMAIN-REGEX,^a,b{1,3}$,Work,${options}`);
    });

    it('does not enter regex mode for a provider or policy field', () => {
        const raw = 'RULE-SET,work-REGEX,Team[,no-resolve';
        const parsed = parseRuleLine(raw);
        expect(parsed).toEqual({ type: 'RULE-SET', value: 'work-REGEX', policy: 'Team[', extra: ['no-resolve'] });
        expect(buildRuleLine(parsed.type, parsed.value, 'DIRECT', parsed.extra)).toBe('RULE-SET,work-REGEX,DIRECT,no-resolve');
        const condition = '((RULE-SET,work-REGEX),(PROCESS-NAME,[app))';
        expect(parseRuleLine(`AND,${condition},Team[,no-resolve`))
            .toEqual({ type: 'AND', value: condition, policy: 'Team[', extra: ['no-resolve'] });
    });
});
