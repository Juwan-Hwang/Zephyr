// @ts-nocheck
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const bypass = {
    loadBypassSettings: vi.fn(),
    saveBypassSettings: vi.fn(),
};
const sysproxy = { reapplySysProxyBypass: vi.fn(async () => true) };
const notify = { showNotification: vi.fn() };

vi.mock('../sysproxy-bypass.js', async () => {
    const real = await vi.importActual('../sysproxy-bypass.js');
    return { parseBypassEntries: real.parseBypassEntries, ...bypass };
});
vi.mock('../sysproxy.js', () => sysproxy);
vi.mock('../notifications.js', () => notify);
vi.mock('../../api.js', () => ({ invoke: vi.fn() }));
vi.mock('../../utils/logger.js', () => ({
    settingsLogger: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() },
}));
vi.mock('../../i18n.js', () => ({
    t: (key, count) => (typeof count === 'number' ? `${count} ${key}` : key),
}));

const { initSysProxyBypassSetting } = await import('./sys-proxy-bypass.js');

const flush = () => new Promise((r) => setTimeout(r, 0));

function mount() {
    document.body.innerHTML = `
        <button id="bypass-config-btn"><span id="current-bypass-display"></span></button>
        <div id="bypass-config-modal" class="hidden">
            <textarea id="bypass-custom-input"></textarea>
            <input type="checkbox" id="bypass-local-toggle" checked>
            <button id="bypass-config-cancel"></button>
            <button id="bypass-config-save"></button>
        </div>`;
    return {
        display: document.getElementById('current-bypass-display'),
        modal: document.getElementById('bypass-config-modal'),
        input: document.getElementById('bypass-custom-input'),
        local: document.getElementById('bypass-local-toggle'),
    };
}

describe('ignored hosts setting', () => {
    /** @type {ReturnType<typeof initSysProxyBypassSetting>} */
    let ui;
    beforeEach(() => {
        vi.clearAllMocks();
        bypass.loadBypassSettings.mockResolvedValue({ custom: ['a.com', 'b.com'], includeLocal: false });
        bypass.saveBypassSettings.mockImplementation(async (prefs) => prefs);
    });
    afterEach(() => ui?.destroy());

    it('shows the number of custom entries on the row', async () => {
        const el = mount();
        ui = initSysProxyBypassSetting();
        await flush();
        expect(el.display.textContent).toBe('2 sysProxyBypassCount');
    });

    it('opens with the saved list and switch', async () => {
        const el = mount();
        ui = initSysProxyBypassSetting();
        document.getElementById('bypass-config-btn').click();
        await flush();
        expect(el.modal.classList.contains('hidden')).toBe(false);
        expect(el.input.value).toBe('a.com\nb.com');
        expect(el.local.checked).toBe(false);
    });

    it('saves the cleaned list, closes and re-applies the proxy', async () => {
        const el = mount();
        ui = initSysProxyBypassSetting();
        document.getElementById('bypass-config-btn').click();
        await flush();
        el.input.value = ' x.com \n\nx.com\ny.org\n';
        el.local.checked = true;
        document.getElementById('bypass-config-save').click();
        await flush();
        await flush();
        expect(bypass.saveBypassSettings).toHaveBeenCalledWith({ custom: ['x.com', 'y.org'], includeLocal: true });
        expect(el.modal.classList.contains('hidden')).toBe(true);
        expect(el.display.textContent).toBe('2 sysProxyBypassCount');
        expect(sysproxy.reapplySysProxyBypass).toHaveBeenCalledTimes(1);
    });

    it('keeps the dialog open and does not re-apply when the save fails', async () => {
        const el = mount();
        ui = initSysProxyBypassSetting();
        document.getElementById('bypass-config-btn').click();
        await flush();
        bypass.saveBypassSettings.mockRejectedValue(new Error('disk full'));
        document.getElementById('bypass-config-save').click();
        await flush();
        await flush();
        expect(el.modal.classList.contains('hidden')).toBe(false);
        expect(sysproxy.reapplySysProxyBypass).not.toHaveBeenCalled();
        expect(notify.showNotification).toHaveBeenCalledWith(expect.stringContaining('disk full'), 'error');
    });

    it('does not open when the settings cannot be read', async () => {
        const el = mount();
        bypass.loadBypassSettings.mockRejectedValue(new Error('ipc'));
        ui = initSysProxyBypassSetting();
        document.getElementById('bypass-config-btn').click();
        await flush();
        expect(el.modal.classList.contains('hidden')).toBe(true);
    });
});
