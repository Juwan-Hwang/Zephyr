// @ts-check
/**
 * Custom core arguments (Settings → Custom Startup Arguments).
 *
 * The app starts the core with its own directory, config, controller and
 * secret on every platform, and the Windows TUN service applies the same
 * rule. An argument that would override those (`-d`, `-f`, `-config`,
 * `-ext-ctl*`, `-ext-ui`, `-secret`, with one or two dashes, alone or as
 * `=value`) is refused when it is saved, and a start with one already saved
 * fails with an error that names it. The rule itself lives in the backend
 * (`zephyr_service::core_args`): this module only asks it and words its
 * answer.
 *
 * @module ui/core-args
 */

import { COMMANDS } from '@zephyr/shared';

/** Prefix of the backend error for a reserved argument (`reserved_core_arg: <arg>`). */
export const RESERVED_CORE_ARG = 'reserved_core_arg';

const RESERVED_RE = /reserved_core_arg: (\S[^\n]*)/;

/**
 * The flag alone, without a value written with `=`: a secret pasted as
 * `--secret=x` is never shown or logged.
 * @param {string} arg
 * @returns {string}
 */
function flagName(arg) {
    const at = arg.indexOf('=');
    return at < 0 ? arg : arg.slice(0, at);
}

/**
 * The box's text as arguments: one per line, trimmed, blank lines dropped.
 * @param {string} text
 * @returns {string[]}
 */
export function parseCustomArgs(text) {
    return String(text ?? '').split('\n').map((a) => a.trim()).filter(Boolean);
}

/**
 * The reserved argument a backend error names, if it is that error.
 * @param {unknown} error - a rejected invoke's value (string or Error)
 * @returns {string | null}
 */
export function reservedCoreArgOf(error) {
    const text = typeof error === 'string'
        ? error
        : String(/** @type {any} */ (error)?.message ?? error ?? '');
    const match = RESERVED_RE.exec(text);
    return match ? flagName(match[1].trim()) : null;
}

/**
 * Remove every reserved argument from the saved custom arguments, with its
 * value when that is the next argument (the startup banner's Retry for a
 * start that failed on one: Settings is not wired yet while the core is
 * down). Other arguments are kept as they are.
 * @param {(cmd: string, args?: Record<string, unknown>) => Promise<any>} invoke
 * @returns {Promise<void>}
 */
export async function dropSavedReservedArgs(invoke) {
    const settings = await invoke(COMMANDS.GET_SETTINGS);
    const saved = Array.isArray(settings?.custom_args) ? settings.custom_args.map(String) : [];
    /** @type {string[]} */
    const kept = [];
    for (let i = 0; i < saved.length; i++) {
        const arg = saved[i];
        if (!(await findReservedCoreArg(invoke, [arg]))) {
            kept.push(arg);
        } else if (!arg.includes('=')) {
            // Every reserved flag takes a value: written apart (`-ext-ui`,
            // then `ui`), the next non-blank argument goes too, or the core
            // would stop reading its flags at it. The core (Go's `flag`)
            // takes it as the value even when it starts with `-`, so it goes
            // too (same rule as the settings migration).
            while (i + 1 < saved.length && !saved[i + 1].trim()) i++;
            if (i + 1 < saved.length) i++;
        }
    }
    if (kept.length !== saved.length) {
        await invoke(COMMANDS.PATCH_SETTINGS, { patch: { custom_args: kept } });
    }
}

/**
 * Ask the backend for the first reserved argument in `args`.
 * @param {(cmd: string, args?: Record<string, unknown>) => Promise<any>} invoke
 * @param {string[]} args
 * @returns {Promise<string | null>} null when none is reserved, or when the
 *   check itself failed (the save, and every start, check again).
 */
export async function findReservedCoreArg(invoke, args) {
    if (!args.length) return null;
    try {
        const found = await invoke(COMMANDS.FIND_RESERVED_CORE_ARG, { args });
        return typeof found === 'string' && found ? flagName(found) : null;
    } catch {
        return null;
    }
}
