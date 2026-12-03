import { describe, it, expect, vi } from 'vitest';

vi.mock('../conn-rule.js', async () => {
    const actual = await vi.importActual('../conn-rule.js');
    return { runningRulesAgree: actual.runningRulesAgree };
});

const { buildActiveRuleGroups, activeRulesErrorKind } = await import('./active-rules.js');

const live = [
    { type: 'DomainSuffix', payload: 'openai.com', proxy: 'OpenAI' },
    { type: 'DomainSuffix', payload: 'example.com', proxy: 'DIRECT' },
    { type: 'Match', payload: '', proxy: 'Proxy' },
];
const staged = ['DOMAIN-SUFFIX,openai.com,OpenAI', 'DOMAIN-SUFFIX,example.com,DIRECT', 'MATCH,Proxy'];
const groups = [{ group_id: 'ai.prism.yaml', label: 'ai', enabled: true, rules: [{ raw: 'DOMAIN-SUFFIX,openai.com,{{proxy}}', index: 0 }] }];

describe('active rules from the core', () => {
    it('lists every rule the core runs, the library ones under their file', () => {
        const out = buildActiveRuleGroups({ activeRules: live, rules: staged, groups, annotationsConfirmed: true }, 'Profile');
        expect(out.map((g) => [g.label, g.source, g.rules.map((r) => r.index)])).toEqual([
            ['ai', 'library', [0]],
            ['Profile', 'runtime', [1, 2]],
        ]);
        expect(out[1].rules[0].raw).toBe('DOMAIN-SUFFIX,example.com,DIRECT');
    });

    it('shows the core rules without file labels when annotations are not confirmed', () => {
        const out = buildActiveRuleGroups({ activeRules: live, rules: staged, groups, annotationsConfirmed: false }, 'Profile');
        expect(out).toHaveLength(1);
        expect(out[0].rules).toHaveLength(3);
    });

    it('falls back to the core\'s own wording when the staged config differs', () => {
        const out = buildActiveRuleGroups({ activeRules: live, rules: ['DOMAIN,other.com,DIRECT'], groups, annotationsConfirmed: true }, 'Profile');
        expect(out).toHaveLength(1);
        expect(out[0].rules[0].raw).toBe('DomainSuffix,openai.com,OpenAI');
    });

    it('is empty only when the core runs no rules', () => {
        expect(buildActiveRuleGroups({ activeRules: [] }, 'Profile')).toEqual([]);
        expect(buildActiveRuleGroups(null, 'Profile')).toEqual([]);
    });

    it('tells a stopped core from a reload, restart-required, and other failures', () => {
        expect(activeRulesErrorKind('Core is stopped')).toBe('stopped');
        expect(activeRulesErrorKind('Confirmed rule details are unavailable')).toBe('error');
        expect(activeRulesErrorKind('Rule details unavailable during a core start or configuration reload')).toBe('busy');
        expect(activeRulesErrorKind('Runtime state is unconfirmed until the core is restarted')).toBe('restart');
        expect(activeRulesErrorKind('Active rule details unavailable: timeout')).toBe('error');
    });
});
