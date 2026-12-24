import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { COMMANDS } from '@zephyr/shared';

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('../api.js', () => ({ invoke: mocks.invoke, clearProviderCache: vi.fn() }));
vi.mock('./cache.js', () => ({ invalidateProxiesCache: vi.fn(), invalidateConfigCache: vi.fn() }));
vi.mock('./run-config-cache.js', () => ({ invalidateRunConfigCache: vi.fn() }));
vi.mock('./events.js', () => ({ Bus: { emit: vi.fn() }, Events: { CONFIG_UPDATED: 'config-updated' } }));
vi.mock('../i18n.js', () => ({ t: (key) => key }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));

import {
    scriptGetSandbox,
    scriptSetSandbox,
    scriptGrantPlugin,
    scriptCheckPluginPermission,
} from './prism.js';

const here = dirname(fileURLToPath(import.meta.url));
const read = (rel) => readFileSync(resolve(here, rel), 'utf8');

describe('script sandbox flags only relax the static pre-check', () => {
    beforeEach(() => mocks.invoke.mockReset());

    it('still reads and writes the four flags so existing callers keep working', async () => {
        const flags = { allowNetwork: true, allowFilesystem: true, allowChildProcess: false, allowWorkers: false };
        mocks.invoke.mockResolvedValueOnce(flags);
        await expect(scriptGetSandbox()).resolves.toEqual(flags);
        expect(mocks.invoke).toHaveBeenLastCalledWith(COMMANDS.SCRIPT.GET_SANDBOX);

        mocks.invoke.mockResolvedValueOnce(undefined);
        await scriptSetSandbox(flags);
        expect(mocks.invoke).toHaveBeenLastCalledWith(COMMANDS.SCRIPT.SET_SANDBOX, flags);
    });

    it('sends every argument the backend plugin commands require', async () => {
        mocks.invoke.mockResolvedValue(undefined);
        await scriptGrantPlugin('demo');
        expect(mocks.invoke).toHaveBeenLastCalledWith(COMMANDS.SCRIPT.GRANT_PLUGIN, {
            pluginId: 'demo', allowNetwork: false, allowFilesystem: false,
        });
        await scriptGrantPlugin('demo', { allowNetwork: true });
        expect(mocks.invoke).toHaveBeenLastCalledWith(COMMANDS.SCRIPT.GRANT_PLUGIN, {
            pluginId: 'demo', allowNetwork: true, allowFilesystem: false,
        });
        await scriptCheckPluginPermission('demo', 'filesystem');
        expect(mocks.invoke).toHaveBeenLastCalledWith(COMMANDS.SCRIPT.CHECK_PLUGIN_PERMISSION, {
            pluginId: 'demo', permission: 'filesystem',
        });
    });

    it('no longer asks for a security confirmation as if the flags granted access', () => {
        const src = read('./plugins-smart.js');
        expect(src).not.toContain('sandboxSecurityWarning');
        expect(src).not.toContain('sandbox-allow-');
        expect(src).not.toContain('showConfirmModal');
    });

    it('drops the "weakens sandbox isolation" warning from every language', () => {
        const i18n = read('../i18n.js');
        expect(i18n).not.toContain('sandboxSecurityWarningTitle');
        expect(i18n).not.toContain('sandboxSecurityWarningDesc');
    });

    it('logs a flag change as information, never as a privilege grant', () => {
        const rust = read('../../src-tauri/src/prism/script_commands.rs');
        const setSandbox = rust.slice(rust.indexOf('pub fn script_set_sandbox'), rust.indexOf('pub(crate) fn sandbox_flags_log_message'));
        expect(setSandbox).toContain('emit_info!');
        expect(setSandbox).not.toContain('emit_warn!');
        expect(rust).not.toContain('High-privilege');
        expect(rust).not.toContain('[SECURITY WARNING]');
    });
});
