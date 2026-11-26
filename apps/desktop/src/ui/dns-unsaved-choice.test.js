import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('./settings-helpers.js', () => ({
    getSetting: vi.fn(),
    saveSetting: vi.fn(async () => {}),
    saveSettingChecked: vi.fn(),
    saveSettingsChecked: vi.fn(),
}));

import { getSetting, saveSettingChecked, saveSettingsChecked } from './settings-helpers.js';
import { persistDnsChoice, dnsRewriteWanted, forgetUnsavedDnsChoice, rememberUnsavedDnsChoice } from './dns-shared.js';

describe('DNS rewrite choice that could not be saved', () => {
    beforeEach(() => {
        forgetUnsavedDnsChoice();
        vi.mocked(getSetting).mockResolvedValue(true);
        vi.mocked(saveSettingChecked).mockReset();
    });

    it('re-applies follow the switch, not the stale saved "on"', async () => {
        vi.mocked(saveSettingChecked).mockRejectedValueOnce(new Error('disk full'));
        await expect(persistDnsChoice(false)).resolves.toBe(false);
        await expect(dnsRewriteWanted()).resolves.toBe(false);
    });

    it('reads the setting again once a later save succeeds', async () => {
        vi.mocked(saveSettingChecked).mockRejectedValueOnce(new Error('disk full'));
        await persistDnsChoice(false);
        vi.mocked(saveSettingChecked).mockResolvedValueOnce(undefined);
        await expect(persistDnsChoice(true)).resolves.toBe(true);
        await expect(dnsRewriteWanted()).resolves.toBe(true);
    });

    it.each([false, true])('keeps newer intent after an older save settles (rejected=%s)', async (rejected) => {
        let finish = () => {};
        vi.mocked(getSetting).mockResolvedValue(false);
        vi.mocked(saveSettingChecked).mockImplementationOnce(() => new Promise((resolve, reject) => {
            finish = () => rejected ? reject(new Error('disk full')) : resolve(undefined);
        }));
        rememberUnsavedDnsChoice(false);
        const pending = persistDnsChoice(false);
        try {
            await vi.waitFor(() => expect(saveSettingChecked).toHaveBeenCalledOnce());
            rememberUnsavedDnsChoice(true);
            finish();
            await expect(pending).resolves.toBe(!rejected);
            await expect(dnsRewriteWanted()).resolves.toBe(true);
        } finally { finish(); await pending; }
    });

    it('keeps an off intent when restoration is cancelled before its queued save', async () => {
        const { queueSmartConfigWrite } = await import('./settings/auto-switch.js');
        let release;
        const blocker = queueSmartConfigWrite(() => new Promise((resolve) => { release = resolve; }));
        const cancel = new AbortController();
        rememberUnsavedDnsChoice(false);
        vi.mocked(saveSettingsChecked).mockClear();
        let eligible;
        vi.mocked(saveSettingsChecked).mockImplementationOnce(async (_patch, shouldSave) => {
            eligible = shouldSave();
        });
        const pending = persistDnsChoice(false, cancel.signal);
        try {
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            cancel.abort();
            release();
            await blocker;
            await expect(pending).resolves.toBe(false);
            expect(eligible).toBe(false);
            await expect(dnsRewriteWanted()).resolves.toBe(false);
        } finally { release?.(); await blocker; await pending; }
    });

    it('reads the setting again after another save wrote the choice', async () => {
        vi.mocked(saveSettingChecked).mockRejectedValueOnce(new Error('disk full'));
        await persistDnsChoice(false);
        forgetUnsavedDnsChoice();
        await expect(dnsRewriteWanted()).resolves.toBe(true);
    });

    it('skips a queued older choice after a newer unsaved choice is recorded', async () => {
        const { queueSmartConfigWrite } = await import('./settings/auto-switch.js');
        let release;
        const blocker = queueSmartConfigWrite(() => new Promise((resolve) => { release = resolve; }));
        rememberUnsavedDnsChoice(false);
        const saving = persistDnsChoice(false);
        try {
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            rememberUnsavedDnsChoice(true);
            release();
            await blocker;
            await expect(saving).resolves.toBe(false);
            expect(saveSettingChecked).not.toHaveBeenCalled();
            await expect(dnsRewriteWanted()).resolves.toBe(true);
        } finally { release?.(); await blocker; await saving; }
    });
});
