import { describe, it, expect, vi } from 'vitest';
import { confirmCoreToggleCurrent } from './core-toggle-runtime.js';
import { configUpdateIsCurrent, configUpdateRevision, recordConfigUpdate } from '../config-update.js';

vi.mock('../../api.js', () => ({ coreReplacements: () => 0 }));
const { applyCoreToggle, coreToggleApplied } = await import('./core-toggle.js');

describe('core toggle field confirmation', () => {
    it('keeps the accepted LAN baseline after a newer IPv6 reload and a later LAN rejection', async () => {
        const toggle = { checked: true };
        const older = { hot_reload_success: true, reload_revision: 100 };
        recordConfigUpdate(older);
        recordConfigUpdate({ hot_reload_success: true, reload_revision: 101 });
        expect(configUpdateIsCurrent(older)).toBe(false);
        let current = () => false;
        const saveCore = vi.fn(async () => {
            current = await confirmCoreToggleCurrent('allow-lan', true, {
                read: async () => ({ 'allow-lan': true, ipv6: true }),
                ready: async () => 12, core: () => 0, revision: configUpdateRevision,
            });
            return true;
        });
        const deps = { saveCore, runtimeCurrent: () => current(), persist: async () => {}, notify: vi.fn(), texts: () => ({}) };
        expect(await applyCoreToggle(toggle, 'allow-lan', deps)).toBe(true);
        expect(configUpdateIsCurrent(older)).toBe(false);
        expect(coreToggleApplied(toggle)).toBe(true);
        toggle.checked = false;
        saveCore.mockResolvedValueOnce(false);
        expect(await applyCoreToggle(toggle, 'allow-lan', deps)).toBe(false);
        expect(toggle.checked).toBe(true);
    });

    it.each(['value', 'generation', 'revision', 'core', 'unknown'])('does not confirm a changed or unknown field snapshot (%s)', async (changed) => {
        let generation = 12;
        let revision = 101;
        let core = 0;
        const current = await confirmCoreToggleCurrent('allow-lan', true, {
            ready: async () => changed === 'unknown' ? null : generation,
            revision: () => revision, core: () => core,
            read: async () => {
                if (changed === 'generation') generation++;
                if (changed === 'revision') revision++;
                if (changed === 'core') core++;
                return { 'allow-lan': changed !== 'value' };
            },
        });
        expect(current()).toBe(false);
    });

    it.each(['revision', 'core'])('retires confirmation after a later %s change', async (changed) => {
        let revision = 101;
        let core = 0;
        const current = await confirmCoreToggleCurrent('ipv6', true, {
            read: async () => ({ ipv6: true }), ready: async () => 12,
            revision: () => revision, core: () => core,
        });
        expect(current()).toBe(true);
        if (changed === 'revision') revision++;
        else core++;
        expect(current()).toBe(false);
    });
});
