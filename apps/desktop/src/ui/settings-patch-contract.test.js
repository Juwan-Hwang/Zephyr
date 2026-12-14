// The settings page saves its own switches as a patch (not a full settings
// snapshot read first, which would put back a value another write changed in
// between). patch_settings applies only the fields it lists and drops the
// rest, so every field the page sends must be one of them.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, it, expect } from 'vitest';

const here = path.dirname(fileURLToPath(import.meta.url));
const settingsSource = fs.readFileSync(path.join(here, 'settings.js'), 'utf8');
const libSource = fs.readFileSync(path.resolve(here, '../../src-tauri/src/lib.rs'), 'utf8');

/** The body of `async function saveNow()` in settings.js. */
function saveNowBody() {
    const start = settingsSource.indexOf('async function saveNow()');
    expect(start).toBeGreaterThan(-1);
    const end = settingsSource.indexOf('\n    }\n', start);
    return settingsSource.slice(start, end);
}

describe('settings page save', () => {
    it('sends a patch, not a full snapshot', () => {
        const body = saveNowBody();
        // With the patch the fields below are assigned to as its payload.
        expect(body).toMatch(/invoke\(COMMANDS\.PATCH_SETTINGS,\s*\{\s*patch\s*\}\)/);
        expect(body).toMatch(/const patch = \{\}/);
        expect(body).not.toContain('COMMANDS.SAVE_SETTINGS');
        expect(body).not.toContain('COMMANDS.GET_SETTINGS');
    });

    it('sends only fields patch_settings applies', () => {
        const sent = [...saveNowBody().matchAll(/patch\.([a-z_]+)\s*=/g)].map((m) => m[1]);
        expect(sent.length).toBeGreaterThan(5);
        const patchable = new Set([...libSource.matchAll(/patch_field!\((\w+)\)/g)].map((m) => m[1]));
        expect(sent.filter((field) => !patchable.has(field))).toEqual([]);
        // Apply & Restart passes the stored arguments to the restart.
        expect(sent).toContain('custom_args');
        // Every setting the page owns: one that stops being sent fails here.
        expect([...new Set(sent)].sort()).toEqual([
            'auto_update',
            'auto_update_client',
            'autostart',
            'close_to_tray',
            'custom_args',
            'failover_enabled',
            'hide_timeout_nodes',
            'lightweight_mode',
            'silent_start',
            'theme',
        ]);
    });

    it('leaves the stored autostart preference alone in portable builds', () => {
        const line = saveNowBody().split('\n').find((l) => l.includes('patch.autostart'));
        expect(line).toBeDefined();
        expect(line).toContain('!isPortable');
    });

    it('saves the autostart choice, not what the switch shows from a pending or failed read', () => {
        // A save of another setting while the state read is pending, or after
        // it read off because the startup repair failed, must not store off.
        const line = saveNowBody().split('\n').find((l) => l.includes('patch.autostart'));
        expect(line).toContain('settings.autostart');
        expect(line).not.toContain('autostartToggle.checked');
    });

    it('lets a later click or reset decide the autostart choice when an earlier change finishes late', () => {
        const start = settingsSource.indexOf("autostartToggle?.addEventListener('change'");
        expect(start).toBeGreaterThan(-1);
        const handler = settingsSource.slice(start, settingsSource.indexOf('\n        });\n', start));
        expect(handler).toMatch(/const change = \+\+autostartChanges;/);
        // Checked after the registration call, before the choice is written.
        const disable = handler.indexOf('await disableAutoStart()');
        expect(disable).toBeGreaterThan(-1);
        const guard = handler.indexOf('if (autostartChanges !== change) return;');
        expect(guard).toBeGreaterThan(disable);
        expect(guard).toBeLessThan(handler.indexOf('settings.autostart = enabled'));
        // A failed save is reported, not shown as saved.
        expect(handler).toMatch(/if \(!\(await save\(\)\)\)/);
        // Restore Defaults counts as a later change.
        expect(settingsSource).toMatch(/const change = \+\+autostartChanges;\s*autostartToggle\.checked = false;/);
    });

    it('puts the autostart choice back to what a superseded change left registered when the newest one fails', () => {
        const start = settingsSource.indexOf("autostartToggle?.addEventListener('change'");
        const handler = settingsSource.slice(start, settingsSource.indexOf('\n        });\n', start));
        // Every change that goes through is recorded, before the superseded check.
        const disable = handler.indexOf('await disableAutoStart()');
        expect(disable).toBeGreaterThan(-1);
        const confirmed = handler.indexOf('autostartConfirmed = autostartRegistered = enabled;');
        expect(confirmed).toBeGreaterThan(disable);
        expect(confirmed).toBeLessThan(handler.indexOf('if (autostartChanges !== change) return;'));
        // The newest change failing restores the choice and saves it.
        const failure = handler.slice(handler.indexOf('} catch (err) {'));
        expect(failure).toMatch(/if \(autostartChanges === change\) \{[\s\S]*settings\.autostart = autostartConfirmed;[\s\S]*await save\(\)/);
    });

    it('keeps a saved autostart choice of on when turning it on fails', () => {
        const start = settingsSource.indexOf("autostartToggle?.addEventListener('change'");
        const handler = settingsSource.slice(start, settingsSource.indexOf('\n        });\n', start));
        const failure = handler.slice(handler.indexOf('} catch (err) {'));
        // Only an off left registered by a failed turn-off may lower the choice.
        expect(failure).toContain('if (!!settings.autostart !== autostartConfirmed && (autostartConfirmed || !enabled)) {');
    });

    it('applies the Restore Defaults autostart readback only when no click came after it', () => {
        const start = settingsSource.indexOf('let still = autostartRegistered;');
        expect(start).toBeGreaterThan(-1);
        const block = settingsSource.slice(start, settingsSource.indexOf('autostartToggle.checked = autostartRegistered = still;', start));
        expect(block).toContain('if (autostartChanges === change) {');
    });

    it('falls back to the last known registration and choice when the Restore Defaults readback fails', () => {
        const start = settingsSource.indexOf('let still = autostartRegistered;');
        const block = settingsSource.slice(start, settingsSource.indexOf("resetTo('autostart', choice);", start) + 40);
        expect(block).toContain('let choice = autostartConfirmed;');
        expect(block).toContain('still = choice = await readAutoStartEnabled();');
        expect(block).toMatch(/autostartConfirmed = choice;\s*resetTo\('autostart', choice\);/);
        expect(settingsSource).not.toContain('let still = !!resetBase.autostart;');
    });

    it('shows what is registered, not the opposite of the click, when the newest change fails', () => {
        const start = settingsSource.indexOf("autostartToggle?.addEventListener('change'");
        const handler = settingsSource.slice(start, settingsSource.indexOf('\n        });\n', start));
        const failure = handler.slice(handler.indexOf('} catch (err) {'));
        expect(failure).toMatch(/if \(autostartChanges === change\) \{[\s\S]*autostartToggle\.checked = autostartRegistered;/);
        expect(failure).not.toContain('autostartToggle.checked = !enabled');
        // The registered state follows the startup read too.
        expect(settingsSource).toMatch(/if \(autostartChanges !== sentAt\) return;\s*autostartToggle\.checked = autostartRegistered = enabled;/);
    });

    it('leaves autostart to a click made after Restore Defaults was confirmed', () => {
        const confirmAt = settingsSource.indexOf('const autostartAtConfirm = autostartChanges;');
        expect(confirmAt).toBeGreaterThan(settingsSource.indexOf('if (!confirmed) return;'));
        expect(confirmAt).toBeLessThan(settingsSource.indexOf('await pauseCoreToggles()'));
        expect(settingsSource).toMatch(/if \(autostartToggle && autostartChanges === autostartAtConfirm\) \{\s*const change = \+\+autostartChanges;/);
    });

    it('keeps a startup choice made after confirming when Restore Defaults re-reads the stored settings', () => {
        const start = settingsSource.indexOf('const fresh = await invoke(COMMANDS.GET_SETTINGS);');
        expect(start).toBeGreaterThan(-1);
        const block = settingsSource.slice(start, settingsSource.indexOf('const resetBase', start));
        expect(block).toMatch(/const autostartChoice = settings\.autostart;[\s\S]*Object\.assign\(settings, fresh\);[\s\S]*settings\.autostart = autostartChoice;/);
    });

    it('turns the autostart choice off in Restore Defaults only once the OS disable succeeded', () => {
        const start = settingsSource.indexOf('if (autostartToggle && autostartChanges === autostartAtConfirm) {');
        const block = settingsSource.slice(start, settingsSource.indexOf('let still = autostartRegistered;', start));
        expect(block).toMatch(/await disableAutoStart\(\);[\s\S]*if \(autostartChanges === change\) resetTo\('autostart', false\);/);
        expect(block.lastIndexOf("resetTo('autostart', false)")).toBeGreaterThan(block.indexOf('await disableAutoStart();'));
        expect(settingsSource).toContain("if (isPortable) resetTo('autostart', false);");
    });

    it('reads the registration again when the newest switch change fails', () => {
        const start = settingsSource.indexOf("autostartToggle?.addEventListener('change'");
        const handler = settingsSource.slice(start, settingsSource.indexOf('\n        });\n', start));
        const failure = handler.slice(handler.indexOf('} catch (err) {'));
        const read = failure.indexOf('await readAutoStartEnabled()');
        expect(read).toBeGreaterThan(-1);
        expect(read).toBeLessThan(failure.indexOf('autostartToggle.checked = autostartRegistered;'));
        expect(failure).toMatch(/if \(autostartChanges === change\) autostartConfirmed = autostartRegistered = now;/);
    });
});
