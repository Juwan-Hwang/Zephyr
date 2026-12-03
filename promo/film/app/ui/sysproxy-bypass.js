// @ts-check
/**
 * System proxy bypass list (#1477): the hosts and domains the system proxy
 * skips, as stored in settings.json, and the string `enable_sysproxy` takes.
 *
 * settings.json keeps two fields:
 *  - `sys_proxy_bypass`: the user's own entries (string[]), one per host or domain;
 *  - `sys_proxy_bypass_local`: whether local network addresses are skipped too
 *    (null/absent: the default, on).
 *
 * The backend joins nothing itself: Windows writes the string as
 * `ProxyOverride` (entries separated by `;`), macOS and GNOME split it on `,`.
 *
 * @module ui/sysproxy-bypass
 */

import { invoke } from '../api.js';
import { COMMANDS } from '@zephyr/shared';
import { saveSettingsChecked } from './settings-helpers.js';

/** @typedef {'windows' | 'macos' | 'linux'} BypassPlatform */
/** @typedef {{ custom: string[], includeLocal: boolean }} BypassSettings */

/** Most entries kept; the Windows registry value and the GNOME key stay small. */
export const BYPASS_MAX_ENTRIES = 500;

/**
 * Local network addresses in each platform's own syntax. Windows' list is the
 * one the backend used before the list could be edited, so the default stays
 * the same there.
 * @type {Record<BypassPlatform, readonly string[]>}
 */
export const LOCAL_BYPASS = {
    windows: [
        '<local>', 'localhost', '127.*', '10.*',
        ...Array.from({ length: 16 }, (_, i) => `172.${16 + i}.*`),
        '192.168.*',
    ],
    // `*.local` and `169.254/16` are macOS' own defaults, kept when the list is written.
    macos: ['localhost', '127.0.0.1', '127.0.0.0/8', '10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16', '*.local', '169.254/16'],
    linux: ['localhost', '127.0.0.0/8', '::1', '10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16'],
};

/** @type {Record<BypassPlatform, string>} */
const SEPARATOR = { windows: ';', macos: ',', linux: ',' };

/**
 * The platform the bypass string is written for, from the user agent.
 * @param {string} [ua]
 * @returns {BypassPlatform}
 */
export function bypassPlatform(ua = typeof navigator === 'undefined' ? '' : navigator.userAgent) {
    const lower = ua.toLowerCase();
    if (lower.includes('windows')) return 'windows';
    if (lower.includes('mac')) return 'macos';
    return 'linux';
}

/**
 * Split raw bypass input into trimmed, quote-free entries with case-insensitive
 * deduplication. When `maxEntries` is finite, stops once that many entries are kept.
 * @param {string | readonly unknown[] | null | undefined} input
 * @param {number} [maxEntries]
 * @returns {string[]}
 */
function normalizeBypassEntries(input, maxEntries = BYPASS_MAX_ENTRIES) {
    /** @type {string[]} */
    let parts = [];
    if (typeof input === 'string') {
        parts = input.split(/[\s,;]+/);
    } else if (Array.isArray(input)) {
        parts = input.flatMap((v) => (typeof v === 'string' ? v.split(/[\s,;]+/) : []));
    }
    const seen = new Set();
    /** @type {string[]} */
    const out = [];
    const encoder = typeof TextEncoder === 'undefined' ? null : new TextEncoder();
    for (const raw of parts) {
        const cleaned = raw.trim().replace(/['"\\]/g, '');
        const entry = Array.from(cleaned)
            .filter((ch) => {
                const code = ch.codePointAt(0) ?? 0;
                return code >= 0x20 && !(code >= 0x7f && code <= 0x9f);
            })
            .join('');
        if (!entry) continue;
        if ((encoder ? encoder.encode(entry).length : entry.length) > 256) continue;
        const key = entry.toLowerCase();
        if (seen.has(key)) continue;
        seen.add(key);
        out.push(entry);
        if (out.length >= maxEntries) break;
    }
    return out;
}

/**
 * Entries from text the user typed: one per line (commas, semicolons and
 * spaces also separate, so a pasted list works), trimmed, blanks dropped,
 * duplicates (any letter case) dropped keeping the first. Quotes are dropped:
 * GNOME's list cannot hold them.
 * @param {string | readonly unknown[] | null | undefined} input
 * @returns {string[]}
 */
export function parseBypassEntries(input) {
    return normalizeBypassEntries(input, BYPASS_MAX_ENTRIES);
}

/**
 * The bypass preferences held in a settings.json object.
 * @param {unknown} settings
 * @returns {BypassSettings}
 */
export function readBypassSettings(settings) {
    /** @type {Record<string, unknown>} */
    const s = settings && typeof settings === 'object' ? /** @type {any} */ (settings) : {};
    const local = s.sys_proxy_bypass_local;
    return {
        custom: parseBypassEntries(/** @type {any} */ (s.sys_proxy_bypass)),
        includeLocal: typeof local === 'boolean' ? local : true,
    };
}

/**
 * The string `enable_sysproxy` takes: local addresses first (when on), then
 * the user's entries, without repeats, joined with the platform's separator.
 * Empty when nothing is skipped.
 * @param {BypassSettings} prefs
 * @param {BypassPlatform} [platform]
 * @returns {string}
 */
export function buildBypassString(prefs, platform = bypassPlatform()) {
    const local = prefs.includeLocal ? LOCAL_BYPASS[platform] : [];
    const custom = parseBypassEntries(prefs.custom);
    const entries = normalizeBypassEntries([...local, ...custom], Number.POSITIVE_INFINITY);
    return entries.join(SEPARATOR[platform]);
}

/**
 * The bypass preferences saved in settings.json.
 * @returns {Promise<BypassSettings>}
 */
export async function loadBypassSettings() {
    return readBypassSettings(await invoke(COMMANDS.GET_SETTINGS));
}

/**
 * Save the bypass preferences as one patch. Rejects when the write fails.
 * @param {BypassSettings} prefs
 * @returns {Promise<BypassSettings>} what was saved (normalized)
 */
export async function saveBypassSettings(prefs) {
    const saved = { custom: parseBypassEntries(prefs.custom), includeLocal: !!prefs.includeLocal };
    await saveSettingsChecked({
        sys_proxy_bypass: saved.custom,
        sys_proxy_bypass_local: saved.includeLocal,
    });
    return saved;
}

/**
 * The bypass string for the saved preferences. Rejects when the settings
 * cannot be read so re-applying a just-saved list never silently falls back
 * to the backend's built-in defaults.
 * @returns {Promise<string>}
 */
export async function strictBypassString() {
    return buildBypassString(await loadBypassSettings());
}

/**
 * The bypass string for the saved preferences, or null when they cannot be
 * read (the backend then applies its own default list).
 * @returns {Promise<string|null>}
 */
export async function currentBypassString() {
    try {
        return await strictBypassString();
    } catch {
        return null;
    }
}
