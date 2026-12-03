import { describe, it, expect, vi, beforeEach } from 'vitest';
import { configUpdateOutcome } from './config-update.js';

describe('configUpdateOutcome', () => {
    it('reports a full save with a hot reload as applied', () => {
        expect(configUpdateOutcome({
            files_saved: true, run_config_saved: true, profile_saved: true,
            hot_reload_success: true, message: 'Configuration saved and applied successfully',
        })).toBe('applied');
    });

    it('reports a full save without a hot reload as needing a restart', () => {
        expect(configUpdateOutcome({
            files_saved: true, profile_saved: true, hot_reload_success: false, message: 'Configuration saved.',
        })).toBe('restart');
        expect(configUpdateOutcome({ files_saved: true, profile_saved: true,
            hot_reload_success: false, reload_unconfirmed: true })).toBe('unconfirmed');
    });

    it('reports a profile that did not take the patch as partial after a hot reload, failed without one', () => {
        const result = {
            files_saved: false, run_config_saved: true, profile_saved: false,
            profile_error: 'it could not be parsed or merged', hot_reload_success: true,
            message: 'Changes applied. Run config saved, but profile sample.yaml could not be updated',
        };
        expect(configUpdateOutcome(result)).toBe('partial');
        // Neither live nor kept: a start rebuilds the run config from the profile.
        expect(configUpdateOutcome({ ...result, hot_reload_success: false })).toBe('failed');
        // A reload the core took without confirming it may still apply: not
        // reported as a definite failure, the change stays to save again.
        expect(configUpdateOutcome({ ...result, hot_reload_success: false, reload_unconfirmed: true })).toBe('unconfirmed');
    });

    it('keeps reading results without the profile fields', () => {
        expect(configUpdateOutcome({ files_saved: true, hot_reload_success: true, message: '' })).toBe('applied');
        expect(configUpdateOutcome(null)).toBe('restart');
    });
});

describe('updateConfigThenSync', () => {
    let configUpdateIsCurrent;
    let recordConfigUpdate;
    let updateConfigThenSync;
    beforeEach(async () => {
        vi.resetModules();
        ({ configUpdateIsCurrent, recordConfigUpdate, updateConfigThenSync } = await import('./config-update.js'));
    });

    it('does not let a definite rejection supersede a delayed confirmed runtime', async () => {
        const current = { reload_revision: 100, hot_reload_success: true };
        const rejected = { reload_revision: 101, hot_reload_success: false, reload_unconfirmed: false };
        await updateConfigThenSync({}, { update: async () => current, sync: async () => {} });
        await updateConfigThenSync({}, { update: async () => rejected, sync: async () => {} });
        expect(configUpdateIsCurrent(current)).toBe(true);
    });
    it('keeps a delayed old reply from superseding a newer native reload', async () => {
        let finish;
        const older = { reload_revision: 100, reload_unconfirmed: true, hot_reload_success: false };
        const newer = { reload_revision: 101, hot_reload_success: true };
        const pending = updateConfigThenSync({}, { update: async () => older,
            sync: () => new Promise((resolve) => { finish = resolve; }) });
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            expect(configUpdateIsCurrent(older)).toBe(true);
            await updateConfigThenSync({}, { update: async () => newer, sync: async () => {} });
            finish();
            expect(await pending).toBe(older);
            expect(configUpdateIsCurrent(older)).toBe(false);
            expect(configUpdateIsCurrent(newer)).toBe(true);
        } finally { finish?.(); await pending; }
    });
    it('returns the update result even when the refresh afterwards fails', async () => {
        const result = { files_saved: true, profile_saved: true, hot_reload_success: true, message: '' };
        const onSyncError = vi.fn();
        const update = vi.fn(async () => result);
        const sync = vi.fn(async () => { throw new Error('core busy'); });
        await expect(updateConfigThenSync({ ipv6: true }, { update, sync, onSyncError })).resolves.toBe(result);
        expect(update).toHaveBeenCalledWith({ ipv6: true });
        expect(onSyncError).toHaveBeenCalledWith(expect.objectContaining({ message: 'core busy' }));
    });

    it('still returns the update result when reporting the failed refresh throws', async () => {
        const result = { files_saved: true, profile_saved: true, hot_reload_success: true, message: '' };
        const sync = vi.fn(async () => { throw new Error('core busy'); });
        const onSyncError = vi.fn(() => { throw new Error('no translations'); });
        await expect(updateConfigThenSync({}, { update: async () => result, sync, onSyncError })).resolves.toBe(result);
        expect(onSyncError).toHaveBeenCalled();
    });

    it('rejects when the update itself fails, without a refresh', async () => {
        const sync = vi.fn(async () => {});
        await expect(updateConfigThenSync({}, { update: async () => { throw new Error('refused'); }, sync })).rejects.toThrow('refused');
        expect(sync).not.toHaveBeenCalled();
    });

    it.each([false, true])('direct rules reloads supersede a delayed settings sync (unconfirmed=%s)', async (unconfirmed) => {
        const base = 100;
        const older = { reload_revision: base, hot_reload_success: true };
        let finish;
        const saving = updateConfigThenSync({}, { update: async () => older,
            sync: () => new Promise((resolve) => { finish = resolve; }) });
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            const rules = { reload_revision: base + 1, hot_reload_success: !unconfirmed, reload_unconfirmed: unconfirmed };
            recordConfigUpdate(rules);
            finish();
            await saving;
            expect(configUpdateIsCurrent(older)).toBe(false);
            expect(configUpdateIsCurrent(rules)).toBe(true);
        } finally { finish?.(); await saving; }
    });
});
