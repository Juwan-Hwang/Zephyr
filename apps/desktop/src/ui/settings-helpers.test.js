import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('../api.js', () => ({
    invoke: vi.fn(),
}));

vi.mock('./cache.js', () => ({
    invalidateSettingsCache: vi.fn(),
}));

vi.mock('../utils/logger.js', () => ({
    settingsLogger: { warn: vi.fn(), info: vi.fn(), error: vi.fn(), debug: vi.fn() },
}));

import { invoke } from '../api.js';
import { invalidateSettingsCache } from './cache.js';
import { settingsLogger } from '../utils/logger.js';
import { saveSetting, saveSettingChecked, saveSettings, saveSettingsChecked, inSettingsSaveQueue, getSetting, portPatchError, loadedToggleState } from './settings-helpers.js';

const invokeMock = /** @type {import('vitest').Mock} */ (invoke);

beforeEach(() => {
    vi.clearAllMocks();
    invokeMock.mockResolvedValue(undefined);
});

describe('saveSetting', () => {
    it('checks a guarded single-field save only when its queued write can start', async () => {
        let release;
        let current = true;
        const blocking = inSettingsSaveQueue(() => new Promise((resolve) => { release = resolve; }));
        const saving = saveSettingChecked('dns_rewrite_enabled', false, () => current);
        try {
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            current = false;
            release();
            await Promise.all([blocking, saving]);
            expect(invokeMock).not.toHaveBeenCalled();
        } finally { release?.(); await Promise.all([blocking, saving]); }
    });
    it('sends a single-key patch and invalidates the settings cache', async () => {
        await saveSetting('tun_enabled', true);
        expect(invokeMock).toHaveBeenCalledWith('patch_settings', { patch: { tun_enabled: true } });
        expect(invalidateSettingsCache).toHaveBeenCalledTimes(1);
    });

    it('passes null through to clear a field', async () => {
        await saveSetting('mode', null);
        expect(invokeMock).toHaveBeenCalledWith('patch_settings', { patch: { mode: null } });
    });

    it('writes in call order even when earlier writes are slower', async () => {
        /** @type {string[]} */
        const done = [];
        invokeMock.mockImplementation((_cmd, { patch }) => {
            const key = Object.keys(patch)[0];
            const delay = key === 'first' ? 30 : 0;
            return new Promise(resolve => setTimeout(() => { done.push(key); resolve(undefined); }, delay));
        });
        const a = saveSetting('first', 1);
        const b = saveSetting('second', 2);
        await Promise.all([a, b]);
        expect(done).toEqual(['first', 'second']);
    });

    it('logs failures without rejecting or breaking later writes', async () => {
        invokeMock.mockRejectedValueOnce(new Error('backend down'));
        await expect(saveSetting('theme_mode', 'dark')).resolves.toBeUndefined();
        expect(settingsLogger.warn).toHaveBeenCalledTimes(1);
        expect(invalidateSettingsCache).not.toHaveBeenCalled();

        await saveSetting('theme_mode', 'light');
        expect(invokeMock).toHaveBeenLastCalledWith('patch_settings', { patch: { theme_mode: 'light' } });
        expect(invalidateSettingsCache).toHaveBeenCalledTimes(1);
    });
});

describe('saveSettings', () => {
    it('sends all fields in one atomic patch', async () => {
        await saveSettings({ theme_mode: 'dark', tun_enabled: false });
        expect(invokeMock).toHaveBeenCalledTimes(1);
        expect(invokeMock).toHaveBeenCalledWith('patch_settings', { patch: { theme_mode: 'dark', tun_enabled: false } });
        expect(invalidateSettingsCache).toHaveBeenCalledTimes(1);
    });

    it('shares the write queue with saveSetting', async () => {
        /** @type {string[]} */
        const order = [];
        invokeMock.mockImplementation((_cmd, { patch }) => {
            const keys = Object.keys(patch).join('+');
            const delay = keys === 'a' ? 30 : 0;
            return new Promise(resolve => setTimeout(() => { order.push(keys); resolve(undefined); }, delay));
        });
        await Promise.all([saveSetting('a', 1), saveSettings({ b: 2, c: 3 })]);
        expect(order).toEqual(['a', 'b+c']);
    });

    it('swallows and logs errors', async () => {
        invokeMock.mockRejectedValueOnce(new Error('nope'));
        await expect(saveSettings({ x: 1 })).resolves.toBeUndefined();
        expect(settingsLogger.warn).toHaveBeenCalledTimes(1);
    });
});

describe('saveSettingsChecked', () => {
    it('does not let a newer save overtake a dispatched write after its caller aborts', async () => {
        const abort = new AbortController();
        let finish;
        invokeMock.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const first = saveSettingsChecked({ dns_rewrite_enabled: true }, () => !abort.signal.aborted);
        let next;
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            abort.abort();
            next = saveSettingsChecked({ dns_rewrite_enabled: false });
            for (let i = 0; i < 8; i++) await Promise.resolve();
            expect(invokeMock).toHaveBeenCalledTimes(1);
            finish();
            await Promise.all([first, next]);
            expect(invokeMock).toHaveBeenLastCalledWith('patch_settings', { patch: { dns_rewrite_enabled: false } });
        } finally { finish?.(); await Promise.all([first, next]); }
    });
    it('does not dispatch a restoration cancelled behind another settings write', async () => {
        let release;
        const earlier = inSettingsSaveQueue(() => new Promise((resolve) => { release = resolve; }));
        const abort = new AbortController();
        const restore = saveSettingsChecked({ dns_rewrite_enabled: false }, () => !abort.signal.aborted);
        try {
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            abort.abort();
            release();
            await Promise.all([earlier, restore]);
            expect(invokeMock).not.toHaveBeenCalled();
        } finally { release?.(); await Promise.all([earlier, restore]); }
    });

    it('drops a queued editor save invalidated by a successful reset', async () => {
        let version = 0;
        const reset = inSettingsSaveQueue(async () => { version += 1; });
        const stale = saveSettingsChecked({ speed_test_url: 'https://old.example/file' }, () => version === 0);
        await Promise.all([reset, stale]);
        expect(invokeMock).not.toHaveBeenCalled();
    });

    it('keeps an editor save when the reset failed before invalidating it', async () => {
        const reset = inSettingsSaveQueue(async () => { throw new Error('reset failed'); });
        const stale = saveSettingsChecked({ speed_test_url: 'https://edited.example/file' }, () => true);
        await expect(reset).rejects.toThrow('reset failed');
        await stale;
        expect(invokeMock).toHaveBeenCalledWith('patch_settings', { patch: { speed_test_url: 'https://edited.example/file' } });
    });
    it('rejects when the write fails, and later writes still run', async () => {
        invokeMock.mockRejectedValueOnce(new Error('nope'));
        await expect(saveSettingsChecked({ x: 1 })).rejects.toThrow('nope');
        expect(invalidateSettingsCache).not.toHaveBeenCalled();
        await expect(saveSettingsChecked({ y: 2 })).resolves.toBeUndefined();
        expect(invokeMock).toHaveBeenLastCalledWith('patch_settings', { patch: { y: 2 } });
        expect(invalidateSettingsCache).toHaveBeenCalledTimes(1);
    });
});

describe('getSetting', () => {
    it('returns the stored value', async () => {
        invokeMock.mockResolvedValue({ mode: 'global' });
        await expect(getSetting('mode', 'rule')).resolves.toBe('global');
        expect(invokeMock).toHaveBeenCalledWith('get_settings');
    });

    it('returns the fallback for null or missing fields', async () => {
        invokeMock.mockResolvedValue({ mode: null });
        await expect(getSetting('mode', 'rule')).resolves.toBe('rule');
        await expect(getSetting('missing', 42)).resolves.toBe(42);
    });

    it('keeps falsy-but-set values instead of using the fallback', async () => {
        invokeMock.mockResolvedValue({ tun_enabled: false, port: 0, name: '' });
        await expect(getSetting('tun_enabled', true)).resolves.toBe(false);
        await expect(getSetting('port', 7890)).resolves.toBe(0);
        await expect(getSetting('name', 'x')).resolves.toBe('');
    });

    it('propagates backend errors to the caller', async () => {
        invokeMock.mockRejectedValue(new Error('ipc failed'));
        await expect(getSetting('mode', 'rule')).rejects.toThrow('ipc failed');
    });
});

describe('portPatchError', () => {
    it('accepts distinct ports with one proxy port on', () => {
        expect(portPatchError([7890, 0], 7890, 0)).toBeNull();
    });
    it('refuses, in order: out of range, no proxy port, a shared port', () => {
        expect(portPatchError([70000, 0], 70000, 0)?.key).toBe('portRangeError');
        expect(portPatchError([Number.NaN, 1080], Number.NaN, 1080)?.key).toBe('portRangeError');
        expect(portPatchError([0, 0], 0, 0)?.key).toBe('portAllDisabledError');
        expect(portPatchError([7890, 7890], 7890, 7890)?.key).toBe('portDuplicateError');
        // A shown Redir/TProxy port counts like the others.
        expect(portPatchError([7890, 0, 7890], 7890, 0)?.key).toBe('portDuplicateError');
    });
});

describe('loadedToggleState', () => {
    it('shows the saved preference first', () => {
        expect(loadedToggleState(false, true, () => true)).toBe(false);
        expect(loadedToggleState(true, false, () => false)).toBe(true);
    });

    it('falls back to the core config only when it was read', () => {
        expect(loadedToggleState(null, true, () => true)).toBe(true);
        expect(loadedToggleState(undefined, true, () => false)).toBe(false);
        // Unset and not read: unknown, the switch keeps what it shows.
        expect(loadedToggleState(null, false, () => true)).toBeNull();
    });
});
