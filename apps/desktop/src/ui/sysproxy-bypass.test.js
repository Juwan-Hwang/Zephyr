// @ts-nocheck
import { describe, it, expect, vi, beforeEach } from 'vitest';

const api = { invoke: vi.fn() };
vi.mock('../api.js', () => api);
vi.mock('./cache.js', () => ({ invalidateSettingsCache: vi.fn() }));
vi.mock('../utils/logger.js', () => ({
    settingsLogger: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() },
}));
vi.mock('@zephyr/shared', () => ({
    COMMANDS: { GET_SETTINGS: 'get_settings', PATCH_SETTINGS: 'patch_settings' },
}));

const {
    LOCAL_BYPASS,
    BYPASS_MAX_ENTRIES,
    bypassPlatform,
    parseBypassEntries,
    readBypassSettings,
    buildBypassString,
    loadBypassSettings,
    saveBypassSettings,
    currentBypassString,
} = await import('./sysproxy-bypass.js');

describe('parseBypassEntries', () => {
    it('trims, drops blank lines and keeps order', () => {
        expect(parseBypassEntries('  a.com \n\n\t b.local\r\n   \n10.0.0.0/8\n')).toEqual(['a.com', 'b.local', '10.0.0.0/8']);
    });

    it('drops duplicates in any letter case, keeping the first', () => {
        expect(parseBypassEntries('Example.com\nexample.com\nEXAMPLE.COM\nfoo')).toEqual(['Example.com', 'foo']);
    });

    it('also splits a pasted list on commas, semicolons and spaces', () => {
        expect(parseBypassEntries('a.com, b.com;c.com d.com')).toEqual(['a.com', 'b.com', 'c.com', 'd.com']);
    });

    it('drops quotes', () => {
        expect(parseBypassEntries(`'a.com'\n"b.com"\n''`)).toEqual(['a.com', 'b.com']);
    });

    it('takes an array and ignores what is not a string', () => {
        expect(parseBypassEntries([' x ', 1, null, 'x', 'y'])).toEqual(['x', 'y']);
        expect(parseBypassEntries(undefined)).toEqual([]);
        expect(parseBypassEntries(null)).toEqual([]);
    });

    it('keeps at most BYPASS_MAX_ENTRIES', () => {
        const many = Array.from({ length: BYPASS_MAX_ENTRIES + 20 }, (_, i) => `h${i}.com`).join('\n');
        expect(parseBypassEntries(many)).toHaveLength(BYPASS_MAX_ENTRIES);
    });
});

describe('bypassPlatform', () => {
    it('reads the platform from the user agent', () => {
        expect(bypassPlatform('Mozilla/5.0 (Windows NT 10.0; Win64; x64)')).toBe('windows');
        expect(bypassPlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)')).toBe('macos');
        expect(bypassPlatform('Mozilla/5.0 (X11; Linux x86_64)')).toBe('linux');
    });
});

describe('buildBypassString', () => {
    it('Windows: local list first, joined with ;', () => {
        const s = buildBypassString({ custom: ['*.corp.example.com', '10.20.*'], includeLocal: true }, 'windows');
        expect(s.split(';')).toEqual([...LOCAL_BYPASS.windows, '*.corp.example.com', '10.20.*']);
        // The list the backend applied before the list was editable.
        expect(LOCAL_BYPASS.windows.join(';')).toBe(
            '<local>;localhost;127.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.20.*;172.21.*;172.22.*;172.23.*;172.24.*;172.25.*;172.26.*;172.27.*;172.28.*;172.29.*;172.30.*;172.31.*;192.168.*'
        );
    });

    it('macOS and Linux: joined with , as the backend splits them', () => {
        expect(buildBypassString({ custom: ['a.com'], includeLocal: true }, 'macos'))
            .toBe([...LOCAL_BYPASS.macos, 'a.com'].join(','));
        expect(buildBypassString({ custom: ['a.com'], includeLocal: true }, 'linux'))
            .toBe([...LOCAL_BYPASS.linux, 'a.com'].join(','));
    });

    it('without local addresses only the custom entries remain', () => {
        expect(buildBypassString({ custom: ['a.com', 'b.com'], includeLocal: false }, 'windows')).toBe('a.com;b.com');
        expect(buildBypassString({ custom: ['a.com', 'b.com'], includeLocal: false }, 'linux')).toBe('a.com,b.com');
    });

    it('is empty when nothing is skipped', () => {
        expect(buildBypassString({ custom: [], includeLocal: false }, 'macos')).toBe('');
    });

    it('does not repeat a custom entry the local list has', () => {
        expect(buildBypassString({ custom: ['LOCALHOST', 'a.com'], includeLocal: true }, 'linux'))
            .toBe([...LOCAL_BYPASS.linux, 'a.com'].join(','));
    });

    it('keeps all 500 custom entries when local bypass is enabled', () => {
        const custom = Array.from({ length: 500 }, (_, i) => `host-${i}.example`);
        const out = buildBypassString({ custom, includeLocal: true }, 'linux').split(',');
        expect(out).toHaveLength(LOCAL_BYPASS.linux.length + 500);
        expect(out.at(-1)).toBe('host-499.example');
    });
});

describe('readBypassSettings', () => {
    it('defaults: no entries, local addresses on', () => {
        expect(readBypassSettings({})).toEqual({ custom: [], includeLocal: true });
        expect(readBypassSettings({ sys_proxy_bypass_local: null })).toEqual({ custom: [], includeLocal: true });
        expect(readBypassSettings(null)).toEqual({ custom: [], includeLocal: true });
    });

    it('reads the saved fields', () => {
        expect(readBypassSettings({ sys_proxy_bypass: ['a.com', ' a.com ', 'b.com'], sys_proxy_bypass_local: false }))
            .toEqual({ custom: ['a.com', 'b.com'], includeLocal: false });
    });
});

describe('settings read and write', () => {
    beforeEach(() => {
        api.invoke.mockReset();
    });

    it('loads from GET_SETTINGS', async () => {
        api.invoke.mockResolvedValue({ sys_proxy_bypass: ['x.com'], sys_proxy_bypass_local: true });
        await expect(loadBypassSettings()).resolves.toEqual({ custom: ['x.com'], includeLocal: true });
        expect(api.invoke).toHaveBeenCalledWith('get_settings');
    });

    it('saves both fields in one normalized patch', async () => {
        api.invoke.mockResolvedValue(undefined);
        const saved = await saveBypassSettings({ custom: [' a.com', '', 'A.com', 'b.com '], includeLocal: false });
        expect(saved).toEqual({ custom: ['a.com', 'b.com'], includeLocal: false });
        expect(api.invoke).toHaveBeenCalledWith('patch_settings', {
            patch: { sys_proxy_bypass: ['a.com', 'b.com'], sys_proxy_bypass_local: false },
        });
    });

    it('rejects when the write fails', async () => {
        api.invoke.mockRejectedValue(new Error('disk full'));
        await expect(saveBypassSettings({ custom: ['a.com'], includeLocal: true })).rejects.toThrow('disk full');
    });

    it('currentBypassString builds from the saved settings', async () => {
        api.invoke.mockResolvedValue({ sys_proxy_bypass: ['a.com'], sys_proxy_bypass_local: false });
        await expect(currentBypassString()).resolves.toBe('a.com');
    });

    it('currentBypassString is null when settings cannot be read', async () => {
        api.invoke.mockRejectedValue(new Error('ipc'));
        await expect(currentBypassString()).resolves.toBeNull();
    });
});
