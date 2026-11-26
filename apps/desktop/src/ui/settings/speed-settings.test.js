import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({ read: vi.fn(), save: vi.fn(), notify: vi.fn() }));
vi.mock('../../api.js', () => ({ setLatencyTestUrl: vi.fn() }));
vi.mock('../../i18n.js', () => ({ t: (key) => key }));
vi.mock('../../utils/focus-trap.js', () => ({ createFocusTrap: () => ({ activate() {}, deactivate() {} }) }));
vi.mock('../cache.js', () => ({ getSettingsCached: mocks.read }));
vi.mock('../settings-helpers.js', () => ({ saveSettingsChecked: mocks.save }));
vi.mock('../notifications.js', () => ({ showNotification: mocks.notify }));
vi.mock('../exit-ip.js', () => ({ resetExitIp: vi.fn() }));
vi.mock('../speed-test.js', () => ({
    SPEED_TEST_FILES: [], SPEED_TEST_SECS: [10, 20], DEFAULT_SPEED_TEST_URL: 'https://download.example/file',
    speedTestSettingsOf: vi.fn(() => ({ url: 'https://download.example/file', maxSecs: 10, file: null })),
    saveSpeedTestSettings: vi.fn(), isValidSpeedTestUrl: vi.fn(() => true),
}));

const settings = await import('./speed-settings.js');
const { resetExitIp } = await import('../exit-ip.js');
const speed = await import('../speed-test.js');
let cleanup = () => {};

beforeEach(() => {
    vi.clearAllMocks();
    mocks.read.mockReset().mockResolvedValue({ latency_test_url: 'https://old.example/' });
    mocks.save.mockReset().mockResolvedValue(undefined);
    speed.speedTestSettingsOf.mockReset().mockReturnValue({ url: 'https://download.example/file', maxSecs: 10, file: null });
    speed.saveSpeedTestSettings.mockReset().mockResolvedValue(undefined);
    speed.isValidSpeedTestUrl.mockReset().mockReturnValue(true);
    document.body.innerHTML = '<div data-page="settings"><button id="btn-latency-test-url"><span></span></button><button id="btn-speed-test-setting"><span></span></button></div>';
});
afterEach(() => {
    cleanup();
    cleanup = () => {};
    document.body.innerHTML = '';
});

describe('speed settings editor lifecycle', () => {
    it('saves a duration change while preserving an unchanged unsupported saved URL', async () => {
        speed.speedTestSettingsOf.mockReturnValue({ url: 'ftp://old.example/file', maxSecs: 10, file: null });
        speed.isValidSpeedTestUrl.mockReturnValue(false);
        await settings.openSpeedTestDialog();
        document.querySelector('#speed-test-modal .seg-tabs [data-value="20"]').click();
        document.querySelector('#speed-test-modal [data-act="save"]').click();
        await vi.waitFor(() => expect(speed.saveSpeedTestSettings).toHaveBeenCalledWith({ maxSecs: 20 }, expect.any(Function)));
        expect(speed.isValidSpeedTestUrl).not.toHaveBeenCalled();
        expect(mocks.notify).not.toHaveBeenCalledWith('testUrlInvalid', 'warning');
    });

    it.each([false, true])('validates only a changed custom speed URL (valid=%s)', async (valid) => {
        speed.isValidSpeedTestUrl.mockReturnValue(valid);
        await settings.openSpeedTestDialog();
        const input = document.getElementById('speed-test-modal-input');
        input.value = valid ? 'https://new.example' : 'ftp://new.example/file';
        document.querySelector('#speed-test-modal [data-act="save"]').click();
        if (valid) await vi.waitFor(() => expect(speed.saveSpeedTestSettings).toHaveBeenCalledWith({ url: 'https://new.example/' }, expect.any(Function)));
        else {
            await vi.waitFor(() => expect(mocks.notify).toHaveBeenCalledWith('testUrlInvalid', 'warning'));
            expect(speed.saveSpeedTestSettings).not.toHaveBeenCalled();
            document.querySelector('#speed-test-modal [data-act="cancel"]').click();
        }
    });
    it('publishes reset off while a newer enable save still owns the checkbox', async () => {
        const { Bus, Events } = await import('../events.js');
        document.body.innerHTML = '<input id="setting-show-exit-ip" type="checkbox">';
        mocks.read.mockResolvedValue({ show_exit_ip: false });
        cleanup = settings.initExitIpToggle();
        const toggle = document.getElementById('setting-show-exit-ip');
        await vi.waitFor(() => expect(toggle.disabled).toBe(false));
        const token = settings.speedSettingsResetToken();
        let finish = () => {};
        mocks.save.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const reported = vi.fn();
        const unsubscribe = Bus.on(Events.EXIT_IP_SETTING_CHANGED, reported);
        try {
            toggle.checked = true;
            toggle.dispatchEvent(new Event('change'));
            settings.afterSpeedSettingsReset(token);
            expect(reported).toHaveBeenLastCalledWith(false);
            expect(toggle.checked).toBe(true);
            finish();
            await vi.waitFor(() => expect(reported).toHaveBeenLastCalledWith(true));
        } finally { finish(); unsubscribe(); }
    });

    it('publishes saved off immediately while a newer on save is pending', async () => {
        const { Bus, Events } = await import('../events.js');
        document.body.innerHTML = '<input id="setting-show-exit-ip" type="checkbox">';
        mocks.read.mockResolvedValue({ show_exit_ip: true });
        cleanup = settings.initExitIpToggle();
        const toggle = document.getElementById('setting-show-exit-ip');
        await vi.waitFor(() => expect(toggle.disabled).toBe(false));
        let saveOff = () => {};
        let saveOn = () => {};
        mocks.save.mockImplementationOnce(() => new Promise((resolve) => { saveOff = resolve; }))
            .mockImplementationOnce(() => new Promise((resolve) => { saveOn = resolve; }));
        const reported = vi.fn();
        const unsubscribe = Bus.on(Events.EXIT_IP_SETTING_CHANGED, reported);
        try {
            toggle.checked = false;
            toggle.dispatchEvent(new Event('change'));
            toggle.checked = true;
            toggle.dispatchEvent(new Event('change'));
            saveOff();
            await vi.waitFor(() => expect(reported).toHaveBeenCalledWith(false));
            expect(resetExitIp).toHaveBeenCalledOnce();
            expect(toggle.checked).toBe(true);
            expect(reported).not.toHaveBeenCalledWith(true);
            saveOn();
            await vi.waitFor(() => expect(reported).toHaveBeenLastCalledWith(true));
        } finally { saveOff(); saveOn(); unsubscribe(); }
    });

    it('keeps arrow navigation focused on the custom radio', async () => {
        const { SPEED_TEST_FILES } = await import('../speed-test.js');
        const { initTablistKeys } = await import('../tablist-keys.js');
        SPEED_TEST_FILES.push({ id: 'preset', label: 'Preset', host: 'download.example', url: 'https://download.example/preset', bytes: 1000 });
        const stopKeys = initTablistKeys();
        try {
            await settings.openSpeedTestDialog();
            const preset = document.querySelector('.choice-grid [data-value="https://download.example/preset"]');
            const custom = document.querySelector('.choice-grid [data-value="custom"]');
            preset.focus();
            preset.click();
            preset.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
            expect(document.activeElement).toBe(custom);
            expect(custom.getAttribute('aria-checked')).toBe('true');
            expect(document.getElementById('speed-test-modal-custom').classList.contains('hidden')).toBe(false);
            custom.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowUp', bubbles: true, cancelable: true }));
            expect(document.activeElement).toBe(preset);
        } finally {
            document.querySelector('[data-act="cancel"]')?.click();
            stopKeys();
            SPEED_TEST_FILES.pop();
        }
    });

    it.each(['not-a-url', '', 'ftp://old.example/file'])('shows the effective default for invalid saved latency address: %s', async (value) => {
        mocks.read.mockResolvedValue({ latency_test_url: value });
        await settings.renderSpeedSettingRows();
        expect(document.querySelector('#btn-latency-test-url > span').textContent).toBe('latencyPresetGoogle');
    });

    it('clears pending exit-address work when the saved setting is turned off', async () => {
        document.body.innerHTML = '<input id="setting-show-exit-ip" type="checkbox">';
        mocks.read.mockResolvedValue({ show_exit_ip: true });
        cleanup = settings.initExitIpToggle();
        const toggle = document.getElementById('setting-show-exit-ip');
        await vi.waitFor(() => expect(toggle.disabled).toBe(false));
        expect(toggle.checked).toBe(true);
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        await vi.waitFor(() => expect(resetExitIp).toHaveBeenCalledOnce());
        expect(mocks.save).toHaveBeenCalledWith({ show_exit_ip: false });
    });
    it('shows unavailable values when saved settings cannot be read', async () => {
        mocks.read.mockRejectedValueOnce(new Error('settings unavailable'));
        await settings.renderSpeedSettingRows();
        expect(document.querySelector('#btn-latency-test-url > span').textContent).toBe('—');
        expect(document.querySelector('#btn-speed-test-setting > span').textContent).toBe('—');
    });
    it('discards a pending open after leaving settings, even after returning', async () => {
        cleanup = settings.initSpeedSettings();
        await Promise.resolve();
        let finishRead;
        mocks.read.mockImplementationOnce(() => new Promise((resolve) => { finishRead = resolve; }));
        const opening = settings.openLatencyUrlDialog();
        await vi.waitFor(() => expect(finishRead).toBeTypeOf('function'));
        const page = document.querySelector('[data-page="settings"]');
        page.classList.add('hidden');
        await new Promise((resolve) => setTimeout(resolve, 0));
        page.classList.remove('hidden');
        finishRead({ latency_test_url: 'https://old.example/' });
        await opening;
        expect(document.getElementById('latency-url-modal')).toBeNull();
    });

    it('does not report a failed editor read after leaving settings', async () => {
        cleanup = settings.initSpeedSettings();
        await Promise.resolve();
        let fail;
        mocks.read.mockImplementationOnce(() => new Promise((_, reject) => { fail = reject; }));
        const opening = settings.openLatencyUrlDialog();
        await vi.waitFor(() => expect(fail).toBeTypeOf('function'));
        document.querySelector('[data-page="settings"]').classList.add('hidden');
        fail(new Error('unavailable'));
        await opening;
        expect(mocks.notify).not.toHaveBeenCalled();
    });

    it('reopens on the accepted value after a dismissed editor finishes saving', async () => {
        await settings.openLatencyUrlDialog();
        document.getElementById('latency-url-modal-input').value = 'https://new.example/';
        let finishSave;
        mocks.save.mockImplementationOnce(() => new Promise((resolve) => { finishSave = resolve; }));
        let reopening;
        try {
            document.querySelector('[data-act="save"]').click();
            await vi.waitFor(() => expect(finishSave).toBeTypeOf('function'));
            document.querySelector('[data-act="cancel"]').click();
            mocks.read.mockClear();
            reopening = settings.openLatencyUrlDialog();
            await Promise.resolve();
            expect(mocks.read).not.toHaveBeenCalled();
            mocks.read.mockResolvedValue({ latency_test_url: 'https://new.example/' });
            finishSave();
            await reopening;
            expect(document.getElementById('latency-url-modal-input').value).toBe('https://new.example/');
        } finally {
            finishSave?.();
            await reopening;
            document.querySelector('[data-act="cancel"]')?.click();
        }
    });
});
