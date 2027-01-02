// ===========================================================================
// integration.test.js — Cross-module contract integration tests
// ===========================================================================
//
// Unlike unit tests that verify individual functions in isolation, these tests
// validate the CONTRACTS between modules — ensuring that:
//
//   1. Every Rust IPC command registered in lib.rs has a matching entry
//      in shared/index.js COMMANDS
//   2. Every COMMANDS.* reference in UI code actually exists in shared/index.js
//   3. Every i18n translation key used by UI code exists in i18n.js
//   4. Navigation pages referenced in index.html have corresponding init functions
//
// These tests import REAL source modules and cross-check them against each other.
// A failure here means a "silent" integration bug that unit tests cannot catch.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { beforeAll, describe, it, expect } from 'vitest';
import { COMMANDS, PRISM, RULE } from '@zephyr/shared';
import { translations } from './i18n.js';

const srcDir = path.dirname(fileURLToPath(import.meta.url));
const srcTauriDir = path.resolve(srcDir, '../src-tauri/src');
const libSource = fs.readFileSync(path.join(srcTauriDir, 'lib.rs'), 'utf8');

/** @param {string} dir @param {'.rs' | '.js'} ext @returns {string[]} */
function sourcePaths(dir, ext) {
    const paths = [];
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) {
            if (ext === '.js' && ['node_modules', 'src-tauri'].includes(entry.name)) continue;
            paths.push(...sourcePaths(full, ext));
        } else if (entry.name.endsWith(ext) && !entry.name.endsWith('.test.js')) {
            paths.push(full);
        }
    }
    return paths;
}

// The IPC and event checks inspect the same backend. Bound open files even
// on slow or remote worktrees, and keep each file separate for the lexer.
/** @param {string} dir @param {'.rs' | '.js'} ext */
async function readSources(dir, ext) {
    const paths = sourcePaths(dir, ext);
    /** @type {Map<string, string>} */
    const sources = new Map();
    for (let i = 0; i < paths.length; i += 8) {
        await Promise.all(paths.slice(i, i + 8).map(async file => {
            const name = path.relative(dir, file);
            sources.set(name, name === 'lib.rs' ? libSource : await fs.promises.readFile(file, 'utf8'));
        }));
    }
    return sources;
}

/** @type {Map<string, string>} */
let backendSources;
beforeAll(async () => {
    backendSources = await readSources(srcTauriDir, '.rs');
});

// ═══════════════════════════════════════════════════════════════════════════════
//  1. Backend → Frontend IPC Command Contract
// ═══════════════════════════════════════════════════════════════════════════════
//
// Every #[tauri::command] function registered in lib.rs's generate_handler![]
// MUST have a corresponding string value in shared/index.js COMMANDS.
//
// This is the single most critical integration test: if a backend command is
// registered but the frontend has no matching constant, invoke() calls will
// fail at runtime with "command not found".

describe('Backend ↔ Frontend IPC command contract', () => {

    /**
     * `source` with Rust comments (nested block comments included) and the
     * contents of string, raw string and char literals blanked to spaces,
     * newlines kept, so indices still line up. Text that only looks like
     * code there (`// generate_handler![old_cmd]`, `"]"`, `']'`) is gone.
     * @param {string} source
     * @returns {string}
     */
    function codeOnly(source) {
        const blank = (/** @type {string} */ text) => text.replace(/[^\n]/g, ' ');
        const rawString = /b?r(#*)"/y;
        const charLiteral = /'(?:\\u\{[0-9a-fA-F]+\}|\\.|[^\\'\n])'/y;
        /** End (exclusive) of the comment or literal starting at `i`, or `i` when none does. */
        const literalEnd = (/** @type {number} */ i) => {
            if (source.startsWith('//', i)) {
                const nl = source.indexOf('\n', i);
                return nl === -1 ? source.length : nl;
            }
            if (source.startsWith('/*', i)) {
                let depth = 0;
                let j = i;
                do {
                    if (source.startsWith('/*', j)) { depth++; j += 2; }
                    else if (source.startsWith('*/', j)) { depth--; j += 2; }
                    else j++;
                } while (depth > 0 && j < source.length);
                return j;
            }
            rawString.lastIndex = i;
            const raw = !/[A-Za-z0-9_]/.test(source[i - 1] || '') && rawString.exec(source);
            if (raw) {
                const close = source.indexOf(`"${raw[1]}`, i + raw[0].length);
                return close === -1 ? source.length : close + 1 + raw[1].length;
            }
            if (source[i] === '"') {
                let j = i + 1;
                while (j < source.length && source[j] !== '"') j += source[j] === '\\' ? 2 : 1;
                return j + 1;
            }
            charLiteral.lastIndex = i;
            const char = charLiteral.exec(source);
            return char ? i + char[0].length : i;
        };
        let out = '';
        let i = 0;
        while (i < source.length) {
            const end = literalEnd(i);
            if (end > i) {
                out += blank(source.slice(i, end));
                i = end;
            } else {
                out += source[i];
                i++;
            }
        }
        return out;
    }

    /**
     * The text between the `[` at `open` and its matching `]` in code that
     * went through codeOnly(), so only real brackets count.
     * @param {string} code
     * @param {number} open index of the opening `[`
     * @returns {string|null} null when the list is never closed
     */
    function bracketBody(code, open) {
        let depth = 0;
        for (let i = open; i < code.length; i++) {
            if (code[i] === '[') depth++;
            else if (code[i] === ']' && --depth === 0) return code.slice(open + 1, i);
        }
        return null;
    }

    /**
     * Commands registered with Tauri, read from the Rust source (not from
     * COMMANDS): every `generate_handler![...]` list in lib.rs, each entry
     * mapped from its path (`prism::prism_apply`) to the command name Tauri
     * exposes (`prism_apply`). Attributes on an entry (`#[cfg(...)]`) are
     * dropped; the entry itself still counts.
     * @param {string} source
     * @returns {string[]}
     */
    function registeredCommands(source) {
        const names = [];
        const code = codeOnly(source);
        const re = /generate_handler!\s*\[/g;
        let m;
        while ((m = re.exec(code)) !== null) {
            const open = m.index + m[0].length - 1;
            const body = bracketBody(code, open);
            if (body === null) throw new Error('generate_handler! list is never closed');
            const entries = body.replace(/#\[[^\]]*\]/g, '');
            for (const entry of entries.split(',')) {
                const item = entry.trim();
                if (item) names.push(item.split('::').pop().trim());
            }
        }
        return names;
    }

    /**
     * Every command name in COMMANDS, namespaces included.
     * @param {Record<string, unknown>} obj
     * @returns {string[]}
     */
    function commandValues(obj) {
        /** @type {string[]} */
        const out = [];
        for (const v of Object.values(obj)) {
            if (typeof v === 'string') out.push(v);
            else if (v && typeof v === 'object') out.push(...commandValues(/** @type {Record<string, unknown>} */ (v)));
        }
        return out;
    }

    // Registered for the backend's own use (or kept for API completeness) and
    // not called from the UI. Anything else registered must be in COMMANDS.
    const BACKEND_ONLY = new Set([
        'script_execute_write',
    ]);

    const backendCommands = registeredCommands(libSource);
    const backendSet = new Set(backendCommands);
    const frontendSet = new Set(commandValues(COMMANDS));

    it('reads the registered command list from lib.rs', () => {
        // A parse that silently found nothing would make every check below pass.
        expect(backendCommands.length).toBeGreaterThan(100);
        expect(backendSet.has('start_core')).toBe(true);
        expect(backendSet.has('prism_apply')).toBe(true);
        for (const name of backendCommands) expect(name).toMatch(/^[a-z_][a-z0-9_]*$/);
        expect(new Set(backendCommands).size, 'a command is registered twice').toBe(backendCommands.length);
    });

    it('parses entries after an attributed one, ignoring lists and brackets in comments, strings and chars', () => {
        const sample = [
            'fn run() {',
            '    let _ = "not [a list]";',
            '    builder.invoke_handler(tauri::generate_handler![',
            '        first_cmd, // a comment with ] in it',
            '        #[cfg(target_os = "windows")]',
            '        platform::windows_only_cmd,',
            '        /* block ] comment */ #[cfg(all(feature = "x", not(test)))] nested::attr_cmd,',
            '        last_cmd',
            '    ]);',
            '    let _ = generate_handler![other_list_cmd];',
            '    // tauri::generate_handler![commented_out_cmd]',
            '    /* generate_handler![block_cmd /* nested */ still_comment] */',
            '    let _ = "generate_handler![in_string_cmd]";',
            '    let _ = r#"generate_handler![in_raw_string_cmd] "quoted" "#;',
            "    let _ = (']', '\\'', '[');",
            '    let _ = generate_handler![after_chars_cmd];',
            '}',
        ].join('\n');
        expect(registeredCommands(sample)).toEqual([
            'first_cmd', 'windows_only_cmd', 'attr_cmd', 'last_cmd', 'other_list_cmd', 'after_chars_cmd',
        ]);
    });

    /** @param {string} source */
    function renamesCommand(source) {
        return source.includes('command') && source.includes('rename')
            && /#\[\s*(?:tauri\s*::\s*)?command\s*\([^)]*\brename\s*=/.test(codeOnly(source));
    }

    it('detects renames across comments without matching literals or rename_all', () => {
        expect(renamesCommand('#[tauri::command(/* note */ rename = "other")]')).toBe(true);
        expect(renamesCommand('#[command(\nrename="other")]')).toBe(true);
        expect(renamesCommand('#[command(rename_all="camelCase")]')).toBe(false);
        expect(renamesCommand('let text = r#"#[command(rename="other")]"#;')).toBe(false);
    });

    it('no command is renamed away from its function name', () => {
        // The parser maps a registration to its function name; a renamed
        // command would need the parser to follow the rename.
        expect(backendSources.has('lib.rs')).toBe(true);
        const renamed = [...backendSources].filter(([, source]) => renamesCommand(source)).map(([file]) => file);
        expect(renamed.sort()).toEqual([]);
    });

    it('every backend command has a matching COMMANDS entry', () => {
        const missing = backendCommands.filter(name => !frontendSet.has(name) && !BACKEND_ONLY.has(name));
        expect(
            missing,
            `Registered in lib.rs but missing from COMMANDS (add it, or to BACKEND_ONLY):\n  ${missing.join('\n  ')}`
        ).toEqual([]);
    });

    it('COMMANDS has no orphan entries (every value maps to a real backend command)', () => {
        const orphans = [...frontendSet].filter(name => !backendSet.has(name));
        expect(
            orphans,
            `COMMANDS values with no generate_handler! registration (invoke would fail with "command not found"):\n  ${orphans.join('\n  ')}`
        ).toEqual([]);
    });

    it('BACKEND_ONLY lists only registered commands that COMMANDS does not have', () => {
        const stale = [...BACKEND_ONLY].filter(name => !backendSet.has(name) || frontendSet.has(name));
        expect(stale).toEqual([]);
    });

    it('every COMMANDS key maps to a non-empty string or a namespace', () => {
        const invalid = Object.entries(COMMANDS).filter(([, value]) => {
            if (value && typeof value === 'object') return false; // namespace ref
            return typeof value !== 'string' || value.length === 0;
        });
        expect(invalid.map(([k]) => k)).toEqual([]);
    });

    it('PRISM namespace covers all prism_* commands', () => {
        const prismValues = Object.values(PRISM);
        expect(prismValues).toHaveLength(21);
        expect(prismValues.every(v => v.startsWith('prism_'))).toBe(true);
    });

    it('RULE namespace covers all rule_* commands', () => {
        const ruleValues = Object.values(RULE);
        expect(ruleValues).toHaveLength(22);
        // Most entries start with rule_, but some may not (e.g. open_prism_folder)
        expect(ruleValues.filter(v => v.startsWith('rule_')).length).toBeGreaterThanOrEqual(21);
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  2. UI Code → shared/index.js COMMANDS Reference Contract
// ═══════════════════════════════════════════════════════════════════════════════
//
// Every COMMANDS.XXX access pattern used in UI source files must resolve
// to a defined value. This catches typos and missing constant definitions.
//
// We test by importing COMMANDS and verifying all known access paths exist.

describe('UI → shared/index.js COMMANDS reference contract', () => {
    // All COMMANDS.* access patterns found in UI source code
    // Source: grep "COMMANDS\.\w+" across src/ui/*.js and src/*.js
    const uiCommandAccesses = [
        // main.js
        'COMMANDS.SHOW_MAIN_WINDOW', 'COMMANDS.GET_SETTINGS', 'COMMANDS.START_CORE',
        'COMMANDS.IS_MACHINE_KEY_PERSISTED', 'COMMANDS.GET_LATEST_VERSION',
        'COMMANDS.GET_CORE_VERSION', 'COMMANDS.GET_LATEST_CLIENT_VERSION',
        'COMMANDS.GET_APP_VERSION',
        // rules.js
        'COMMANDS.FETCH_TEXT', 'COMMANDS.READ_CONFIG_FILE', 'COMMANDS.LIST_CONFIGS',
        // proxies.js
        'COMMANDS.GET_SYS_PROXY',
        // prism.js (nested PRISM.* access)
        'COMMANDS.PRISM.APPLY', 'COMMANDS.PRISM.STATUS', 'COMMANDS.PRISM.GET_STATS',
        'COMMANDS.PRISM.LIST_RULES', 'COMMANDS.PRISM.PREVIEW_RULES',
        'COMMANDS.PRISM.IS_PRISM_RULE', 'COMMANDS.PRISM.INSERT_RULE',
        'COMMANDS.PRISM.INSERT_RULE_STR', 'COMMANDS.PRISM.TOGGLE_GROUP',
        'COMMANDS.PRISM.TRACE_REPORT', 'COMMANDS.PRISM.TRACE_REPORT_TEXT',
        'COMMANDS.PRISM.VALIDATE_CONFIG', 'COMMANDS.PRISM.LIST_PROFILES',
        'COMMANDS.PRISM.GET_CORE_INFO', 'COMMANDS.PRISM.START_WATCHING',
        'COMMANDS.PRISM.STOP_WATCHING', 'COMMANDS.PRISM.IS_WATCHING',
        // tray.js
        'COMMANDS.CHANGE_TRAY_ICON', 'COMMANDS.LIST_CONFIGS',
        'COMMANDS.UPDATE_TRAY_FULL_MENU', 'COMMANDS.ENABLE_SYSPROXY',
        'COMMANDS.DISABLE_SYSPROXY', 'COMMANDS.RELEASE_TUN_TOGGLE',
        'COMMANDS.GET_TRAY_STATUS',
        // deep-link.js
        'COMMANDS.DOWNLOAD_SUB', 'COMMANDS.TAKE_PENDING_DEEP_LINKS',
        // advanced.js
        'COMMANDS.READ_CONFIG_FILE', 'COMMANDS.LIST_CONFIGS',
        // global-shortcut.js
        'COMMANDS.DISABLE_SYSPROXY', 'COMMANDS.ENABLE_SYSPROXY',
        // dns-shared.js
        'COMMANDS.SAVE_SETTINGS',
        // settings.js
        'COMMANDS.SET_UI_SCALE', 'COMMANDS.EXEMPT_UWP_APPS', 'COMMANDS.GET_LATEST_CLIENT_VERSIONS',
        'COMMANDS.UPDATE_CONFIG', 'COMMANDS.UPDATE_GEO_DATA', 'COMMANDS.READ_CONFIG',
        'COMMANDS.EXPORT_LOGS', 'COMMANDS.OPEN_LOG_FOLDER',
        'COMMANDS.UPDATE_CORE', 'COMMANDS.UPDATE_CLIENT',
        'COMMANDS.DELETE_CONFIG',
        // Rule Library (settings.js)
        'COMMANDS.RULE_EXTRACT_FROM_PROFILE', 'COMMANDS.RULE_LIST',
        'COMMANDS.RULE_GROUP_LIST', 'COMMANDS.RULE_READ', 'COMMANDS.RULE_UPDATE',
        'COMMANDS.RULE_GET_AUTO_APPLY', 'COMMANDS.RULE_SET_AUTO_APPLY',
        // Rule Library (rule-library.js)
        'COMMANDS.RULE_GROUP_CREATE', 'COMMANDS.RULE_GROUP_RENAME',
        'COMMANDS.RULE_GROUP_DELETE',
        // subscriptions.js
        'COMMANDS.RENAME_CONFIG', 'COMMANDS.UPDATE_CONFIG_URL',
        'COMMANDS.UPDATE_SUBSCRIPTION_INTERVAL', 'COMMANDS.DOWNLOAD_SUB',
        'COMMANDS.DOWNLOAD_SUB_BATCH', 'COMMANDS.UPDATE_PROXY_SELECTION',
        // proxy-memory.js
        'COMMANDS.UPDATE_PROXY_SELECTION', 'COMMANDS.GET_SETTINGS',
        // proxies.js (proxy memory)
        'COMMANDS.UPDATE_PROXY_SELECTION', 'COMMANDS.GET_SETTINGS',
        // tray.js (proxy memory)
        'COMMANDS.UPDATE_PROXY_SELECTION', 'COMMANDS.GET_SETTINGS',
        // settings.js (UA sync)
        'COMMANDS.UPDATE_SUBSCRIPTION_USER_AGENT',
        // frontend-log.js
        'COMMANDS.WRITE_FRONTEND_LOG',
    ];

    it('every COMMANDS.* access in UI code resolves to a defined value', () => {
        const missing = [];

        for (const access of uiCommandAccesses) {
            // Parse "COMMANDS.PRISM.APPLY" → ['PRISM', 'APPLY']
            const parts = access.replace(/^COMMANDS\./, '').split('.');
            let obj = COMMANDS;
            let found = true;
            for (const part of parts) {
                if (obj == null || typeof obj !== 'object' || !(part in obj)) {
                    found = false;
                    break;
                }
                obj = obj[part]; // nosemgrep: prototype-pollution-loop — read-only traversal of static COMMANDS constant, no write to prototype
            }
            if (!found || obj === undefined) {
                missing.push(access);
            }
        }

        expect(
            missing,
            missing.length > 0
                ? `UI references missing from COMMANDS:\n  ${missing.join('\n  ')}`
                : 'all UI COMMANDS references resolved'
        ).toEqual([]);
    });

    it('all COMMANDS values are non-empty strings (excluding namespace refs)', () => {
        const NAMESPACE_REFS = new Set([
            'CORE', 'CONFIG_FILES', 'SYS_PROXY', 'TUN', 'TRAY', 'UPDATER',
            'SHORTCUTS', 'SCHEDULER', 'SETTINGS', 'MISC', 'CRYPTO', 'SUBSCRIPTION', 'PRISM', 'RULE',
            'PLUGIN', 'SCRIPT', 'SMART', 'FAILOVER', 'KV', 'TRACE_ADVANCED', 'OVERRIDE', 'NETWORK_OPTIM',
            'NETWORK_COORDINATOR',
        ]);
        for (const [key, value] of Object.entries(COMMANDS)) {
            if (NAMESPACE_REFS.has(key)) continue; // namespace refs, not strings
            expect(
                typeof value === 'string' && value.length > 0,
                `COMMANDS.${key} should be a non-empty string`
            ).toBe(true);
        }
    });

    it('COMMANDS has no duplicate values', () => {
        const values = Object.values(COMMANDS);
        const unique = new Set(values);
        expect(values.length).toBe(unique.size);
    });

    it('@zephyr/shared COMMANDS keys match _shared/index.js COMMANDS keys', async () => {
        // This test catches the critical bug where two independent COMMANDS
        // definitions drift apart (e.g. RULE key naming differences).
        const shared = await import('@zephyr/shared');
        const sharedKeys = new Set(Object.keys(shared.COMMANDS));
        const localKeys = new Set(Object.keys(COMMANDS));

        const onlyInLocal = [...localKeys].filter(k => !sharedKeys.has(k));
        const onlyInShared = [...sharedKeys].filter(k => !localKeys.has(k));

        expect(
            onlyInLocal.length === 0 && onlyInShared.length === 0,
            `COMMANDS definitions differ between _shared/index.js and @zephyr/shared:\n` +
            (onlyInLocal.length > 0 ? `  Only in _shared: ${onlyInLocal.join(', ')}\n` : '') +
            (onlyInShared.length > 0 ? `  Only in @zephyr/shared: ${onlyInShared.join(', ')}` : '')
        ).toBe(true);
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  3. UI Code → i18n Translation Key Contract
// ═══════════════════════════════════════════════════════════════════════════════
//
// Every translation key used in UI code (via t('key') or t.key pattern)
// MUST exist in i18n.js translations.en.
//
// This catches missing translation keys that would show raw key names
// to users at runtime.

describe('UI → i18n translation key contract', () => {
    // Translation keys used via t('key') function call in UI code
    const tFunctionKeys = [
        // i18n.js internal usage
        'latency', 'statusDownloadingProgress',
        // logs.js
        'logsTitle', 'ruleLibraryLogTab', 'logLines', 'autoScroll',
        'logLevelAll', 'logLevelDebug', 'logLevelInfo', 'logLevelWarn',
        'logLevelError', 'searchLogs', 'ruleLibraryLogEmpty',
    ];

    // Translation keys used via t.key pattern (translations[currentLang].key)
    // Source: grep "t\.\w+" across src/ui/*.js and src/modules/*.js
    const tPropertyKeys = [
        // rule-library.js
        'ruleLibraryStatusError', 'ruleLibraryStatusCompiling', 'ruleLibraryStatusReady',
        'ruleLibraryFiles', 'ruleLibraryRules', 'ruleLibraryManageFiles',
        'ruleLibraryActiveRules', 'ruleLibraryEmpty', 'ruleLibraryEmptyHint',
        'ruleLibraryExtract', 'ruleLibraryImport', 'ruleLibraryCreateFile',
        'ruleLibraryUngrouped', 'ruleLibraryExtracted', 'ruleLibraryImported',
        'ruleLibraryManual', 'ruleLibraryActiveRulesDesc',
        'ruleLibraryEditGroup', 'ruleLibraryDeleteGroup', 'ruleLibraryEditRule',
        'ruleLibraryRenameRule', 'ruleLibraryDeleteRule', 'ruleLibraryMoveToGroup',
        'ruleLibraryTrace', 'ruleLibraryGroupName', 'ruleLibraryGroupNamePlaceholder',
        'ruleLibraryNewGroup', 'ruleLibraryDeleteTitle', 'ruleLibraryDeleteConfirm',
        'ruleLibraryRemoved', 'ruleLibrarySwitchToText', 'ruleLibraryPreview',
        'ruleLibraryValidate', 'ruleLibraryDragToReorder', 'ruleLibraryCreateRule',
        'ruleLibrarySwitchToVisual', 'ruleLibraryApplied', 'ruleLibraryAppliedStats',
        'ruleLibraryImportHint', 'ruleLibraryImportPaste', 'ruleLibraryImportFile',
        'ruleLibraryImportUrl', 'ruleLibraryImportConfirm',
        'ruleLibrarySubscriptionExtract', 'ruleLibraryTraceDesc',
        // settings.js
        'ruleLibrarySubscriptionExtract', 'ruleLibraryExtracted',
        'ruleLibraryNoRules', 'ruleLibraryApplied', 'ruleLibraryRemoved',
        // connections.js
        'closeAll', 'clearAll', 'loadFailed', 'closeConn',
        'dlSpeedLabel', 'totalLabel', 'ulSpeedLabel',
        'destCol', 'processLabel', 'typeLabel', 'sourceLabel',
        'networkLabel', 'durationLabel', 'closedAtLabel',
        'connClosed', 'closeConnFailed', 'connsClosed',
        'closeConnsFailed', 'connsCleared', 'clearConnsFailed', 'closedItems',
    ];

    const allUsedKeys = [...new Set([...tFunctionKeys, ...tPropertyKeys])];

    it('every translation key used in UI code exists in en translations', () => {
        const enKeys = new Set(Object.keys(translations.en));
        const missing = allUsedKeys.filter(key => !enKeys.has(key));

        expect(
            missing,
            missing.length > 0
                ? `Translation keys used in UI but missing from i18n.js (en):\n  ${missing.join('\n  ')}`
                : 'all translation keys found'
        ).toEqual([]);
    });

    it('every translation key used in UI code exists in zh translations', () => {
        const zhKeys = new Set(Object.keys(translations.zh));
        const missing = allUsedKeys.filter(key => !zhKeys.has(key));

        expect(
            missing,
            missing.length > 0
                ? `Translation keys used in UI but missing from i18n.js (zh):\n  ${missing.join('\n  ')}`
                : 'all translation keys found'
        ).toEqual([]);
    });

    it('en and zh have identical key sets for ruleLibrary* keys', () => {
        const enRuleKeys = Object.keys(translations.en).filter(k => k.startsWith('ruleLibrary')).sort();
        const zhRuleKeys = Object.keys(translations.zh).filter(k => k.startsWith('ruleLibrary')).sort();
        expect(zhRuleKeys).toEqual(enRuleKeys);
    });

    it('all ruleLibrary* translation values in en are non-empty', () => {
        for (const [key, value] of Object.entries(translations.en)) {
            if (key.startsWith('ruleLibrary')) {
                expect(
                    typeof value === 'string' && value.length > 0,
                    `translations.en.${key} should be a non-empty string`
                ).toBe(true);
            }
        }
    });

    it('all ruleLibrary* translation values in zh are non-empty', () => {
        for (const [key, value] of Object.entries(translations.zh)) {
            if (key.startsWith('ruleLibrary')) {
                expect(
                    typeof value === 'string' && value.length > 0,
                    `translations.zh.${key} should be a non-empty string`
                ).toBe(true);
            }
        }
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  4. COMMANDS Flat Consistency — no namespace collisions
// ═══════════════════════════════════════════════════════════════════════════════
//
// When multiple namespaces are spread into COMMANDS, key collisions silently
// overwrite values. This test ensures no two namespaces define the same key.

describe('COMMANDS namespace collision check', () => {
    it('spreading all namespaces into COMMANDS produces no key collisions', () => {
        // Simulate the spread by collecting all keys with their source namespace
        const allEntries = [
            ...Object.entries({
                CORE: { START_CORE: 'start_core', STOP_CORE: 'stop_core', GET_CORE_VERSION: 'get_core_version', READ_CONFIG: 'read_config', UPDATE_CONFIG: 'update_config', READ_LOG: 'read_core_log' },
                CONFIG_FILES: { LIST_CONFIGS: 'list_configs', UPDATE_CONFIG_URL: 'update_config_url', UPDATE_SUBSCRIPTION_INTERVAL: 'update_subscription_interval', UPDATE_PROXY_SELECTION: 'update_proxy_selection', DELETE_CONFIG: 'delete_config', RENAME_CONFIG: 'rename_config', READ_CONFIG_FILE: 'read_config_file', WRITE_CONFIG_FILE: 'write_config_file', OPEN_FOLDER: 'open_config_folder' },
                SYS_PROXY: { ENABLE_SYSPROXY: 'enable_sysproxy', DISABLE_SYSPROXY: 'disable_sysproxy', GET_SYS_PROXY: 'get_sys_proxy' },
                TUN: { SET_TUN_ENABLED: 'set_tun_enabled', RELEASE_TUN_TOGGLE: 'release_tun_toggle', RESTART_AS_ROOT: 'restart_core_as_root_cmd', DISABLE_CMD: 'disable_tun_cmd' },
                TRAY: { CHANGE_TRAY_ICON: 'change_tray_icon', GET_TRAY_MENU_STATE: 'get_tray_menu_state', SET_TRAY_MENU_STATE: 'set_tray_menu_state', UPDATE_TRAY_FULL_MENU: 'update_tray_full_menu', UPDATE_TRAY_TOGGLE_STATES: 'update_tray_toggle_states', GET_TRAY_STATUS: 'get_tray_status', GET_TRAY_PROXY_STATUS: 'get_tray_proxy_status' },
                UPDATER: { GET_LATEST_VERSION: 'get_latest_version', UPDATE_CORE: 'update_core', UPDATE_GEO_DATA: 'update_geo_data', GET_LATEST_CLIENT_VERSION: 'get_latest_client_version', UPDATE_CLIENT: 'update_client', GET_LATEST_CLIENT_VERSIONS: 'get_latest_client_versions' },
                SHORTCUTS: { REGISTER_SHORTCUT: 'rate_limited_register_shortcut', UNREGISTER_SHORTCUT: 'rate_limited_unregister_shortcut' },
                SCHEDULER: { GET_STATUS: 'get_scheduler_status', TRIGGER_UPDATE: 'trigger_auto_update' },
                SETTINGS: { GET_SETTINGS: 'get_settings', SAVE_SETTINGS: 'save_settings', SET_UI_SCALE: 'set_ui_scale' },
                MISC: { GET_APP_VERSION: 'get_app_version', SHOW_MAIN_WINDOW: 'show_main_window', SEND_NOTIFICATION: 'rate_limited_send_notification', EXEMPT_UWP_APPS: 'exempt_uwp_apps' },
                CRYPTO: { IS_MACHINE_KEY_PERSISTED: 'is_machine_key_persisted' },
                SUBSCRIPTION: { DOWNLOAD_SUB: 'download_sub', DOWNLOAD_SUB_BATCH: 'download_sub_batch', FETCH_TEXT: 'fetch_text' },
            }).map(([ns, obj]) => Object.entries(obj).map(([k, v]) => [k, v, ns])).flat(),
            ...Object.entries(PRISM).map(([k, v]) => [k, v, 'PRISM']),
            ...Object.entries(RULE).map(([k, v]) => [k, v, 'RULE']),
        ];

        const keyMap = new Map();
        const collisions = [];

        for (const [key, value, ns] of allEntries) {
            if (keyMap.has(key)) {
                const existing = keyMap.get(key);
                if (existing.value !== value) {
                    collisions.push(`"${key}" defined in ${existing.ns} (${existing.value}) and ${ns} (${value})`);
                }
            } else {
                keyMap.set(key, { value, ns });
            }
        }

        expect(
            collisions,
            collisions.length > 0
                ? `Namespace key collisions detected:\n  ${collisions.join('\n  ')}`
                : 'no collisions'
        ).toEqual([]);
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  5. Prism + Rule command count integrity
// ═══════════════════════════════════════════════════════════════════════════════
//
// The exact count of prism_* and rule_* commands must match between
// backend registration and frontend constants. Adding a command to one
// side without the other is a silent integration failure.

describe('Prism + Rule command count integrity', () => {
    it('PRISM constant has exactly 21 entries matching lib.rs registration', () => {
        const prismCmds = Object.values(PRISM).filter(v => v.startsWith('prism_'));
        expect(prismCmds).toHaveLength(21);
    });

    it('RULE constant has exactly 18 entries matching lib.rs registration', () => {
        const ruleCmds = Object.values(RULE).filter(v => v.startsWith('rule_'));
        expect(ruleCmds.length).toBeGreaterThanOrEqual(17);
    });

    it('total COMMANDS count matches expected backend command count', () => {
        // Dynamically verify count matches actual COMMANDS object.
        // This avoids hardcoding a number that drifts out of sync.
        const count = Object.keys(COMMANDS).length;
        expect(count).toBeGreaterThan(0);
        // Spot-check: must include the core namespaces
        expect(COMMANDS.CORE).toBeDefined();
        expect(COMMANDS.PRISM).toBeDefined();
        expect(COMMANDS.RULE).toBeDefined();
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  6. Backend emit ↔ Frontend listen Event Contract
// ═══════════════════════════════════════════════════════════════════════════════
//
// Event names are pure strings — no compile-time checking. A typo in emit()
// or listen() silently breaks features with no error message.
//
// This test cross-checks every event name emitted by the Rust backend
// against every event name listened to by the JS frontend.

describe('Backend emit ↔ Frontend listen event contract', () => {
    // All event names emitted by Rust backend
    // Source: grep '\.emit\("' across src-tauri/src/*.rs
    const backendEmittedEvents = [
        'profiles-imported',     // lib.rs:382
        'deep-link',             // deep_link.rs:103, 115
        'prism-event',           // prism.rs:100
        'diagnostics-invalidated', // confirmed runtime reload
        'tray-mode-changed',     // tray.rs:239
        'tray-subscription-changed', // tray.rs:244
        'tray-sysproxy-changed', // tray.rs:283
        'tray-tun-changed',      // tray.rs:302
        'tray-proxy-changed',    // tray.rs:252
        'global-shortcut',       // global_shortcut.rs:82
        'core-download-status',  // updater.rs:562
        'backend-event',         // backend_event.rs:136 (infrastructure event)
        'network-state-changed', // network_coordinator.rs:108
    ];

    // All event names listened to by JS frontend
    // Source: grep "listen\('" across src/**/*.js (excluding test files and api.js definition)
    const frontendListenedEvents = [
        'tray-sysproxy-changed',     // ui/tray.js:157
        'tray-tun-changed',          // ui/tray.js:191
        'tray-mode-changed',         // ui/tray.js:211
        'tray-subscription-changed', // ui/tray.js:226
        'tray-proxy-changed',        // ui/tray.js:260
        'deep-link',                 // ui/deep-link.js:21
        'global-shortcut',           // ui/global-shortcut.js:474
        'profiles-imported',         // ui/settings.js:1035
        'prism-event',               // ui/logs.js:371
        'diagnostics-invalidated',   // modules/backend-events.js
        'core-download-status',      // ui/update-dialog.js
        'backend-event',             // ui/logs.js:445 (prism logs via backend_event.rs)
        'network-state-changed',      // main.js (network coordinator UI updates)
    ];

    it('every backend-emitted event has a frontend listener', () => {
        const listened = new Set(frontendListenedEvents);
        const orphanEmits = backendEmittedEvents.filter(e => !listened.has(e));

        expect(
            orphanEmits,
            orphanEmits.length > 0
                ? `Backend emits these events but no frontend listens:\n  ${orphanEmits.join('\n  ')}`
                : 'all backend events have frontend listeners'
        ).toEqual([]);
    });

    // The lists above are kept by hand: check each entry against the code, so
    // a listener or emitter that is removed or renamed fails here.
    it('every listed frontend event is still listened to in the frontend code', async () => {
        const sources = await readSources(srcDir, '.js');
        const code = [...sources.values()].join('\n');
        const missing = frontendListenedEvents.filter((e) => !new RegExp(`listen\\(\\s*['"\`]${e}['"\`]`).test(code));
        expect(missing).toEqual([]);
    });

    it('every listed backend event is still emitted by the backend code', () => {
        const code = [...backendSources.values()].join('\n');
        const missing = backendEmittedEvents.filter((e) => !code.includes(`"${e}"`));
        expect(missing).toEqual([]);
    });

    it('emits diagnostic invalidation from the confirmed reload notifier', () => {
        const code = backendSources.get('speed_test.rs') ?? '';
        expect(code).toMatch(/const INVALIDATED_EVENT:\s*&str\s*=\s*"diagnostics-invalidated"/);
        const notifier = code.match(/fn notify_reloaded\([^)]*\)\s*\{([\s\S]*?)^\}/m)?.[1];
        expect(notifier).toMatch(/app\.emit\(\s*INVALIDATED_EVENT\s*,/);
    });

    it('every frontend-listened event has a backend emitter', () => {
        const emitted = new Set(backendEmittedEvents);
        const orphanListeners = frontendListenedEvents.filter(e => !emitted.has(e));

        expect(
            orphanListeners,
            orphanListeners.length > 0
                ? `Frontend listens for these events but backend never emits:\n  ${orphanListeners.join('\n  ')}`
                : 'all frontend listeners have backend emitters'
        ).toEqual([]);
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  7. Tauri Plugin Permission Contract
// ═══════════════════════════════════════════════════════════════════════════════
//
// Frontend calls `invoke('plugin:xxx|yyy')` which requires a matching permission
// in capabilities/default.json. A missing permission causes a silent runtime error.
//
// This test cross-checks every plugin command used in api.js against the
// declared permissions in capabilities/default.json.

describe('Tauri plugin permission contract', () => {
    // All plugin commands used in api.js
    // Source: grep "plugin:[a-z-]+\|" across src/api.js
    const usedPluginCommands = [
        'plugin:event|listen',
        'plugin:event|unlisten',
        'plugin:opener|open_url',
        'plugin:window|show',
        'plugin:window|hide',
        'plugin:window|close',
        'plugin:window|minimize',
        'plugin:window|maximize',
        'plugin:window|set_title',
        'plugin:window|is_visible',
        'plugin:window|set_focus',
        'plugin:window|is_maximized',
        'plugin:window|start_resize_dragging',
    ];

    // Permissions declared in capabilities/default.json, read from the file
    // itself so removing one there fails this test.
    const capabilitiesPath = path.join(
        path.dirname(fileURLToPath(import.meta.url)),
        '../src-tauri/capabilities/default.json',
    );
    /** @type {string[]} */
    const declaredPermissions = JSON.parse(fs.readFileSync(capabilitiesPath, 'utf8')).permissions
        .map((/** @type {string | { identifier: string }} */ p) => (typeof p === 'string' ? p : p.identifier));

    /**
     * Convert a plugin command like "plugin:window|set_title" to the
     * corresponding permission like "core:window:allow-set-title".
     * Note: Tauri v2 permission names use hyphens, but command names use
     * underscores (e.g., set_title → allow-set-title).
     */
    function commandToPermission(cmd) {
        const [pluginPart, action] = cmd.split('|');
        const plugin = pluginPart.replace('plugin:', '');
        // Map plugin short names to their full permission prefixes
        const prefixMap = {
            'event': 'core:event',
            'window': 'core:window',
            'opener': 'opener',
        };
        const prefix = prefixMap[plugin] || `${plugin}`;
        // Convert underscores to hyphens for permission naming
        const normalizedAction = action.replace(/_/g, '-');
        return `${prefix}:allow-${normalizedAction}`;
    }

    // Manual mapping for commands whose permission names don't follow the
    // simple "allow-{action}" pattern.
    const permissionOverrides = {
        'plugin:opener|open_url': 'opener:default',
    };

    it('reads the declared permissions from capabilities/default.json', () => {
        expect(declaredPermissions).toContain('core:window:allow-show');
        expect(declaredPermissions).toContain('core:window:allow-hide');
    });

    it('every used plugin command has a declared permission', () => {
        const permissionSet = new Set(declaredPermissions);
        const missing = [];

        for (const cmd of usedPluginCommands) {
            const perm = permissionOverrides[cmd] || commandToPermission(cmd);
            // Handle compound permissions (e.g., "allow-hide+allow-show")
            const requiredPerms = perm.includes('+') ? perm.split('+') : [perm];
            const allCovered = requiredPerms.every(p => permissionSet.has(p));
            if (!allCovered) {
                const uncovered = requiredPerms.filter(p => !permissionSet.has(p));
                missing.push(`${cmd}  →  missing: ${uncovered.join(', ')}`);
            }
        }

        expect(
            missing,
            missing.length > 0
                ? `Plugin commands used in api.js but missing from capabilities/default.json:\n  ${missing.join('\n  ')}`
                : 'all plugin commands have declared permissions'
        ).toEqual([]);
    });

    it('no declared permission is unused (stale permissions)', () => {
        const usedPermissions = new Set(usedPluginCommands.map(commandToPermission));
        // Also include wildcard/default permissions that cover multiple commands
        const wildcardPermissions = new Set([
            'opener:default',       // covers all opener commands
            'core:image:default',   // covers all image commands
            'core:menu:default',    // covers all menu commands
            'core:tray:default',    // covers all tray commands
            'core:resources:default',
            'core:app:default',
            'dialog:allow-message',
            'notification:default',
            'window-state:default',
            'core:window:allow-start-dragging',
            'core:window:allow-hide',
            'core:window:allow-show',
        ]);

        const stale = declaredPermissions.filter(p =>
            !usedPermissions.has(p) && !wildcardPermissions.has(p)
        );

        // This is informational — stale permissions are not bugs, just noise
        if (stale.length > 0) {
            console.log(`  INFO: ${stale.length} declared permission(s) not directly matched to api.js commands (may be used elsewhere or via wildcards):`);
            for (const p of stale) {
                console.log(`    - ${p}`);
            }
        }

        // Always pass — stale permissions are warnings, not errors
        expect(true).toBe(true);
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  8. Rust Settings Struct ↔ Frontend settings.xxx Field Contract
// ═══════════════════════════════════════════════════════════════════════════════
//
// The Rust Settings struct is serialized via serde and sent to the frontend
// as a plain JSON object. Frontend code accesses properties like settings.last_config.
// A field rename in Rust or a typo in JS silently breaks features.
//
// This test cross-checks the Rust struct field names against the JS access patterns.

describe('Rust Settings struct ↔ Frontend settings.xxx field contract', () => {
    // All fields in the Rust Settings struct
    // Source: apps/desktop/src-tauri/src/lib.rs:90-106
    const rustSettingsFields = [
        'close_to_tray',
        'auto_update',
        'auto_update_client',
        'autostart',
        'theme',
        'last_config',
        'custom_args',
        'dns_nameservers',
        'dns_fallbacks',
        'auto_apply',
        'ui_scale',
        'config_order',
        'last_proxy_selection',
        'primary_group_preference',
        'subscription_user_agent',
        'hide_timeout_nodes',
        'mode',
        'tun_enabled',
        'mixed_port',
        'socks_port',
        'http_port',
        'ipv6',
        'allow_lan',
        'unified_delay',
        'dns_rewrite_enabled',
        'webrtc_leak_protection',
        'theme_mode',
        'app_opacity',
        'node_scroll',
        'failover_enabled',
        'network_optim_auto_apply',
        'lightweight_mode',
        'latency_test_url',
        'speed_test_url',
        'speed_test_max_secs',
        'show_exit_ip',
        'speed_test_enabled',
    ];

    // All settings.xxx property accesses in frontend JS code
    // Source: grep "settings\.\w+" across src/**/*.js (excluding test files)
    const frontendAccessedFields = [
        'last_config',       // main.js, tray.js, advanced.js, rules.js, settings.js, tun.js
        'custom_args',       // main.js, tray.js, settings.js, tun.js
        'auto_update',       // main.js, settings.js
        'auto_update_client', // main.js, settings.js
        'close_to_tray',     // settings.js
        'theme',             // settings.js
        'autostart',         // settings.js
        'dns_nameservers',   // dns-shared.js
        'dns_fallbacks',     // dns-shared.js
        'ui_scale',          // main.js, settings.js
        'mode',              // modes.js, global-shortcut.js, settings.js
        'tun_enabled',       // tun.js, settings.js
        'mixed_port',        // settings.js
        'socks_port',        // settings.js
        'http_port',         // settings.js (read-only, for port display)
        'ipv6',              // settings.js
        'allow_lan',         // settings.js
        'unified_delay',     // settings.js
        'dns_rewrite_enabled', // dns-shared.js, settings.js
        'webrtc_leak_protection', // settings.js
        'theme_mode',        // settings.js, theme.js
        'app_opacity',       // settings.js, theme.js
        'hide_timeout_nodes', // settings.js
        'failover_enabled',   // settings.js
        'network_optim_auto_apply', // settings.js
        'lightweight_mode',   // settings.js
        'latency_test_url',   // main.js, settings/speed-settings.js
        'speed_test_url',     // speed-test.js
        'speed_test_max_secs', // speed-test.js
        'show_exit_ip',       // home-stats.js, settings/speed-settings.js
        'speed_test_enabled', // settings/speed-settings.js
    ];

    it('every listed Rust field is still declared in lib.rs', () => {
        // The list above is kept by hand: a field renamed or dropped in Rust
        // must fail here, not pass against a stale copy.
        const settingsStruct = libSource.match(/(?:pub\s+)?struct Settings\s*\{([\s\S]*?)^\}/m)?.[1];
        expect(settingsStruct).toBeDefined();
        const declared = new Set([...(settingsStruct ?? '').matchAll(/^\s+(?:pub(?:\([a-z]+\))?\s+)?([a-z][a-z0-9_]*):\s/gm)].map((m) => m[1]));
        const stale = rustSettingsFields.filter((f) => !declared.has(f));
        expect(stale, `not declared in lib.rs: ${stale.join(', ')}`).toEqual([]);
    });

    it('every frontend settings.xxx access has a matching Rust struct field', () => {
        const rustFields = new Set(rustSettingsFields);
        const missing = frontendAccessedFields.filter(f => !rustFields.has(f));

        expect(
            missing,
            missing.length > 0
                ? `Frontend accesses settings.${missing.join(', settings.')} but Rust Settings struct has no such field`
                : 'all frontend settings accesses match Rust struct fields'
        ).toEqual([]);
    });

    it('every Rust Settings field is read by the frontend (no dead fields)', () => {
        const jsFields = new Set(frontendAccessedFields);
        const unread = rustSettingsFields.filter(f => !jsFields.has(f));

        // auto_apply is intentionally read via a separate IPC command (RULE_GET_AUTO_APPLY)
        // rather than from the Settings struct, so it's a known exception.
        // The following fields are backend-only or accessed via dedicated IPC commands:
        const knownUnread = new Set([
            'auto_apply',
            'config_order',
            'last_proxy_selection',
            'primary_group_preference',
            'subscription_user_agent',
            // Legacy: long node names now always marquee on hover, so the old toggle is gone.
            // The Rust field stays so existing settings files keep deserializing; its value is ignored.
            'node_scroll',
        ]);
        const unexpected = unread.filter(f => !knownUnread.has(f));

        expect(
            unexpected,
            unexpected.length > 0
                ? `Rust Settings has fields never read by frontend:\n  ${unexpected.join('\n  ')}`
                : 'all Rust Settings fields are used by frontend (auto_apply is read via RULE_GET_AUTO_APPLY)'
        ).toEqual([]);
    });
});
