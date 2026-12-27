import { beforeEach, describe, it, expect, vi } from 'vitest';
import { getActiveConfigContent, renderAdvancedSettings, renderConfigItem } from './advanced.js';
import { invoke, ownsWriteRun, currentKernelSession } from '../api.js';
import { getConfig } from '../kernel-client.js';
import { showNotification } from './notifications.js';

const run = { session: 'local', instance: 2, apply: 3 };
vi.mock('../api.js', () => ({
    invoke: vi.fn(), bundledWriteRun: () => run, ownsWriteRun: vi.fn(),
    currentKernelSession: vi.fn(), coreReplacements: () => 2,
}));
vi.mock('../kernel-client.js', () => ({ getConfig: vi.fn() }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('./cache.js', () => ({ invalidateConfigCache: vi.fn() }));
vi.mock('./proxies.js', () => ({ syncCoreConfig: vi.fn() }));

describe('advanced edits', () => {
    beforeEach(() => {
        vi.resetAllMocks();
        document.body.innerHTML = '<div id="advanced-settings-container"></div>';
        currentKernelSession.mockReturnValue({ activeConfig: 'active.yaml', info: {} });
        ownsWriteRun.mockReturnValue(true);
        invoke.mockResolvedValue({ files_saved: true, hot_reload_success: true });
        getConfig.mockResolvedValue({ port: 8000 });
    });

    it('does not guess a default file when the saved profile is unknown', async () => {
        invoke.mockResolvedValueOnce({});
        await expect(getActiveConfigContent()).resolves.toBeNull();
        expect(invoke).toHaveBeenCalledOnce();
    });

    it('never opens an unrelated profile if the active file disappeared', async () => {
        invoke.mockResolvedValueOnce({ last_config: 'gone.yaml' }).mockRejectedValueOnce(new Error('gone'));
        await expect(getActiveConfigContent()).rejects.toThrow('gone');
        expect(invoke).toHaveBeenCalledTimes(2);
        expect(invoke).toHaveBeenLastCalledWith('read_config_file', { configPath: 'gone.yaml' });
    });

    it('preserves list siblings and literal keys in the single host patch', async () => {
        const list = [{ name: 'a' }, { 'x.y': 'old', port: 42 }];
        getConfig.mockResolvedValue({ list, secret: 'hidden', authentication: ['hidden'] });
        await renderAdvancedSettings();
        const fields = document.querySelectorAll('input');
        expect(fields).toHaveLength(3);
        fields[1].value = 'edited';
        fields[1].dispatchEvent(new Event('change'));
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'success'));
        expect(invoke).toHaveBeenCalledExactlyOnceWith('update_config', {
            expectProfile: 'active.yaml', run,
            patch: { list: [{ name: 'a' }, { 'x.y': 'edited', port: 42 }] },
        });
        expect(list[1]['x.y']).toBe('old');
    });

    it('ignores an obsolete render and refuses a replaced run', async () => {
        await renderAdvancedSettings();
        const old = document.querySelector('input');
        await renderAdvancedSettings();
        old.dispatchEvent(new Event('change'));
        ownsWriteRun.mockReturnValue(false);
        document.querySelector('input').dispatchEvent(new Event('change'));
        expect(invoke).not.toHaveBeenCalled();
        expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'error');
    });

    it('keeps a paired configuration read-only', async () => {
        currentKernelSession.mockReturnValue({ activeConfig: 'active.yaml', info: { federated: true } });
        await renderAdvancedSettings();
        expect(getConfig).not.toHaveBeenCalled();
        expect(document.querySelector('input')).toBeNull();
    });

    it('does not report a pending reload as applied', async () => {
        invoke.mockResolvedValue({ files_saved: true, reload_unconfirmed: true, message: 'pending' });
        await renderAdvancedSettings();
        document.querySelector('input').dispatchEvent(new Event('change'));
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledExactlyOnceWith('pending', 'warning'));
    });
});

describe('renderConfigItem accessibility', () => {
    it('associates inputs with their label via aria-labelledby', () => {
        const booleanItem = renderConfigItem('allow-lan', true, 'allow-lan', vi.fn());
        const checkboxInput = booleanItem.querySelector('input[type="checkbox"]');
        const labelEl = booleanItem.querySelector('p');
        expect(labelEl?.id).toBeTruthy();
        expect(checkboxInput?.getAttribute('aria-labelledby')).toBe(labelEl?.id);

        const numberItem = renderConfigItem('port', 7890, 'port', vi.fn());
        const numberInput = numberItem.querySelector('input[type="number"]');
        const numberLabel = numberItem.querySelector('p');
        expect(numberLabel?.id).toBeTruthy();
        expect(numberInput?.getAttribute('aria-labelledby')).toBe(numberLabel?.id);

        const stringItem = renderConfigItem('mode', 'rule', 'mode', vi.fn());
        const stringInput = stringItem.querySelector('input[type="text"]');
        const stringLabel = stringItem.querySelector('p');
        expect(stringLabel?.id).toBeTruthy();
        expect(stringInput?.getAttribute('aria-labelledby')).toBe(stringLabel?.id);
    });
});
