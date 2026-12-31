// @ts-check
import { describe, it, expect, vi } from 'vitest';
import { COMMANDS } from '@zephyr/shared';
import { dropSavedReservedArgs, findReservedCoreArg, parseCustomArgs, reservedCoreArgOf, RESERVED_CORE_ARG } from './core-args.js';
import { translations } from '../i18n.js';

describe('custom core arguments', () => {
    it('reads the box one argument per line, trimmed, without blank lines', () => {
        expect(parseCustomArgs('  -m \n\n--log-level=debug\n   ')).toEqual(['-m', '--log-level=debug']);
        expect(parseCustomArgs('')).toEqual([]);
    });

    it('asks the backend for the first reserved argument', async () => {
        const invoke = vi.fn().mockResolvedValue('-ext-ui=ui');
        await expect(findReservedCoreArg(invoke, ['-m', '-ext-ui=ui'])).resolves.toBe('-ext-ui');
        expect(invoke).toHaveBeenCalledWith(COMMANDS.FIND_RESERVED_CORE_ARG, { args: ['-m', '-ext-ui=ui'] });
    });

    it('saves as before when nothing is reserved, there is nothing to check, or the check fails', async () => {
        const none = vi.fn().mockResolvedValue(null);
        await expect(findReservedCoreArg(none, ['-m'])).resolves.toBeNull();
        const unused = vi.fn();
        await expect(findReservedCoreArg(unused, [])).resolves.toBeNull();
        expect(unused).not.toHaveBeenCalled();
        const failing = vi.fn().mockRejectedValue(new Error('ipc down'));
        await expect(findReservedCoreArg(failing, ['-d'])).resolves.toBeNull();
    });

    it('drops only the reserved saved arguments before a retry', async () => {
        const invoke = vi.fn(async (/** @type {string} */ cmd, /** @type {any} */ args) => {
            if (cmd === COMMANDS.GET_SETTINGS) return { custom_args: ['-m', '-ext-ui=ui', '--log-level=debug'] };
            if (cmd === COMMANDS.FIND_RESERVED_CORE_ARG) return args.args[0].startsWith('-ext-ui') ? args.args[0] : null;
            return null;
        });
        await dropSavedReservedArgs(invoke);
        expect(invoke).toHaveBeenCalledWith(COMMANDS.PATCH_SETTINGS, { patch: { custom_args: ['-m', '--log-level=debug'] } });

        const apart = vi.fn(async (/** @type {string} */ cmd, /** @type {any} */ args) => {
            if (cmd === COMMANDS.GET_SETTINGS) return { custom_args: ['-ext-ui', 'dashboard', '-m'] };
            if (cmd === COMMANDS.FIND_RESERVED_CORE_ARG) return args.args[0] === '-ext-ui' ? '-ext-ui' : null;
            return null;
        });
        await dropSavedReservedArgs(apart);
        expect(apart).toHaveBeenCalledWith(COMMANDS.PATCH_SETTINGS, { patch: { custom_args: ['-m'] } });

        const adjacent = vi.fn(async (/** @type {string} */ cmd, /** @type {any} */ args) => {
            if (cmd === COMMANDS.GET_SETTINGS) return { custom_args: ['-ext-ui', '-m', '-secret', ' ', 'x', '--log-level=debug'] };
            if (cmd === COMMANDS.FIND_RESERVED_CORE_ARG) return ['-ext-ui', '-secret'].includes(args.args[0]) ? args.args[0] : null;
            return null;
        });
        await dropSavedReservedArgs(adjacent);
        // The core reads `-ext-ui -m` as the UI directory `-m`, so `-m` goes too.
        expect(adjacent).toHaveBeenCalledWith(COMMANDS.PATCH_SETTINGS, { patch: { custom_args: ['--log-level=debug'] } });

        const clean = vi.fn(async (/** @type {string} */ cmd) => (cmd === COMMANDS.GET_SETTINGS ? { custom_args: ['-m'] } : null));
        await dropSavedReservedArgs(clean);
        expect(clean).not.toHaveBeenCalledWith(COMMANDS.PATCH_SETTINGS, expect.anything());
    });

    it('recognizes the backend error that names a reserved argument', () => {
        expect(reservedCoreArgOf(`${RESERVED_CORE_ARG}: -d`)).toBe('-d');
        expect(reservedCoreArgOf(new Error('reserved_core_arg: --secret=x'))).toBe('--secret');
        expect(reservedCoreArgOf('Core start failed: reserved_core_arg: -ext-ctl-pipe')).toBe('-ext-ctl-pipe');
        expect(reservedCoreArgOf('TUN service: invalid_request: bad')).toBeNull();
        expect(reservedCoreArgOf(undefined)).toBeNull();
    });

    it('has a message naming the argument in every language', () => {
        for (const [lang, table] of Object.entries(translations)) {
            const strings = /** @type {Record<string, unknown>} */ (table);
            for (const key of ['customArgsReserved', 'coreStartReservedArg']) {
                expect(typeof strings[key], `${lang}.${key}`).toBe('string');
                expect(String(strings[key]), `${lang}.${key}`).toContain('@@arg@@');
            }
        }
    });
});
