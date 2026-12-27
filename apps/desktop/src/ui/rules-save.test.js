import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));

const run = { session: 'current', instance: 2, apply: 1 };
const api = {
    bundledWriteRun: () => run,
    invoke: vi.fn(),
    closeAllConnections: vi.fn(async () => {}),
    coreReplacements: vi.fn(() => 0),
};
vi.mock('../api.js', () => api);
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('./dropdown.js', () => ({ initCustomDropdown: vi.fn(() => ({ setValue: vi.fn() })) }));
vi.mock('../rules.js', () => ({ fetchAndConvertSRRules: vi.fn() }));
vi.mock('./advanced.js', () => ({
    getActiveConfigContent: vi.fn(async () => ({ configName: 'a.yaml', content: 'rules' })),
}));
vi.mock('./prism.js', () => ({
    validateConfig: vi.fn(async () => true),
    isPrismRule: vi.fn(async () => false),
}));

/** @type {any} */ let showNotification;
/** @type {any} */ let getActiveConfigContent;
/** @type {any} */ let validateConfig;
/** @type {any} */ let initRulesPage;
/** @type {any} */ let PROFILE_CHANGED_MEANWHILE;
/** A fresh rules module (and its mocks) for each test: its state, such as
 * rules a partial save left unsaved, must not carry into the next one. */
async function freshModules() {
    vi.resetModules();
    ({ showNotification } = await import('./notifications.js'));
    ({ getActiveConfigContent } = await import('./advanced.js'));
    ({ validateConfig } = await import('./prism.js'));
    ({ initRulesPage, PROFILE_CHANGED_MEANWHILE } = await import('./rules.js'));
}

/** The run config `read_config` answers with. */
let runningConfig = { rules: ['DOMAIN,a.example.com,DIRECT'] };
const SAVED = { files_saved: true, profile_saved: true, hot_reload_success: true, message: 'ok' };

/** Rules page with one saved rule, then one more added and saved. */
async function addRuleAndSave(updateResult) {
    api.invoke.mockImplementation(async (cmd) => {
        if (cmd === 'update_config') return updateResult;
        if (cmd === 'get_settings') return { last_config: 'a.yaml' };
        if (cmd === 'read_config') return runningConfig;
        return 'rules';
    });
    await initRulesPage();

    const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
    /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'b.example.com';
    document.getElementById('confirm-add-rule-btn')?.click();
    expect(save.classList.contains('hidden')).toBe(false);

    save.click();
    await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
    return save;
}

/** Add one rule and press Save with `invoke` answering as `answer` does. */
async function saveWith(answer) {
    api.invoke.mockImplementation(answer);
    await initRulesPage();
    const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
    /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'b.example.com';
    document.getElementById('confirm-add-rule-btn')?.click();
    save.click();
    await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
    return save;
}

describe('saving rules', () => {
    beforeEach(async () => {
        vi.clearAllMocks();
        await freshModules();
        vi.mocked(getActiveConfigContent).mockReset().mockResolvedValue({ configName: 'a.yaml', content: 'rules' });
        vi.mocked(validateConfig).mockImplementation(async () => true);
        runningConfig = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        globalThis.jsyaml = {
            load: () => ({ rules: ['DOMAIN,a.example.com,DIRECT'] }),
            dump: (v) => JSON.stringify(v),
        };
        document.body.innerHTML = `
            <div id="rules-list"></div>
            <div id="add-rule-form" class="hidden"></div>
            <select id="new-rule-type"><option value="DOMAIN" selected>DOMAIN</option></select>
            <input id="new-rule-value">
            <select id="new-rule-policy"><option value="DIRECT" selected>DIRECT</option></select>
            <button id="confirm-add-rule-btn"></button>
            <button id="save-rules-btn" class="hidden"></button>`;
    });
    afterEach(() => {
        delete globalThis.jsyaml;
        document.body.innerHTML = '';
    });

    it('hides Save once the profile took the rules', async () => {
        const save = await addRuleAndSave({
            files_saved: true, run_config_saved: true, profile_saved: true, hot_reload_success: true, message: 'ok',
        });
        expect(save.classList.contains('hidden')).toBe(true);
        expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'success');
    });

    it('validates the whole running config with the new rules, not the rules alone', async () => {
        // The running config: the profile with its overrides (a group one adds).
        runningConfig = {
            'proxy-groups': [{ name: 'Example', type: 'select', proxies: ['DIRECT'] }],
            rules: ['DOMAIN,a.example.com,DIRECT'],
        };
        await addRuleAndSave({
            files_saved: true, run_config_saved: true, profile_saved: true, hot_reload_success: true, message: 'ok',
        });
        const checked = JSON.parse(vi.mocked(validateConfig).mock.calls[0][0]);
        expect(checked['proxy-groups']).toEqual([{ name: 'Example', type: 'select', proxies: ['DIRECT'] }]);
        expect(checked.rules).toEqual(['DOMAIN,b.example.com,DIRECT', 'DOMAIN,a.example.com,DIRECT']);
    });

    it('does not save rules the core rejects in a profile it otherwise accepts', async () => {
        // The running config with the new rules fails the check; as it runs, it passes.
        vi.mocked(validateConfig).mockImplementation(async (config) => config === JSON.stringify(runningConfig));
        const save = await addRuleAndSave({
            files_saved: true, run_config_saved: true, profile_saved: true, hot_reload_success: true, message: 'ok',
        });
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(false);
        expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('rejected'), 'error');
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it('does not save rules that pass with the overrides but fail the profile the next start checks', async () => {
        // An override adds the group the new rule needs; the profile file has none.
        runningConfig = {
            'proxy-groups': [{ name: 'Example', type: 'select', proxies: ['DIRECT'] }],
            rules: ['DOMAIN,a.example.com,DIRECT'],
        };
        // Rejected: a config that has the new rule and no groups.
        vi.mocked(validateConfig).mockImplementation(async (config) => {
            const parsed = JSON.parse(config);
            return !(parsed.rules?.includes('DOMAIN,b.example.com,DIRECT') && !parsed['proxy-groups']);
        });
        const save = await addRuleAndSave(SAVED);
        expect(api.invoke).toHaveBeenCalledWith('read_config_file', { configPath: 'a.yaml' });
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(false);
        expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('rejected'), 'error');
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it('still saves when the profile fails the check without the new rules too', async () => {
        vi.mocked(validateConfig).mockImplementation(async () => false);
        await addRuleAndSave({
            files_saved: true, run_config_saved: true, profile_saved: true, hot_reload_success: true, message: 'ok',
        });
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(true);
        expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'success');
    });

    it('skips the running config\'s check, and still saves, when it cannot be read', async () => {
        await saveWith(async (cmd) => {
            if (cmd === 'update_config') return SAVED;
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config') throw new Error('no run config');
            return 'rules';
        });
        expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'success');
        // Only the profile, as the next start checks it, was checked.
        expect(validateConfig).toHaveBeenCalledTimes(1);
        expect(api.invoke).toHaveBeenCalledWith('update_config', expect.objectContaining({ expectProfile: 'a.yaml' }));
    });

    it('keeps Save available when only the run config was saved', async () => {
        const save = await addRuleAndSave({
            files_saved: false,
            run_config_saved: true,
            profile_saved: false,
            profile_error: 'profile is read-only',
            hot_reload_success: true,
            message: 'Rules are live but the profile was not saved',
        });
        expect(showNotification).toHaveBeenCalledWith('Rules are live but the profile was not saved', 'warning');
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it.each([false, true])('keeps the draft available for retry after an incomplete save (unconfirmed=%s)', async (unconfirmed) => {
        await addRuleAndSave({
            files_saved: false, run_config_saved: true, profile_saved: false,
            hot_reload_success: !unconfirmed, reload_unconfirmed: unconfirmed,
            message: 'The profile was not saved',
        });
        expect(showNotification).toHaveBeenCalledWith('The profile was not saved', 'warning');
        if (unconfirmed) expect(api.closeAllConnections).not.toHaveBeenCalled();
        // Read again: the profile file still has only the old rule.
        await initRulesPage();
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        expect(save.classList.contains('hidden')).toBe(false);
        expect(document.getElementById('rules-list')?.textContent).toContain('b.example.com');
        // A full save afterwards clears it.
        vi.mocked(showNotification).mockClear();
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_config') return { ...SAVED, run_config_saved: true };
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config') return runningConfig;
            return 'rules';
        });
        save.click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        await initRulesPage();
        expect(save.classList.contains('hidden')).toBe(true);
    });

    it.each([false, true])('keeps edits made before reopening an unchanged incomplete save (profileSaved=%s)', async (profileSaved) => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        await saveWith(async (command, args) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'update_config') {
                if (profileSaved) profile = { rules: args.patch.rules };
                return { files_saved: profileSaved, profile_saved: profileSaved, run_config_saved: true,
                    hot_reload_success: false, reload_unconfirmed: true };
            }
            return JSON.stringify(profile);
        });
        document.getElementById('new-rule-value').value = 'c.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        await initRulesPage();
        await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).toContain('c.example.com'));
        expect(document.getElementById('rules-list').textContent).toContain('b.example.com');
        expect(document.getElementById('save-rules-btn').classList.contains('hidden')).toBe(false);
    });

    it.each([false, true])('does not restore or retry an obsolete unconfirmed snapshot after another profile edit (reread=%s)', async (reread) => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let writes = 0;
        globalThis.jsyaml = { load: (text) => JSON.parse(text), dump: (value) => JSON.stringify(value) };
        const save = await saveWith(async (command, args) => {
            if (command === 'update_config') {
                writes++;
                profile = { rules: args.patch.rules };
                return { files_saved: true, profile_saved: true, hot_reload_success: false, reload_unconfirmed: true, message: 'Not confirmed' };
            }
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            return JSON.stringify(profile);
        });
        profile = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
        if (reread) await initRulesPage();
        else {
            vi.mocked(showNotification).mockClear();
            save.click();
            await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('profile rules changed'), 'warning'));
        }
        await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).toContain('newer.example.com'));
        expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com');
        expect(writes).toBe(1);
    });

    it.each([false, true])('keeps a detected retry conflict blocked when replacement load fails (laterEdit=%s)', async (laterEdit) => {
        const save = await addRuleAndSave({ files_saved: false, profile_saved: false, hot_reload_success: false, reload_unconfirmed: true, message: 'Not confirmed' });
        let profile = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
        globalThis.jsyaml = { load: (text) => text === 'rules' ? profile : JSON.parse(text), dump: (value) => JSON.stringify(value) };
        const previous = api.invoke.getMockImplementation();
        let profileReads = 0;
        api.invoke.mockImplementation(async (command, args) => {
            if (command !== 'read_config_file') return previous(command, args);
            // The save sees a conflict; its subsequent reconciliation read
            // fails both directly and through the fallback below.
            if (++profileReads === 2) throw new Error('Direct profile read failed');
            return JSON.stringify(profile);
        });
        getActiveConfigContent.mockRejectedValueOnce(new Error('Read failed'));
        showNotification.mockClear();
        save.click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('profile rules changed'), 'warning'));
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        expect(profileReads).toBe(2);
        expect(getActiveConfigContent).toHaveBeenCalledOnce();
        expect(document.getElementById('rules-list').textContent).toContain('b.example.com');
        const writes = api.invoke.mock.calls.filter(([command]) => command === 'update_config').length;
        // Even a later return to the old baseline cannot clear the known
        // conflict through the write path: the draft must be replaced by a read.
        profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        if (laterEdit) {
            document.getElementById('new-rule-value').value = 'c.example.com';
            document.getElementById('confirm-add-rule-btn').click();
        }
        save.click();
        await vi.waitFor(() => expect(profileReads).toBe(3));
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        expect(save.classList.contains('hidden')).toBe(!laterEdit);
        expect(api.invoke.mock.calls.filter(([command]) => command === 'update_config')).toHaveLength(writes);
        if (laterEdit) {
            expect(document.getElementById('rules-list').textContent).toContain('c.example.com');
            expect(document.getElementById('rules-list').textContent).toContain('b.example.com');
        } else expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com');
    });

    it.each([false, true])('keeps concurrent edits only while the pending file baseline still matches (changed=%s)', async (changed) => {
        await addRuleAndSave({ files_saved: false, profile_saved: false, hot_reload_success: false, reload_unconfirmed: true, message: 'Not confirmed' });
        const previous = api.invoke.getMockImplementation();
        let finish;
        api.invoke.mockImplementation(async (command, args) => command === 'read_config_file'
            ? new Promise((resolve) => { finish = resolve; }) : previous(command, args));
        globalThis.jsyaml = { load: (text) => JSON.parse(text), dump: (value) => JSON.stringify(value) };
        const load = initRulesPage();
        await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
        document.getElementById('new-rule-value').value = 'concurrent.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        finish(JSON.stringify({ rules: [`DOMAIN,${changed ? 'newer' : 'a'}.example.com,DIRECT`] }));
        await load;
        await vi.waitFor(() => expect(document.getElementById('rules-list').textContent.includes('concurrent.example.com')).toBe(!changed));
        expect(document.getElementById('rules-list').textContent.includes('b.example.com')).toBe(!changed);
        expect(document.getElementById('save-rules-btn').classList.contains('hidden')).toBe(changed);
    });

    it.each([false, true])('distinguishes an active retry write from an external file while preserving concurrent edits (external=%s)', async (external) => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let writes = 0;
        let finishSave;
        let finishRead;
        let holdRead = false;
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        const save = await saveWith(async (command, args) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file' && holdRead) return new Promise((resolve) => { finishRead = resolve; });
            if (command === 'update_config') {
                if (++writes === 1) return { files_saved: false, profile_saved: false, hot_reload_success: true };
                profile = { rules: args.patch.rules };
                return new Promise((resolve) => { finishSave = resolve; });
            }
            return JSON.stringify(profile);
        });
        save.click();
        await vi.waitFor(() => expect(finishSave).toBeTypeOf('function'));
        holdRead = true;
        const read = initRulesPage();
        await vi.waitFor(() => expect(finishRead).toBeTypeOf('function'));
        document.getElementById('new-rule-value').value = 'c.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        if (external) profile = { rules: ['DOMAIN,external.example.com,DIRECT'] };
        finishRead(JSON.stringify(profile));
        await read;
        const visible = document.getElementById('rules-list');
        await vi.waitFor(() => expect(visible.textContent.includes('c.example.com')).toBe(!external));
        if (!external) expect(visible.textContent).toContain('b.example.com');
        else expect(visible.textContent).toContain('external.example.com');
        finishSave({ files_saved: true, profile_saved: true, hot_reload_success: false, reload_unconfirmed: true });
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        expect(visible.textContent.includes('c.example.com')).toBe(!external);
        expect(writes).toBe(2);
    });

    it.each([false, true])('retains edits after a save dispatched to a replacement core (unconfirmed=%s)', async (unconfirmed) => {
        vi.mocked(validateConfig).mockImplementationOnce(async () => {
            api.coreReplacements.mockReturnValue(1);
            return true;
        });
        let finish;
        try {
            await addRuleAndSave({
                files_saved: false, run_config_saved: true, profile_saved: false,
                hot_reload_success: !unconfirmed, reload_unconfirmed: unconfirmed,
                message: 'The profile was not saved',
            });
            const previous = api.invoke.getMockImplementation();
            api.invoke.mockImplementation(async (command, args) => command === 'read_config_file'
                ? new Promise((resolve) => { finish = resolve; }) : previous(command, args));
            const load = initRulesPage();
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            document.getElementById('new-rule-value').value = 'concurrent.example.com';
            document.getElementById('confirm-add-rule-btn').click();
            finish('rules');
            await load;
            await vi.waitFor(() => {
                expect(document.getElementById('rules-list').textContent).toContain('concurrent.example.com');
                expect(document.getElementById('rules-list').textContent).toContain('b.example.com');
            });
            expect(document.getElementById('save-rules-btn').classList.contains('hidden')).toBe(false);
        } finally {
            finish?.('rules');
            api.coreReplacements.mockReturnValue(0);
        }
    });

    it('does not retain an old pending snapshot after the core is replaced during a reread', async () => {
        await addRuleAndSave({ files_saved: false, profile_saved: false, hot_reload_success: false, reload_unconfirmed: true, message: 'Not confirmed' });
        const previous = api.invoke.getMockImplementation();
        let finish;
        api.invoke.mockImplementation(async (command, args) => command === 'read_config_file' && !finish
            ? new Promise((resolve) => { finish = resolve; }) : previous(command, args));
        const load = initRulesPage();
        await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
        document.getElementById('new-rule-value').value = 'concurrent.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        api.coreReplacements.mockReturnValue(1);
        try {
            finish('rules');
            await load;
            expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com');
            expect(document.getElementById('rules-list').textContent).not.toContain('concurrent.example.com');
            expect(document.getElementById('save-rules-btn').classList.contains('hidden')).toBe(true);
        } finally { api.coreReplacements.mockReturnValue(0); }
    });

    it.each(['profile', 'core'])('reloads a rules read whose %s changed while its file was pending', async (change) => {
        let running = 'a.yaml';
        let finish;
        let held = false;
        globalThis.jsyaml = { load: (text) => JSON.parse(text), dump: (value) => JSON.stringify(value) };
        api.invoke.mockImplementation(async (command, args) => {
            if (command === 'get_settings') return { last_config: running };
            if (command === 'read_config_file' && held && !finish) return new Promise((resolve) => { finish = resolve; });
            const source = args?.configPath === 'b.yaml' ? 'profile-b' : held ? 'core-a' : 'initial-a';
            return JSON.stringify({ rules: [`DOMAIN,${source}.example.com,DIRECT`] });
        });
        try {
            await initRulesPage();
            held = true;
            const load = initRulesPage();
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            if (change === 'profile') running = 'b.yaml';
            else api.coreReplacements.mockReturnValue(1);
            finish(JSON.stringify({ rules: ['DOMAIN,stale.example.com,DIRECT'] }));
            await load;
            const expected = change === 'profile' ? 'profile-b' : 'core-a';
            await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).toContain(`${expected}.example.com`));
            expect(api.invoke).toHaveBeenCalledWith('read_config_file', { configPath: change === 'profile' ? 'b.yaml' : 'a.yaml' });
            expect(document.getElementById('rules-list').textContent).not.toContain('stale.example.com');
        } finally {
            finish?.(JSON.stringify({ rules: [] }));
            api.coreReplacements.mockReturnValue(0);
        }
    });

    it('retains the draft through failed identity revalidation and failed fallback identity reads', async () => {
        let unavailable = false;
        let held = false;
        let finish;
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') {
                if (unavailable) throw new Error('Identity unavailable');
                return { last_config: 'a.yaml' };
            }
            if (command === 'read_config_file' && held) return new Promise((resolve) => { finish = resolve; });
            return 'rules';
        });
        await initRulesPage();
        held = true;
        const read = initRulesPage();
        await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
        document.getElementById('new-rule-value').value = 'draft.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        unavailable = true;
        finish('rules');
        await read;
        // Both profile identity lookups fail; fallback file data still exists.
        await initRulesPage();
        await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).toContain('draft.example.com'));
        expect(document.getElementById('save-rules-btn').classList.contains('hidden')).toBe(false);
        showNotification.mockClear();
        document.getElementById('save-rules-btn').click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning'));
        expect(api.invoke.mock.calls.some(([command]) => command === 'update_config')).toBe(false);
    });

    it.each([1, 2])('stops a clean page read when identity lookup %i fails', async (failedRead) => {
        let identityReads = 0;
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') {
                if (++identityReads % 2 === failedRead % 2) throw new Error('Identity unavailable');
                return { last_config: 'a.yaml' };
            }
            return 'rules';
        });
        await initRulesPage();
        expect(identityReads).toBe(2);
        expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
    });

    it.each([false, true])('retains an ordinary dirty draft when its file is reread (changed=%s)', async (changed) => {
        let file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command) => command === 'get_settings' ? { last_config: 'a.yaml' }
            : command === 'read_config' ? runningConfig : JSON.stringify(file));
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'local.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        if (changed) file = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
        await initRulesPage();
        const draft = document.querySelector('#rules-conflict-draft textarea');
        if (changed) {
            expect(draft.value).toContain('local.example.com');
            expect(document.getElementById('rules-list').textContent).toContain('newer.example.com');
            expect(document.getElementById('rules-list').textContent).not.toContain('local.example.com');
        } else {
            expect(draft).toBeNull();
            expect(document.getElementById('rules-list').textContent).toContain('local.example.com');
        }
    });

    it('uses a newer committed confirmation when an older post-save confirmation fails', async () => {
        const original = ['DOMAIN,a.example.com,DIRECT'];
        const submitted = ['DOMAIN,b.example.com,DIRECT', ...original];
        let file = { rules: original };
        let completeSave;
        let rejectConfirmation;
        let confirmNext = false;
        let writes = 0;
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') {
                if (confirmNext) {
                    confirmNext = false;
                    return new Promise((_, reject) => { rejectConfirmation = reject; });
                }
                return JSON.stringify(file);
            }
            if (command === 'update_config') {
                if (++writes === 1) return new Promise((resolve) => { completeSave = resolve; });
                return SAVED;
            }
            return null;
        });
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn');
        save.click();
        try {
            await vi.waitFor(() => expect(completeSave).toBeTypeOf('function'));
            await initRulesPage();
            file = { rules: submitted };
            confirmNext = true;
            completeSave(SAVED);
            await vi.waitFor(() => expect(rejectConfirmation).toBeTypeOf('function'));
            await initRulesPage();
            rejectConfirmation(new Error('Older confirmation failed'));
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            expect(save.classList.contains('hidden')).toBe(true);
            document.getElementById('new-rule-value').value = 'c.example.com';
            document.getElementById('confirm-add-rule-btn').click();
            save.click();
            await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('update_config', expect.objectContaining({ expectRules: submitted })));
            await vi.waitFor(() => expect(save.disabled).toBe(false));
        } finally { completeSave?.(SAVED); rejectConfirmation?.(new Error('cleanup')); }
    });

    it('retains the original save baseline for edits preserved during a newer-file reread without a pending save', async () => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let finish;
        let held = false;
        globalThis.jsyaml = { load: (text) => JSON.parse(text), dump: (value) => JSON.stringify(value) };
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file' && held) return new Promise((resolve) => { finish = resolve; });
            if (command === 'update_config') return SAVED;
            return JSON.stringify(profile);
        });
        await initRulesPage();
        held = true;
        const load = initRulesPage();
        await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
        document.getElementById('new-rule-value').value = 'concurrent.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        profile = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
        held = false;
        finish(JSON.stringify(profile));
        await load;
        expect(document.getElementById('rules-list').textContent).toContain('concurrent.example.com');
        document.getElementById('save-rules-btn').click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('profile rules changed'), 'warning'));
        expect(api.invoke.mock.calls.some(([command]) => command === 'update_config')).toBe(false);
    });

    it('does not adopt a newer profile baseline for an older unsaved draft', async () => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        globalThis.jsyaml = { load: (text) => text === 'rules' ? profile : JSON.parse(text), dump: (value) => JSON.stringify(value) };
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'update_config') return { files_saved: false, profile_saved: false, hot_reload_success: true };
            return JSON.stringify(profile);
        });
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'draft.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        profile = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
        document.getElementById('save-rules-btn').click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('profile rules changed'), 'warning'));
        await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).toContain('newer.example.com'));
        expect(api.invoke.mock.calls.some(([command]) => command === 'update_config')).toBe(false);
        expect(document.getElementById('rules-list').textContent).not.toContain('draft.example.com');
        expect(document.querySelector('#rules-conflict-draft textarea').value).toContain('draft.example.com');
        document.querySelector('[data-dismiss-conflict-draft]').click();
        expect(document.getElementById('rules-conflict-draft')).toBeNull();
        await initRulesPage();
        expect(document.getElementById('rules-conflict-draft')).toBeNull();
    });

    it('retains later edits separately when a partial-save baseline is replaced', async () => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') return JSON.stringify(profile);
            if (command === 'update_config') return { files_saved: false, profile_saved: false, hot_reload_success: true };
            return null;
        });
        await initRulesPage();
        const add = (value) => {
            document.getElementById('new-rule-value').value = value;
            document.getElementById('confirm-add-rule-btn').click();
        };
        add('submitted.example.com');
        document.getElementById('save-rules-btn').click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        add('later.example.com');
        profile = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
        await initRulesPage();
        expect(document.getElementById('rules-list').textContent).toContain('newer.example.com');
        expect(document.getElementById('rules-list').textContent).not.toContain('later.example.com');
        expect(document.querySelector('#rules-conflict-draft textarea').value).toContain('later.example.com');
    });

    it('keeps the pending rules when a retry cannot read its profile', async () => {
        const save = await addRuleAndSave({ files_saved: false, profile_saved: false, hot_reload_success: false, reload_unconfirmed: true, message: 'Not confirmed' });
        const originalInvoke = api.invoke.getMockImplementation();
        api.invoke.mockImplementation((command, args) => command === 'read_config_file' ? Promise.reject(new Error('temporarily unreadable')) : originalInvoke(command, args));
        vi.mocked(showNotification).mockClear();
        const writes = api.invoke.mock.calls.filter(([command]) => command === 'update_config').length;
        save.click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('pending rules are retained'), 'warning'));
        expect(save.classList.contains('hidden')).toBe(false);
        expect(document.getElementById('rules-list').textContent).toContain('b.example.com');
        expect(api.invoke.mock.calls.filter(([command]) => command === 'update_config').length).toBe(writes);
    });

    it.each([false, true])('keeps an ordinary draft unwritten until its profile baseline is readable (changed=%s)', async (changed) => {
        let unreadable = true;
        let profileReads = 0;
        let writes = 0;
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        globalThis.jsyaml = { load: (text) => text === 'rules' ? profile : JSON.parse(text), dump: (value) => JSON.stringify(value) };
        const save = await saveWith(async (command) => {
            if (command === 'read_config_file') {
                // Load the baseline successfully, then fail the save-time read.
                if (++profileReads > 1 && unreadable) throw new Error('Profile unavailable');
                return JSON.stringify(profile);
            }
            if (command === 'update_config') {
                writes++;
                return SAVED;
            }
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            return 'rules';
        });
        expect(writes).toBe(0);
        expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('pending rules are retained'), 'warning');
        unreadable = false;
        expect(save.classList.contains('hidden')).toBe(false);
        expect(document.getElementById('rules-list').textContent).toContain('b.example.com');
        if (changed) profile = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
        showNotification.mockClear();
        save.click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        expect(writes).toBe(changed ? 0 : 1);
        if (changed) expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('profile rules changed'), 'warning');
    });

    it.each([false, true])('reconciles a reread started before saving without dropping edits made after it (edited=%s)', async (edited) => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let holdRead = false;
        let finishRead;
        let finishSave;
        let writes = 0;
        const sent = [];
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command, args) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') {
                if (holdRead && !finishRead) return new Promise((resolve) => { finishRead = resolve; });
                return JSON.stringify(profile);
            }
            if (command === 'update_config') {
                sent.push([...args.patch.rules]);
                if (++writes === 1) return new Promise((resolve) => { finishSave = resolve; });
                return SAVED;
            }
            return null;
        });
        await initRulesPage();
        const input = document.getElementById('new-rule-value');
        input.value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        holdRead = true;
        const reread = initRulesPage();
        await vi.waitFor(() => expect(finishRead).toBeTypeOf('function'));
        const save = document.getElementById('save-rules-btn');
        save.click();
        await vi.waitFor(() => expect(finishSave).toBeTypeOf('function'));
        finishRead(JSON.stringify(profile));
        await reread;
        if (edited) {
            input.value = 'c.example.com';
            document.getElementById('confirm-add-rule-btn').click();
        }
        profile = { rules: sent[0] };
        finishSave({ files_saved: true, profile_saved: true, hot_reload_success: false, reload_unconfirmed: true });
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        const retained = edited ? 'c.example.com' : 'b.example.com';
        await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).toContain(retained));
        expect(save.classList.contains('hidden')).toBe(false);
        save.click();
        await vi.waitFor(() => expect(sent).toHaveLength(2));
        expect(sent[1]).toEqual(edited
            ? ['DOMAIN,c.example.com,DIRECT', 'DOMAIN,b.example.com,DIRECT', 'DOMAIN,a.example.com,DIRECT']
            : ['DOMAIN,b.example.com,DIRECT', 'DOMAIN,a.example.com,DIRECT']);
        await vi.waitFor(() => expect(save.disabled).toBe(false));
    });

    it.each(['confirmed', 'uncertain', 'rejected', 'replaced'])('signals runtime DNS restoration only for the current rules-save reload: %s', async (outcome) => {
        const { Bus, Events } = await import('./events.js');
        const restored = vi.fn();
        const stop = Bus.on(Events.CONFIG_UPDATED, restored);
        try {
            const result = { files_saved: true, profile_saved: true, hot_reload_success: outcome === 'confirmed' || outcome === 'replaced', reload_unconfirmed: outcome === 'uncertain' };
            if (outcome === 'replaced') {
                await saveWith(async (command) => {
                    if (command === 'get_settings') return { last_config: 'a.yaml' };
                    if (command === 'read_config') return runningConfig;
                    if (command === 'update_config') { api.coreReplacements.mockReturnValue(1); return result; }
                    return 'rules';
                });
            } else await addRuleAndSave(result);
            if (outcome === 'confirmed' || outcome === 'uncertain') expect(restored).toHaveBeenCalledWith({
                reloaded: outcome === 'confirmed', restoreRuntime: outcome === 'uncertain',
            });
            else expect(restored).not.toHaveBeenCalled();
        } finally { stop(); api.coreReplacements.mockReturnValue(0); }
    });

    it('shows the saved rules when a read of the same profile finished while the save ran', async () => {
        /** @type {(v: any) => void} */
        let answerSave = () => {};
        let file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        globalThis.jsyaml.load = (text) => text === 'rules' ? file : JSON.parse(text);
        api.invoke.mockImplementation(async (cmd, args) => {
            if (cmd === 'update_config') return new Promise((resolve) => { answerSave = (result) => { file = { rules: args.patch.rules }; resolve(result); }; });
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config') return runningConfig;
            return 'rules';
        });
        await initRulesPage();
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        save.click();
        await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('update_config', expect.anything()));
        // The unchanged file cannot displace the draft currently being saved.
        await initRulesPage();
        expect(document.getElementById('rules-list')?.textContent).toContain('b.example.com');
        answerSave(SAVED);
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        expect(document.getElementById('rules-list')?.textContent).toContain('b.example.com');
        expect(save.classList.contains('hidden')).toBe(true);
    });

    it('keeps a late deletion that returns to the loaded list while a save and reread finish', async () => {
        let answerSave;
        const file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        globalThis.jsyaml.load = (text) => text === 'rules' ? file : JSON.parse(text);
        api.invoke.mockImplementation(async (command, args) => {
            if (command === 'update_config') return new Promise((resolve) => { answerSave = () => { file.rules = [...args.patch.rules]; resolve(SAVED); }; });
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            return 'rules';
        });
        await initRulesPage();
        const save = document.getElementById('save-rules-btn');
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        save.click();
        try {
            await vi.waitFor(() => expect(answerSave).toBeTypeOf('function'));
            document.querySelector('#rules-list .btn-delete-rule').click();
            await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com'));
            await initRulesPage();
            answerSave();
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com');
            expect(save.classList.contains('hidden')).toBe(false);
            // The next write is checked against what the first save actually stored.
            api.invoke.mockClear();
            save.click();
            await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('update_config', {
                run,
                patch: { rules: ['DOMAIN,a.example.com,DIRECT'] }, expectProfile: 'a.yaml',
                expectRules: ['DOMAIN,b.example.com,DIRECT', 'DOMAIN,a.example.com,DIRECT'],
            }));
            answerSave();
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            expect(save.classList.contains('hidden')).toBe(true);
        } finally { answerSave?.(); }
    });

    it.each([[false, false], [true, false], [true, true]])('keeps a newer same-profile read visible after an incomplete save (unconfirmed=%s, editedBeforeRecovery=%s)', async (unconfirmed, editedBeforeRecovery) => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let complete;
        globalThis.jsyaml = { load: (text) => text === 'rules' ? profile : JSON.parse(text), dump: (value) => JSON.stringify(value) };
        api.invoke.mockImplementation(async (command) => {
            if (command === 'update_config') return new Promise((resolve) => { complete = resolve; });
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            return JSON.stringify(profile);
        });
        await initRulesPage();
        const save = document.getElementById('save-rules-btn');
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        save.click();
        await vi.waitFor(() => expect(complete).toBeTypeOf('function'));
        profile = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
        await initRulesPage();
        complete({ files_saved: false, profile_saved: false, run_config_saved: true, hot_reload_success: !unconfirmed, reload_unconfirmed: unconfirmed, message: 'Not fully saved' });
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        expect(document.getElementById('rules-list').textContent).toContain('newer.example.com');
        expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com');
        expect(save.classList.contains('hidden')).toBe(false);
        let finishRecovery;
        const previous = api.invoke.getMockImplementation();
        api.invoke.mockImplementation(async (command, args) => command === 'read_config_file'
            ? new Promise((resolve) => { finishRecovery = resolve; }) : previous(command, args));
        if (editedBeforeRecovery) {
            document.getElementById('new-rule-value').value = 'fresh-edit.example.com';
            document.getElementById('confirm-add-rule-btn').click();
        }
        save.click();
        await vi.waitFor(() => expect(finishRecovery).toBeTypeOf('function'));
        if (!editedBeforeRecovery) {
            document.getElementById('new-rule-value').value = 'fresh-edit.example.com';
            document.getElementById('confirm-add-rule-btn').click();
        }
        finishRecovery(JSON.stringify(profile));
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        expect(document.getElementById('rules-list').textContent).toContain('fresh-edit.example.com');
        expect(document.getElementById('rules-list').textContent).toContain('newer.example.com');
    });

    it.each([false, true])('preserves the newer draft through a reread during a partial-save retry (saveFails=%s)', async (saveFails) => {
        // A partial save leaves b live but not in the file.
        const save = await addRuleAndSave({
            files_saved: false, run_config_saved: true, profile_saved: false,
            hot_reload_success: true, message: 'Rules are live but the profile was not saved',
        });
        vi.mocked(showNotification).mockClear();
        api.invoke.mockClear();
        let fileRules = ['DOMAIN,a.example.com,DIRECT'];
        globalThis.jsyaml.load = () => ({ rules: [...fileRules] });
        /** @type {(v: any) => void} */
        let answerSave = () => {};
        api.invoke.mockImplementation(async (cmd, args) => {
            if (cmd === 'update_config') return new Promise((resolve) => {
                answerSave = (result) => {
                    if (result.profile_saved) fileRules = [...args.patch.rules];
                    resolve(result);
                };
            });
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config') return runningConfig;
            return 'rules';
        });
        // The user adds c and saves again.
        /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'c.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        save.click();
        await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('update_config', {
            run,
            patch: { rules: ['DOMAIN,c.example.com,DIRECT', 'DOMAIN,b.example.com,DIRECT', 'DOMAIN,a.example.com,DIRECT'] },
            expectProfile: 'a.yaml',
            expectRules: ['DOMAIN,a.example.com,DIRECT'],
        }));
        // The unchanged file and pending snapshot still own this draft. Reading
        // them while the retry runs must not remove the newer c edit.
        await initRulesPage();
        await vi.waitFor(() => {
            expect(document.getElementById('rules-list')?.textContent).toContain('c.example.com');
            expect(document.getElementById('rules-list')?.textContent).toContain('b.example.com');
        });
        expect(save.classList.contains('hidden')).toBe(false);
        answerSave(saveFails ? { files_saved: false, profile_saved: false, hot_reload_success: false, message: 'Retry refused' } : SAVED);
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        // Only a successful retry marks the draft saved. Refusal retains c for
        // another retry instead of silently returning to the previous live list.
        expect(document.getElementById('rules-list')?.textContent).toContain('c.example.com');
        expect(save.classList.contains('hidden')).toBe(!saveFails);
        if (saveFails) expect(showNotification).toHaveBeenCalledWith('Retry refused', 'error');
    });

    it('keeps Save after a partial save when the page was edited after a read during it', async () => {
        /** @type {(v: any) => void} */
        let answerSave = () => {};
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_config') return new Promise((resolve) => { answerSave = resolve; });
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config') return runningConfig;
            return 'rules';
        });
        await initRulesPage();
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        const input = /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value'));
        input.value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        save.click();
        await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('update_config', expect.anything()));
        // Read again while the save runs; b stays visible, then c is added.
        await initRulesPage();
        input.value = 'c.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        answerSave({
            files_saved: false, run_config_saved: true, profile_saved: false,
            hot_reload_success: true, message: 'Rules are live but the profile was not saved',
        });
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        // c removed again: b remains pending because the profile was not saved.
        /** @type {HTMLElement} */ (document.querySelector('#rules-list .btn-delete-rule')).click();
        await vi.waitFor(() => expect(document.getElementById('rules-list')?.textContent).not.toContain('c.example.com'));
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it('drops the live rules of a partial save once the core that took them was replaced', async () => {
        await addRuleAndSave({
            files_saved: false, run_config_saved: true, profile_saved: false,
            hot_reload_success: true, message: 'Rules are live but the profile was not saved',
        });
        // The core restarted (a profile switch away and back): it runs the file.
        api.coreReplacements.mockReturnValue(1);
        try {
            await initRulesPage();
            expect(document.getElementById('rules-list')?.textContent).not.toContain('b.example.com');
            const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
            expect(save.classList.contains('hidden')).toBe(true);
        } finally {
            api.coreReplacements.mockReturnValue(0);
        }
    });

    it('a retry of a partial save, with a read during it, ends saved', async () => {
        const save = await addRuleAndSave({
            files_saved: false, run_config_saved: true, profile_saved: false,
            hot_reload_success: true, message: 'Rules are live but the profile was not saved',
        });
        expect(save.classList.contains('hidden')).toBe(false);
        vi.mocked(showNotification).mockClear();
        api.invoke.mockClear();
        let fileRules = ['DOMAIN,a.example.com,DIRECT'];
        globalThis.jsyaml.load = () => ({ rules: [...fileRules] });
        /** @type {(v: any) => void} */
        let answerSave = () => {};
        api.invoke.mockImplementation(async (cmd, args) => {
            if (cmd === 'update_config') return new Promise((resolve) => {
                answerSave = (result) => {
                    fileRules = [...args.patch.rules];
                    resolve(result);
                };
            });
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config') return runningConfig;
            return 'rules';
        });
        // Retry the same rules; the page is read while it runs and shows them, unsaved.
        save.click();
        await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('update_config', expect.anything()));
        await initRulesPage();
        answerSave(SAVED);
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        expect(save.classList.contains('hidden')).toBe(true);
    });

    it('reads again when a save finished while an older read of the page was still running', async () => {
        let fileRules = ['DOMAIN,a.example.com,DIRECT'];
        const load = globalThis.jsyaml.load;
        globalThis.jsyaml.load = () => ({ rules: [...fileRules] });
        /** @type {(v: any) => void} */
        let answerSave = () => {};
        /** @type {Array<(v: any) => void>} */
        const heldReads = [];
        let holdReads = false;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_config') return new Promise((resolve) => { answerSave = resolve; });
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config') return runningConfig;
            if (holdReads && cmd === 'read_config_file') return new Promise((resolve) => { heldReads.push(resolve); });
            return 'rules';
        });
        await initRulesPage();
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        save.click();
        await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('update_config', expect.anything()));
        // A read starts while the save runs and is answered only after it.
        holdReads = true;
        const reading = initRulesPage();
        await vi.waitFor(() => expect(heldReads.length).toBe(1));
        holdReads = false;
        answerSave(SAVED);
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        // The old read hands back the file from before the save.
        const before = [...fileRules];
        fileRules = ['DOMAIN,a.example.com,DIRECT', 'DOMAIN-SUFFIX,b.example.com,DIRECT'];
        globalThis.jsyaml.load = (/** @type {string} */ content) => ({ rules: [...(content === 'old file' ? before : fileRules)] });
        heldReads[0]('old file');
        await reading;
        await vi.waitFor(() => expect(document.getElementById('rules-list')?.textContent).toContain('b.example.com'));
        expect(save.classList.contains('hidden')).toBe(true);
        globalThis.jsyaml.load = load;
    });

    it('keeps a rule added while a read of the same profile ran', async () => {
        /** @type {Array<(v: any) => void>} */
        const heldReads = [];
        let holdReads = false;
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config') return runningConfig;
            if (holdReads && cmd === 'read_config_file') return new Promise((resolve) => { heldReads.push(resolve); });
            return 'rules';
        });
        await initRulesPage();
        // The page is read again (reopened) and the user adds a rule meanwhile.
        holdReads = true;
        const reading = initRulesPage();
        await vi.waitFor(() => expect(heldReads.length).toBe(1));
        holdReads = false;
        /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        heldReads[0]('rules');
        await reading;
        expect(document.getElementById('rules-list')?.textContent).toContain('b.example.com');
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it('reports a save neither the core nor the profile took as an error and keeps Save', async () => {
        const save = await addRuleAndSave({
            files_saved: false,
            run_config_saved: true,
            profile_saved: false,
            profile_error: 'profile is read-only',
            hot_reload_success: false,
            message: 'The profile was not saved and the core did not reload it',
        });
        expect(showNotification).toHaveBeenCalledWith('The profile was not saved and the core did not reload it', 'error');
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it('does not save rules checked against a profile that was switched away meanwhile', async () => {
        let running = 'a.yaml';
        vi.mocked(validateConfig).mockImplementation(async () => {
            running = 'b.yaml'; // a profile switch lands while the check runs
            return true;
        });
        const save = await saveWith(async (cmd) => {
            if (cmd === 'update_config') return SAVED;
            if (cmd === 'get_settings') return { last_config: running };
            if (cmd === 'read_config') return runningConfig;
            return 'rules';
        });
        expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'warning');
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(false);
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it('does not save rules read from a profile that no longer runs', async () => {
        let running = 'a.yaml';
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_config') return SAVED;
            if (cmd === 'get_settings') return { last_config: running };
            if (cmd === 'read_config') return runningConfig;
            return 'rules';
        });
        await initRulesPage();
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        running = 'b.yaml'; // switched after the page read a.yaml's rules
        save.click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'warning'));
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(false);
        // The page now shows the running profile's rules.
        await vi.waitFor(() => expect(api.invoke).toHaveBeenCalledWith('read_config_file', { configPath: 'b.yaml' }));
    });

    it('does not save while no profile runs or rules belong to none known', async () => {
        const { noteRunningProfile } = await import('./active-profile.js');
        // a.yaml's file is unreadable: the first profile listed is shown.
        vi.mocked(getActiveConfigContent).mockResolvedValue({ configName: 'other.yaml', content: 'rules' });
        const save = await saveWith(async (cmd) => {
            if (cmd === 'update_config') return SAVED;
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            if (cmd === 'read_config_file') throw new Error('unreadable');
            return 'rules';
        });
        // Another profile's rules are shown while a.yaml runs: refused.
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(false);
        // The minimal config runs: nothing to save the rules into.
        noteRunningProfile(null);
        vi.mocked(showNotification).mockClear();
        /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'c.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        save.click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'warning'));
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(false);
        noteRunningProfile('a.yaml');
        vi.mocked(getActiveConfigContent).mockResolvedValue({ configName: 'a.yaml', content: 'rules' });
    });


    it('does not save when the running profile cannot be read', async () => {
        let reads = 0;
        const save = await saveWith(async (cmd) => {
            if (cmd === 'update_config') return SAVED;
            // The page's initial/revalidation reads and the read before the check succeed;
            // the read after the check fails: where the rules land is unknown.
            if (cmd === 'get_settings') {
                if (reads++ >= 3) throw new Error('settings unavailable');
                return { last_config: 'a.yaml' };
            }
            return 'rules';
        });
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'warning'));
        // The save reached the read after the check.
        expect(reads).toBe(4);
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(false);
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it('asks the backend to refuse the save once another profile runs', async () => {
        const save = await saveWith(async (cmd) => {
            if (cmd === 'update_config') throw new Error(PROFILE_CHANGED_MEANWHILE);
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            return 'rules';
        });
        const sent = api.invoke.mock.calls.find(([cmd]) => cmd === 'update_config')?.[1];
        expect(sent?.expectProfile).toBe('a.yaml');
        // Shown as a profile change, and Save stays for another try.
        expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'warning');
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it.each([false, true])('handles a write-time rules conflict and retries only after a fresh read (recoveryFails=%s)', async (recoveryFails) => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let writes = 0;
        let refuseRecovery = false;
        globalThis.jsyaml.load = JSON.parse;
        getActiveConfigContent.mockImplementation(async () => {
            if (refuseRecovery) throw new Error('profile unavailable');
            return { configName: 'a.yaml', content: JSON.stringify(profile) };
        });
        validateConfig.mockImplementation(async () => {
            profile = { rules: ['DOMAIN,newer.example.com,DIRECT'] };
            return true;
        });
        const save = await saveWith(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') {
                if (refuseRecovery) throw new Error('profile unavailable');
                return JSON.stringify(profile);
            }
            if (command === 'update_config') {
                writes++;
                refuseRecovery = recoveryFails;
                throw new Error('PROFILE_RULES_CHANGED: The profile rules changed before the save');
            }
            return undefined;
        });
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        expect(writes).toBe(1);
        expect(api.invoke).toHaveBeenCalledWith('update_config', expect.objectContaining({ expectRules: ['DOMAIN,a.example.com,DIRECT'] }));
        expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('profile rules changed'), 'warning');
        expect(api.closeAllConnections).not.toHaveBeenCalled();
        if (recoveryFails) {
            save.click();
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            expect(writes).toBe(1);
            refuseRecovery = false;
            save.click();
            await vi.waitFor(() => expect(save.disabled).toBe(false));
        }
        await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).toContain('newer.example.com'));
        expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com');
        expect(save.classList.contains('hidden')).toBe(true);
        expect(writes).toBe(1);
    });

    it('recovers edits made during validation before the write has dispatched', async () => {
        let file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let releaseValidation;
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') return JSON.stringify(file);
            if (command === 'update_config') throw new Error('PROFILE_RULES_CHANGED');
            return null;
        });
        validateConfig.mockImplementationOnce(() => new Promise((resolve) => { releaseValidation = resolve; }));
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'submitted.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn');
        save.click();
        try {
            await vi.waitFor(() => expect(releaseValidation).toBeTypeOf('function'));
            document.getElementById('new-rule-value').value = 'late.example.com';
            document.getElementById('confirm-add-rule-btn').click();
            file = { rules: ['DOMAIN,external.example.com,DIRECT'] };
            await initRulesPage();
            expect(document.getElementById('rules-list').textContent).toContain('external.example.com');
            releaseValidation(true);
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            expect(document.querySelector('#rules-conflict-draft textarea').value).toContain('late.example.com');
            expect(document.querySelector('#rules-conflict-draft textarea').value).not.toContain('external.example.com');
        } finally { releaseValidation?.(true); await vi.waitFor(() => expect(save.disabled).toBe(false)); }
    });

    it('does not accept the saved baseline over a newer committed read that kept local edits', async () => {
        let file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let releaseSave;
        let releaseRead;
        let holdRead = false;
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') return holdRead ? new Promise((resolve) => { releaseRead = resolve; }) : JSON.stringify(file);
            if (command === 'update_config') return new Promise((resolve) => { releaseSave = resolve; });
            return null;
        });
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'submitted.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn');
        save.click();
        let reading;
        try {
            await vi.waitFor(() => expect(releaseSave).toBeTypeOf('function'));
            holdRead = true;
            reading = initRulesPage();
            await vi.waitFor(() => expect(releaseRead).toBeTypeOf('function'));
            document.getElementById('new-rule-value').value = 'late.example.com';
            document.getElementById('confirm-add-rule-btn').click();
            file = { rules: ['DOMAIN,external.example.com,DIRECT'] };
            holdRead = false; releaseRead(JSON.stringify(file)); await reading;
            releaseSave(SAVED);
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            document.querySelector('#rules-list .btn-delete-rule').click();
            await vi.waitFor(() => expect(document.getElementById('rules-list').textContent).not.toContain('late.example.com'));
            expect(document.getElementById('rules-list').textContent).toContain('submitted.example.com');
            expect(save.classList.contains('hidden')).toBe(false);
        } finally {
            holdRead = false; releaseRead?.(JSON.stringify(file)); releaseSave?.(SAVED);
            await reading; await vi.waitFor(() => expect(save.disabled).toBe(false));
        }
    });

    it.each([false, true])('confirms a return to the original file after acknowledgement (readFails=%s)', async (readFails) => {
        let file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let complete;
        let acknowledged = false;
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command, args) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') {
                if (acknowledged && readFails) throw new Error('Confirmation unavailable');
                return JSON.stringify(file);
            }
            if (command === 'update_config') {
                file = { rules: args.patch.rules };
                return new Promise((resolve) => { complete = () => { acknowledged = true; resolve(SAVED); }; });
            }
            return null;
        });
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn');
        save.click();
        try {
            await vi.waitFor(() => expect(complete).toBeTypeOf('function'));
            file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
            await initRulesPage();
            complete();
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            expect(document.getElementById('rules-list').textContent).toContain('b.example.com');
            expect(save.classList.contains('hidden')).toBe(false);
        } finally { complete?.(); }
    });

    it('does not close newer connections for an older acknowledged reload revision', async () => {
        const { recordConfigUpdate } = await import('./config-update.js');
        recordConfigUpdate({ ...SAVED, reload_revision: 20 });
        await addRuleAndSave({ ...SAVED, reload_revision: 19 });
        expect(api.closeAllConnections).not.toHaveBeenCalled();
    });

    it('matches the backend refusal message', () => {
        const rust = fs.readFileSync(path.resolve(here, '../../src-tauri/src/config_manager.rs'), 'utf8');
        expect(rust.replace(/\s+/g, ' ')).toContain(`"${PROFILE_CHANGED_MEANWHILE}"`);
    });

    it.each([false, true])('emits only a rules reload at the current shared revision (stale=%s)', async (stale) => {
        const { recordConfigUpdate, configUpdateIsCurrent } = await import('./config-update.js');
        const { Bus, Events } = await import('./events.js');
        recordConfigUpdate({ hot_reload_success: true, reload_revision: 20 });
        const emitted = vi.fn();
        const stop = Bus.on(Events.CONFIG_UPDATED, emitted);
        try {
            await addRuleAndSave({ ...SAVED, reload_revision: stale ? 19 : 21 });
            expect(emitted).toHaveBeenCalledTimes(stale ? 0 : 1);
            expect(configUpdateIsCurrent({ reload_revision: 20 })).toBe(stale);
        } finally { stop(); }
    });

    it('retains independent conflict drafts when switching between profiles', async () => {
        let running = 'a.yaml';
        const files = { 'a.yaml': { rules: ['DOMAIN,a.example,DIRECT'] }, 'b.yaml': { rules: ['DOMAIN,b.example,DIRECT'] } };
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command, args) => {
            if (command === 'get_settings') return { last_config: running };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') return JSON.stringify(files[args.configPath]);
            return null;
        });
        for (const profile of ['a.yaml', 'b.yaml']) {
            running = profile;
            await initRulesPage();
            document.getElementById('new-rule-value').value = `draft-${profile}.example`;
            document.getElementById('confirm-add-rule-btn').click();
            files[profile] = { rules: ['DOMAIN,external.example,DIRECT'] };
            document.getElementById('save-rules-btn').click();
            await vi.waitFor(() => expect(document.querySelector('#rules-conflict-draft textarea')?.value).toContain(`draft-${profile}.example`));
        }
        running = 'a.yaml';
        await initRulesPage();
        expect(document.querySelector('#rules-conflict-draft textarea').value).toContain('draft-a.yaml.example');
        document.querySelector('[data-dismiss-conflict-draft]').click();
        running = 'b.yaml';
        await initRulesPage();
        expect(document.querySelector('#rules-conflict-draft textarea').value).toContain('draft-b.yaml.example');
    });

    it('accepts an external return to the old file while acknowledged-save cleanup is pending', async () => {
        const original = ['DOMAIN,a.example.com,DIRECT'];
        let file = { rules: original };
        let release;
        api.closeAllConnections.mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }));
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command, args) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') return JSON.stringify(file);
            if (command === 'update_config') { file = { rules: args.patch.rules }; return SAVED; }
            return null;
        });
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        document.getElementById('save-rules-btn').click();
        try {
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            file = { rules: original };
            await initRulesPage();
            expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com');
        } finally { release?.(); await vi.waitFor(() => expect(document.getElementById('save-rules-btn').disabled).toBe(false)); }
    });

    it('keeps a newer file baseline visible when an earlier successful save acknowledges', async () => {
        let file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let complete;
        globalThis.jsyaml.load = JSON.parse;
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') return JSON.stringify(file);
            if (command === 'update_config') return new Promise((resolve) => { complete = resolve; });
            return null;
        });
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn');
        save.click();
        try {
            await vi.waitFor(() => expect(complete).toBeTypeOf('function'));
            file = { rules: ['DOMAIN,c.example.com,DIRECT'] };
            await initRulesPage();
            complete(SAVED);
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            expect(document.getElementById('rules-list').textContent).toContain('c.example.com');
            expect(document.getElementById('rules-list').textContent).not.toContain('b.example.com');
            expect(save.classList.contains('hidden')).toBe(true);
        } finally { complete?.(SAVED); }
    });

    it('retains a post-dispatch draft separately when a conflict adopts newer file rules', async () => {
        let file = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let rejectSave;
        globalThis.jsyaml.load = JSON.parse;
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file') return JSON.stringify(file);
            if (command === 'update_config') return new Promise((_resolve, reject) => { rejectSave = reject; });
            return null;
        });
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn');
        save.click();
        try {
            await vi.waitFor(() => expect(rejectSave).toBeTypeOf('function'));
            document.getElementById('new-rule-value').value = 'd.example.com';
            document.getElementById('confirm-add-rule-btn').click();
            file = { rules: ['DOMAIN,c.example.com,DIRECT'] };
            await initRulesPage();
            await initRulesPage(); // A repeated read must not replace the archived later draft.
            rejectSave(new Error('PROFILE_RULES_CHANGED'));
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            expect(document.getElementById('rules-list').textContent).toContain('c.example.com');
            expect(document.getElementById('rules-list').textContent).not.toContain('d.example.com');
            expect(document.querySelector('#rules-conflict-draft textarea').value).toContain('d.example.com');
            expect(document.querySelector('#rules-conflict-draft textarea').readOnly).toBe(true);
            expect(save.classList.contains('hidden')).toBe(true);
            expect(api.invoke.mock.calls.filter(([command]) => command === 'update_config')).toHaveLength(1);
        } finally { rejectSave?.(new Error('cleanup')); }
    });

    it('does not mistake another profile edit for the pending save owner draft', async () => {
        let owner = 'a.yaml';
        const files = { 'a.yaml': { rules: ['DOMAIN,a.example.com,DIRECT'] }, 'b.yaml': { rules: ['DOMAIN,b-original.example,DIRECT'] } };
        let rejectSave;
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.invoke.mockImplementation(async (command, args) => {
            if (command === 'get_settings') return { last_config: owner };
            if (command === 'read_config_file') return JSON.stringify(files[args.configPath]);
            if (command === 'read_config') return runningConfig;
            if (command === 'update_config') return new Promise((_, reject) => { rejectSave = reject; });
            return null;
        });
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'submitted.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn'); save.click();
        try {
            await vi.waitFor(() => expect(rejectSave).toBeTypeOf('function'));
            owner = 'b.yaml'; await initRulesPage();
            document.getElementById('new-rule-value').value = 'other-draft.example.com';
            document.getElementById('confirm-add-rule-btn').click();
            files['a.yaml'] = { rules: ['DOMAIN,external.example.com,DIRECT'] };
            owner = 'a.yaml'; await initRulesPage(); await initRulesPage();
            rejectSave(new Error('PROFILE_RULES_CHANGED'));
            await vi.waitFor(() => expect(save.disabled).toBe(false));
            const draft = document.querySelector('#rules-conflict-draft textarea').value;
            expect(draft).toContain('submitted.example.com');
            expect(draft).not.toContain('external.example.com');
            expect(draft).not.toContain('other-draft.example.com');
        } finally { rejectSave?.(new Error('cleanup')); }
    });

    it('keeps ordinary edits made during a same-profile restart read', async () => {
        let releaseRead;
        let hold = false;
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config_file' && hold) {
                hold = false;
                return new Promise((resolve) => { releaseRead = resolve; });
            }
            return 'rules';
        });
        await initRulesPage(); hold = true;
        const reading = initRulesPage();
        try {
            await vi.waitFor(() => expect(releaseRead).toBeTypeOf('function'));
            document.getElementById('new-rule-value').value = 'draft.example.com';
            document.getElementById('confirm-add-rule-btn').click();
            api.coreReplacements.mockReturnValue(1);
            releaseRead('rules'); await reading;
            expect(document.getElementById('rules-list').textContent).toContain('draft.example.com');
            expect(document.getElementById('save-rules-btn').classList.contains('hidden')).toBe(false);
        } finally { releaseRead?.('rules'); await reading; api.coreReplacements.mockReturnValue(0); }
    });

    it('uses merged rules as the expected profile baseline', async () => {
        const merged = { '<<': { rules: ['DOMAIN,a.example.com,DIRECT'] } };
        globalThis.jsyaml.load = (text) => text === 'rules' ? merged : JSON.parse(text);
        await addRuleAndSave(SAVED);
        expect(api.invoke).toHaveBeenCalledWith('update_config', expect.objectContaining({
            expectRules: ['DOMAIN,a.example.com,DIRECT'],
            patch: { rules: ['DOMAIN,b.example.com,DIRECT', 'DOMAIN,a.example.com,DIRECT'] },
        }));
    });

    it('keeps Save available for a rule added while the save was in flight', async () => {
        let releaseClose;
        api.closeAllConnections.mockImplementationOnce(() => new Promise((resolve) => { releaseClose = resolve; }));
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_config') {
                return { files_saved: true, run_config_saved: true, profile_saved: true, hot_reload_success: true, message: 'ok' };
            }
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            return 'rules';
        });
        await initRulesPage();
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        const value = /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value'));
        value.value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        save.click();
        await vi.waitFor(() => expect(releaseClose).toBeTypeOf('function'));

        // Added while the save waits for connections to close.
        value.value = 'c.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        releaseClose();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'success'));

        const sent = api.invoke.mock.calls.find(([cmd]) => cmd === 'update_config')?.[1]?.patch?.rules;
        expect(sent).toEqual(['DOMAIN,b.example.com,DIRECT', 'DOMAIN,a.example.com,DIRECT']);
        expect(save.classList.contains('hidden')).toBe(false);
    });
    it.each([[false, false], [true, false], [false, true]])('advances the saved baseline before a read during connection cleanup (readFails=%s, editedBeforeRead=%s)', async (readFails, editedBeforeRead) => {
        let profile = { rules: ['DOMAIN,a.example.com,DIRECT'] };
        let finishClose;
        let finishRead;
        let held = false;
        const sent = [];
        globalThis.jsyaml = { load: JSON.parse, dump: JSON.stringify };
        api.closeAllConnections.mockImplementationOnce(() => new Promise((resolve) => { finishClose = resolve; }));
        api.invoke.mockImplementation(async (command, args) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'read_config') return runningConfig;
            if (command === 'read_config_file' && held) return new Promise((resolve, reject) => {
                finishRead = () => readFails ? reject(new Error('File unreadable')) : resolve(JSON.stringify(profile));
            });
            if (command === 'update_config') { sent.push([...args.patch.rules]); profile = { rules: args.patch.rules }; return SAVED; }
            return JSON.stringify(profile);
        });
        if (readFails) getActiveConfigContent.mockRejectedValueOnce(new Error('Fallback unreadable'));
        await initRulesPage();
        const input = document.getElementById('new-rule-value');
        input.value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn');
        save.click();
        await vi.waitFor(() => expect(finishClose).toBeTypeOf('function'));
        if (editedBeforeRead) {
            input.value = 'c.example.com';
            document.getElementById('confirm-add-rule-btn').click();
        }
        held = true;
        const read = initRulesPage();
        await vi.waitFor(() => expect(finishRead).toBeTypeOf('function'));
        if (!editedBeforeRead) {
            input.value = 'c.example.com';
            document.getElementById('confirm-add-rule-btn').click();
        }
        held = false;
        finishRead();
        await read;
        finishClose();
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        showNotification.mockClear();
        save.click();
        await vi.waitFor(() => expect(sent).toHaveLength(2));
        expect(sent[1]).toEqual(['DOMAIN,c.example.com,DIRECT', 'DOMAIN,b.example.com,DIRECT', 'DOMAIN,a.example.com,DIRECT']);
        expect(showNotification.mock.calls.some(([message]) => String(message).includes('profile rules changed'))).toBe(false);
        await vi.waitFor(() => expect(save.disabled).toBe(false));
    });

    it('shows the backend reason, not a parse error, when the save is refused', async () => {
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_config') throw new Error('core is already starting; please wait and try again');
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            return 'rules';
        });
        await initRulesPage();
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        save.click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        expect(showNotification).toHaveBeenCalledWith('core is already starting; please wait and try again', 'error');
        expect(save.classList.contains('hidden')).toBe(false);
    });

    it.each(['dns: !custom {enable: true}\nrules: ["DOMAIN,a.example.com,DIRECT"]\n', '!profile {rules: ["DOMAIN,a.example.com,DIRECT"]}\n'])('lets native validation accept profiles with local YAML tags: %s', async (profileYaml) => {
        let profileText = 'rules';
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'update_config') {
                return { files_saved: true, run_config_saved: true, profile_saved: true, hot_reload_success: true, message: 'ok' };
            }
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            return profileText;
        });
        await initRulesPage();
        globalThis.jsyaml = (await import('../test/yaml.js')).yaml;
        profileText = profileYaml;
        const save = /** @type {HTMLElement} */ (document.getElementById('save-rules-btn'));
        /** @type {HTMLInputElement} */ (document.getElementById('new-rule-value')).value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn')?.click();
        save.click();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalled());
        expect(api.invoke.mock.calls.some(([cmd]) => cmd === 'update_config')).toBe(true);
        expect(api.invoke).toHaveBeenCalledWith('update_config', expect.objectContaining({ expectRules: ['DOMAIN,a.example.com,DIRECT'] }));
        expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'success');
        expect(save.classList.contains('hidden')).toBe(true);
        expect(document.getElementById('rules-list').textContent).toContain('b.example.com');
    });

    it('preserves the submission when native validation rejects a changed tagged baseline', async () => {
        let profileText = 'rules';
        api.invoke.mockImplementation(async (command) => {
            if (command === 'get_settings') return { last_config: 'a.yaml' };
            if (command === 'update_config') throw new Error('PROFILE_RULES_CHANGED');
            return profileText;
        });
        await initRulesPage();
        globalThis.jsyaml = (await import('../test/yaml.js')).yaml;
        profileText = 'dns: !custom {enable: true}\nrules: []\n';
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn'); save.click();
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        expect(api.invoke).toHaveBeenCalledWith('update_config', expect.objectContaining({ expectRules: ['DOMAIN,a.example.com,DIRECT'] }));
        expect(document.querySelector('#rules-conflict-draft textarea').value).toContain('b.example.com');
    });

    it.each(['', '# only a comment\n', 'null\n'])('lets native decide a readable empty profile: %j', async (content) => {
        globalThis.jsyaml = (await import('../test/yaml.js')).yaml;
        api.invoke.mockImplementation(async (command) => command === 'get_settings' ? { last_config: 'a.yaml' }
            : command === 'update_config' ? SAVED : content);
        await initRulesPage();
        document.getElementById('new-rule-value').value = 'b.example.com';
        document.getElementById('confirm-add-rule-btn').click();
        const save = document.getElementById('save-rules-btn'); save.click();
        await vi.waitFor(() => expect(save.disabled).toBe(false));
        expect(api.invoke).toHaveBeenCalledWith('update_config', expect.objectContaining({ expectRules: [] }));
    });

    it('a failed close of old connections after the save is not a failed save', async () => {
        api.closeAllConnections.mockRejectedValueOnce(new Error('core busy'));
        const save = await addRuleAndSave({
            files_saved: true, run_config_saved: true, profile_saved: true, hot_reload_success: true, message: 'ok',
        });
        expect(showNotification).toHaveBeenCalledWith(expect.anything(), 'success');
        expect(save.classList.contains('hidden')).toBe(true);
    });
});
