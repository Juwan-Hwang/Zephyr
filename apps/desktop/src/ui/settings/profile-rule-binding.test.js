import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { yaml } from '../../test/yaml.js';
import { readRuleBinding, setRuleBinding, hasPatternRuleBinding, classifyRuleBinding } from './profile-rule-binding.js';
import { loadPrismYaml } from '../rule-library/yaml-schema.js';

describe('subscription rule bindings', () => {
    beforeEach(() => vi.stubGlobal('jsyaml', yaml));
    afterEach(() => vi.unstubAllGlobals());

    it.each([
        '__when__: { profile: [Home], os: windows }',
        '__when__:\n  os: windows\n  profile:\n    - Home',
        '__when__:\n  profile: Home\n  os: windows',
        '__when__: {\n  profile: [Home],\n  os: windows\n}',
        '__when__:\n  {profile: [Home], os: windows}',
        '__when__: # condition\n  # before flow\n  {profile: [Home],\n   os: windows}',
    ])('updates the parsed condition and preserves the rule text: %s', (condition) => {
        const rules = '# keep rules\nrules:\n  $prepend: ["DOMAIN,a.com,DIRECT"] # note\n';
        const content = condition + '\n' + rules;
        expect(readRuleBinding(content, 'Home')).toBe(true);
        expect(readRuleBinding(content, 'Work')).toBe(false);
        const enabled = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(yaml.load(enabled).__when__).toEqual({ os: 'windows', profile: ['Home', 'Work'] });
        expect(enabled).toContain(rules);
        const disabled = setRuleBinding(enabled, 'Home', false, ['Home', 'Work']);
        expect(readRuleBinding(disabled, 'Home')).toBe(false);
        expect(readRuleBinding(disabled, 'Work')).toBe(true);
        expect(yaml.load(disabled).__when__.os).toBe('windows');
    });

    it('quotes profile names and touches only the top-level condition', () => {
        const content = 'other:\n  profile: Untouched\n__when__: {profile: [Home]}\nrules: []\n';
        const changed = setRuleBinding(content, 'Work, #1', true, ['Home', 'Work, #1']);
        expect(yaml.load(changed)).toEqual({ other: { profile: 'Untouched' }, __when__: { profile: ['Home', 'Work, #1'] }, rules: [] });
    });

    it.each(['\n', '\r'])('refuses a flow-condition edit that would lose an inline comment: %j', (newline) => {
        const condition = ['__when__: {', 'profile: [Home],', 'os: windows # ignored }', '}'].join(newline);
        const rules = ['rules:', '  $append: ["MATCH,DIRECT"] # keep', ''].join(newline);
        expect(() => setRuleBinding(condition + newline + rules, 'Work', true, ['Home', 'Work'])).toThrow('YAML editor');
    });

    it.each([
        '__when__:\n  {profile: [Home],\n   os: windows # keep\n  }\nrules: []\n',
        'defaults: &defaults {os: windows}\n__when__:\n  {<<: *defaults, profile: [Home]}\nrules: []\n',
    ])('keeps multiline flow comments and merges for the YAML editor: %s', (source) => {
        expect(() => setRuleBinding(source, 'Work', true, ['Home', 'Work'])).toThrow('YAML editor');
    });

    it.each([
        ["Lobby 'North", "Lobby 'North"],
        ['Lobby "North', 'Lobby "North'],
        ['"Lobby } North"', 'Lobby } North'],
        ["'Lobby } North'", 'Lobby } North'],
        ['!!str "Lobby } North"', 'Lobby } North'],
    ])('distinguishes quoted nodes from quote characters in a plain scalar: %s', (source, ssid) => {
        const rules = 'rules:\n  $append: ["MATCH,DIRECT"] # keep\n';
        const original = `__when__: {\nssid: ${source},\nprofile: [Home]\n}\n${rules}`;
        const changed = setRuleBinding(original, 'Work', true, ['Home', 'Work']);
        expect(yaml.load(changed).__when__).toEqual({ ssid, profile: ['Home', 'Work'] });
        expect(changed.endsWith(rules)).toBe(true);
    });

    it('supports adjacent quoted keys and values in a flow condition', () => {
        const content = '__when__: {"ssid":"Lobby } North","profile":[Home]}\nrules: []\n';
        expect(yaml.load(setRuleBinding(content, 'Work', true, ['Home', 'Work'])).__when__)
            .toEqual({ ssid: 'Lobby } North', profile: ['Home', 'Work'] });
    });

    it.each(['\n', '\r\n'])('preserves a comment on the condition header: %j', (newline) => {
        const original = ['__when__: # Office Wi-Fi only', '  profile: [Home]', '  # condition note', '  os: windows', 'rules: []', ''].join(newline);
        const changed = setRuleBinding(original, 'Work', true, ['Home', 'Work']);
        expect(changed).toContain('# Office Wi-Fi only' + newline);
        expect(changed).toContain('  # condition note' + newline);
        expect(yaml.load(changed)).toEqual({ __when__: { profile: ['Home', 'Work'], os: 'windows' }, rules: [] });
    });

    it('preserves an anchored block header and unchanged inline comments', () => {
        const content = '__when__: &office # Office condition\n  profile: [Home]\n  os: windows # Office only\nrules: []\n';
        const changed = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(changed).toContain('__when__: &office # Office condition\n');
        expect(changed).toContain('  os: windows # Office only\n');
        expect(loadPrismYaml(changed).__when__.profile).toEqual(['Home', 'Work']);
    });

    it('keeps braces in a block header comment out of flow-mapping detection', () => {
        const content = '__when__: # note: {\n  profile: [Home]\nrules: []\n';
        const changed = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(changed).toContain('# note: {');
        expect(yaml.load(changed)).toEqual({ __when__: { profile: ['Home', 'Work'] }, rules: [] });
    });

    it.each(['"\\u005f_when__"', '"__when\\x5f\\x5f"'])('updates the decoded condition key %s', (key) => {
        const content = `${key}: # note: {\n  profile: [Home]\nrules: []\n`;
        expect(readRuleBinding(content, 'Home')).toBe(true);
        const changed = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(yaml.load(changed).__when__.profile).toEqual(['Home', 'Work']);
        expect(changed).toContain('# note: {');
    });

    it.each(['!custom plain', '!custom [one, two]', '!custom {key: value}', '!<tag:example.com,2026:custom> {key: value}'])('preserves an unrelated custom tag while changing a binding: %s', (tagged) => {
        const tail = `other: ${tagged}\nrules: []\n`;
        const content = '__when__: {profile: [Home]}\n' + tail;
        expect(readRuleBinding(content, 'Home')).toBe(true);
        const changed = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(readRuleBinding(changed, 'Work')).toBe(true);
        expect(changed.endsWith(tail)).toBe(true);
    });

    it('does not silently remove a custom tag from the condition being rewritten', () => {
        expect(() => setRuleBinding('__when__: {profile: [Home], ssid: !custom Office}\nrules: []', 'Work', true, ['Home', 'Work']))
            .toThrow('tagged profile conditions');
    });

    it.each([
        '__when__: {<<: !custom {profile: Work}}\nrules: []',
        'defaults: &condition !custom {profile: Work}\n__when__: {<<: *condition}\nrules: []',
    ])('rejects tagged merge conditions before their marker can be flattened: %s', (content) => {
        expect(() => readRuleBinding(content, 'Home')).toThrow('tagged profile conditions');
        expect(() => setRuleBinding(content, 'Home', true, ['Home', 'Work'])).toThrow('tagged profile conditions');
    });

    it.each(['\n', '\r\n'])('preserves a flow condition closing comment: %j', (newline) => {
        const content = ['__when__: {profile: [Home]} # Office only', 'rules: []', ''].join(newline);
        const changed = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(changed).toContain('# Office only' + newline);
        expect(yaml.load(changed).__when__.profile).toEqual(['Home', 'Work']);
        const merged = 'defaults: &d {profile: [Home]}\n__when__: {<<: *d}\nrules: []';
        expect(() => setRuleBinding(merged, 'Work', true, ['Home', 'Work'])).toThrow('YAML editor');
    });

    it.each(['{<<: *d}', '\n  <<: *d\n', '*d'])('refuses to flatten inherited conditions: %s', (condition) => {
        const content = `defaults: &d {profile: [Home], os: windows}\n__when__: ${condition}\nrules: []\n`;
        expect(() => setRuleBinding(content, 'Work', true, ['Home', 'Work'])).toThrow('YAML editor');
    });

    it('classifies disabled patterns and global conditions independently from the checked state', () => {
        expect(classifyRuleBinding('__when__: {enabled: false, profile: ["Home*"]}\nrules: []', 'Home'))
            .toEqual({ checked: false, patterned: true, global: false });
        expect(classifyRuleBinding('__when__: {profile: ["Home*"]}\nrules: []', 'Home'))
            .toEqual({ checked: null, patterned: true, global: false });
        expect(classifyRuleBinding('rules: []', 'Home')).toEqual({ checked: true, patterned: false, global: true });
    });

    it.each(['2026-11-28', '"2026-11-28"'])('reads date-like profile names as strings: %s', (profile) => {
        const content = `__when__:\n  profile: ${profile}\nrules: []\n`;
        expect(readRuleBinding(content, '2026-11-28')).toBe(true);
        const changed = setRuleBinding(content, 'Work', true, ['2026-11-28', 'Work']);
        expect(yaml.load(changed).__when__.profile).toEqual(['2026-11-28', 'Work']);
        expect(() => readRuleBinding('__when__: {profile: true}\nrules: []\n', 'true')).toThrow('Invalid profile');
    });

    it('preserves date-like unrelated condition values when changing profile membership', () => {
        const content = '__when__:\n  profile: [Home]\n  ssid: 2026-11-28\n  os: windows\nrules: []\n';
        const changed = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(changed).toContain('  ssid: 2026-11-28\n');
        expect(loadPrismYaml(changed).__when__).toEqual({ profile: ['Home', 'Work'], ssid: '2026-11-28', os: 'windows' });
    });

    it.each(['  profile: [Home]\n', '  profile:\n  - Home\n'])('keeps unchanged block conditions and their inline comments verbatim: %s', (profile) => {
        const condition = '  os: windows # Office machine\n  ssid: "Office # 1" # trusted network\n';
        const content = `__when__:\n${profile}${condition}rules: []\n`;
        const changed = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(changed).toContain(condition);
        expect(yaml.load(changed).__when__).toEqual({ profile: ['Home', 'Work'], os: 'windows', ssid: 'Office # 1' });
    });

    it.each(['profile', '"profile"'])('updates an explicit condition key without duplicating %s', (key) => {
        const source = `__when__:\n  ? ${key}\n  : [Home]\n  os: windows # keep\nrules: []\n`;
        const changed = setRuleBinding(source, 'Work', true, ['Home', 'Work']);
        expect(loadPrismYaml(changed).__when__).toEqual({ profile: ['Home', 'Work'], os: 'windows' });
        expect(changed).toContain('  os: windows # keep\n');
    });

    it.each([2, 4])('replaces only the condition at an indented root (%i spaces)', (spaces) => {
        const indent = ' '.repeat(spaces);
        const prefix = `${indent}other:\n${indent}  __when__: untouched\n`;
        const suffix = `${indent}rules:\n${indent}  - MATCH,DIRECT # keep\n`;
        const content = `${prefix}${indent}__when__:\n${indent}  profile: [Home]\n${suffix}`;
        const changed = setRuleBinding(content, 'Work', true, ['Home', 'Work']);
        expect(yaml.load(changed).__when__.profile).toEqual(['Home', 'Work']);
        expect(changed.startsWith(prefix)).toBe(true);
        expect(changed.endsWith(suffix)).toBe(true);
    });

    it('inserts a condition at the existing root indentation after a document marker', () => {
        const content = '---\n  rules: []\n';
        const changed = setRuleBinding(content, 'Home', false, ['Home', 'Work']);
        expect(changed.startsWith('---\n  __when__:\n')).toBe(true);
        expect(changed.endsWith('  rules: []\n')).toBe(true);
        expect(yaml.load(changed)).toEqual({ __when__: { profile: ['Work'] }, rules: [] });
    });

    it('removes global applicability for one profile and can re-enable a disabled condition', () => {
        const original = '__when__: { os: windows }\nrules: []\n';
        expect(readRuleBinding(original, 'Home')).toBe(true);
        const excluded = setRuleBinding(original, 'Home', false, ['Home', 'Work']);
        expect(readRuleBinding(excluded, 'Home')).toBe(false);
        expect(readRuleBinding(excluded, 'Work')).toBe(true);
        const disabled = setRuleBinding(excluded, 'Work', false, ['Home', 'Work']);
        expect(yaml.load(disabled).__when__.enabled).toBe(false);
        expect(readRuleBinding(setRuleBinding(disabled, 'Home', true, ['Home', 'Work']), 'Home')).toBe(true);
    });

    it('rejects edits to an unsupported root while allowing an unchanged binding', () => {
        const unchanged = '{__when__: {profile: [Home]}, rules: []}';
        expect(setRuleBinding(unchanged, 'Home', true, ['Home', 'Work'])).toBe(unchanged);
        expect(() => setRuleBinding('{__when__: {profile: [Home]}, rules: []}', 'Work', true, ['Home', 'Work'])).toThrow('YAML editor');
        expect(() => setRuleBinding('__when__: {profile: [true]}\nrules: []', 'Work', true, ['Work'])).toThrow('Invalid profile');
    });

    it.each(['!!binary SGVsbG8=', '[Home]', 'false', '2026-11-29'])('rejects a non-mapping condition: %s', (condition) => {
        const content = `__when__: ${condition}\nrules: []\n`;
        expect(() => readRuleBinding(content, 'Home')).toThrow('Invalid __when__');
        expect(() => setRuleBinding(content, 'Home', false, ['Home', 'Work'])).toThrow('Invalid __when__');
    });

    it.each(['rules: []\n', '__when__: null\nrules: []\n'])('accepts missing and null conditions: %s', (content) => {
        expect(readRuleBinding(content, 'Home')).toBe(true);
        expect(readRuleBinding(setRuleBinding(content, 'Home', false, ['Home', 'Work']), 'Home')).toBe(false);
    });

    it('requires enumeration only when excluding one profile from a global rule', () => {
        expect(() => setRuleBinding('rules: []\n', 'Work', false, null)).toThrow('Could not list profiles');
        const explicit = '__when__: {profile: [Home, Work]}\nrules: []\n';
        const changed = setRuleBinding(explicit, 'Work', false, null);
        expect(readRuleBinding(changed, 'Home')).toBe(true);
        expect(readRuleBinding(changed, 'Work')).toBe(false);
    });

    it('updates an explicit profile value continued after a bare colon', () => {
        const content = '__when__:\n  ? profile\n  :\n    - Home\n  os: windows # keep\nrules: []\n';
        const changed = setRuleBinding(content, 'Work', true, null);
        expect(readRuleBinding(changed, 'Home')).toBe(true);
        expect(readRuleBinding(changed, 'Work')).toBe(true);
        expect(changed).toContain('  os: windows # keep');
    });

    it('re-enables only the selected profile from a disabled condition', () => {
        const original = '__when__: {enabled: false, profile: [Home, Work]}\nrules: []\n';
        const changed = setRuleBinding(original, 'Work', true, ['Home', 'Work']);
        expect(readRuleBinding(changed, 'Work')).toBe(true);
        expect(readRuleBinding(changed, 'Home')).toBe(false);
    });

    it('reads across unindented condition comments and keeps surrounding notes', () => {
        const original = '# before\n__when__:\n# condition note\n  profile: [Home]\n# rules note\nrules: []\n';
        const changed = setRuleBinding(original, 'Work', true, ['Home', 'Work']);
        expect(yaml.load(changed).__when__.profile).toEqual(['Home', 'Work']);
        expect(changed).toContain('# before\n');
        expect(changed).toContain('# condition note\n');
        expect(changed).toContain('# rules note\nrules: []\n');
    });

    it.each(['---\n', '# document\n--- # rules\n', '%YAML 1.2\n---\n'])('adds a binding after its document preamble: %s', (prefix) => {
        const original = prefix + 'rules: []\n';
        const changed = setRuleBinding(original, 'Home', false, ['Home', 'Work']);
        expect(changed.startsWith(prefix)).toBe(true);
        expect(yaml.load(changed)).toEqual({ __when__: { profile: ['Work'] }, rules: [] });
    });

    it.each(['__when__', '"__when__"', "'__when__'"])('keeps rules and mixed line endings around %s', (key) => {
        const rules = 'rules:\r\n  - MATCH,DIRECT\r\nother: value\n';
        const original = `# leading\r\n${key}: { profile: [Home] }\n${rules}`;
        const changed = setRuleBinding(original, 'Work', true, ['Home', 'Work']);
        expect(changed.startsWith('# leading\r\n')).toBe(true);
        expect(changed.endsWith(rules)).toBe(true);
        expect(yaml.load(changed)).toEqual({ __when__: { profile: ['Home', 'Work'] }, rules: ['MATCH,DIRECT'], other: 'value' });
    });

    it('keeps the BOM at the beginning when adding a condition', () => {
        const original = '\uFEFFrules:\n  - MATCH,DIRECT\n';
        const changed = setRuleBinding(original, 'Home', false, ['Home', 'Work']);
        expect(changed.startsWith('\uFEFF')).toBe(true);
        expect(changed.indexOf('\uFEFF', 1)).toBe(-1);
        expect(yaml.load(changed)).toEqual({ __when__: { profile: ['Work'] }, rules: ['MATCH,DIRECT'] });
    });

    it.each(['---', '--- # empty', '---\n', '---\r\n'])('adds a binding after an empty document marker: %j', (original) => {
        const changed = setRuleBinding(original, 'Home', false, ['Home', 'Work']);
        const newline = original.includes('\r\n') ? '\r\n' : '\n';
        expect(changed.startsWith(original.replace(/[\r\n]+$/, '') + newline + '__when__:')).toBe(true);
        expect(yaml.load(changed)).toEqual({ __when__: { profile: ['Work'] } });
    });

    it('distinguishes plain profile names by case', () => {
        const original = '__when__: { profile: [Home] }\nrules: []\n';
        expect(readRuleBinding(original, 'home')).toBe(false);
        const changed = setRuleBinding(original, 'home', true, ['Home', 'home']);
        expect(yaml.load(changed).__when__.profile).toEqual(['Home', 'home']);
        expect(readRuleBinding(setRuleBinding(changed, 'home', false, ['Home', 'home']), 'Home')).toBe(true);
    });

    it('updates a binding without the modern Object.hasOwn API', () => {
        const unavailable = vi.spyOn(Object, 'hasOwn').mockImplementation(() => { throw new Error('Object.hasOwn unavailable'); });
        let result;
        try { result = setRuleBinding('__when__: {profile: [Home]}\nrules: []\n', 'Work', true, ['Home', 'Work']); }
        finally { unavailable.mockRestore(); }
        expect(yaml.load(result).__when__.profile).toEqual(['Home', 'Work']);
    });

    it.each(['Home*', 'Home?', '/^Home[A-Z]+$/'])('leaves compiler pattern %s for the YAML editor', (pattern) => {
        const content = yaml.dump({ __when__: { profile: [pattern] }, rules: [] });
        expect(hasPatternRuleBinding(content)).toBe(true);
        expect(readRuleBinding(content, 'HomeOffice')).toBeNull();
        expect(() => setRuleBinding(content, 'HomeOffice', false, ['HomeOffice', 'Work'])).toThrow('PROFILE_BINDING_PATTERN:');
        const disabled = yaml.dump({ __when__: { enabled: false, profile: [pattern] }, rules: [] });
        expect(readRuleBinding(disabled, 'HomeOffice')).toBe(false);
        expect(() => setRuleBinding(disabled, 'HomeOffice', true, ['HomeOffice'])).toThrow('PROFILE_BINDING_PATTERN:');
    });
});
