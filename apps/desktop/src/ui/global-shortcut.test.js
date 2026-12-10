import { describe, it, expect, vi, beforeEach } from 'vitest';
import { COMMANDS } from '@zephyr/shared';

const invokeMock = vi.hoisted(() => vi.fn(async () => {}));
vi.mock('../api.js', () => ({ invoke: invokeMock, listen: vi.fn(async () => () => {}), getCurrentWindow: vi.fn() }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('./os-notification.js', () => ({ sendOSNotification: vi.fn() }));
vi.mock('./sysproxy.js', () => ({ toggleSysProxy: vi.fn() }));
vi.mock('./tray.js', () => ({ updateTrayStatus: vi.fn(), updateTrayMenu: vi.fn() }));
vi.mock('./modes.js', () => ({ applyMode: vi.fn() }));

const { initShortcutSettings } = await import('./global-shortcut.js');

const flush = () => new Promise((r) => setTimeout(r, 0));

function openModal() {
    document.body.innerHTML = '<button id="open-shortcut-settings-btn"></button>';
    initShortcutSettings();
    /** @type {HTMLElement} */ (document.getElementById('open-shortcut-settings-btn')).click();
}

describe('global shortcut settings', () => {
    beforeEach(() => {
        localStorage.clear();
        invokeMock.mockClear();
        document.body.innerHTML = '';
    });

    it('disables Add while shortcuts are off, and enables it again when on', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'false');
        openModal();
        const add = /** @type {HTMLButtonElement} */ (document.getElementById('shortcut-add-btn'));
        expect(add.disabled).toBe(true);
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('shortcut-enable-toggle'));
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        await flush();
        expect(add.disabled).toBe(false);
    });

    it('releases the old action when a row is saved under another one', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z', 'toggle-proxy': '' }));
        openModal();
        // The dialog's initial focus lands on the next frame.
        await new Promise((r) => requestAnimationFrame(() => r(undefined)));
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        /** @type {HTMLElement} */ (row.querySelector('button.select-common')).click();
        /** @type {HTMLElement} */ (row.querySelector('.dropdown-option[data-value="toggle-tun"]')).click();
        const save = /** @type {HTMLButtonElement} */ (row.querySelector('[data-shortcut-save]'));
        save.focus();
        expect(document.activeElement).toBe(save);
        save.click();
        await flush();
        const calls = invokeMock.mock.calls.map(([cmd, args]) => [cmd, /** @type {any} */ (args).action]);
        expect(calls).toEqual([
            [COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT, 'toggle-window'],
            [COMMANDS.SHORTCUTS.REGISTER_SHORTCUT, 'toggle-tun'],
        ]);
        const stored = JSON.parse(localStorage.getItem('custom_shortcuts') || '{}');
        expect(stored['toggle-window']).toBe('');
        expect(stored['toggle-tun']).toBe('CmdOrCtrl+Shift+Z');
        // Save hid itself: the row's picker keeps the focus.
        expect(save.style.display).toBe('none');
        expect(document.activeElement).toBe(row.querySelector('button.select-common'));
    });

    it('ignores an autorepeated Enter on Save', () => {
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        openModal();
        const save = /** @type {HTMLElement} */ (document.querySelector('[data-shortcut-save]'));
        const held = new KeyboardEvent('keydown', { key: 'Enter', repeat: true, bubbles: true, cancelable: true });
        save.dispatchEvent(held);
        expect(held.defaultPrevented).toBe(true);
        const fresh = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true });
        save.dispatchEvent(fresh);
        expect(fresh.defaultPrevented).toBe(false);
    });
    it('hides actions another row holds, and Delete releases the saved action', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z', 'toggle-proxy': 'CmdOrCtrl+Shift+P' }));
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        /** @type {HTMLElement} */ (row.querySelector('button.select-common')).click();
        const opt = (/** @type {string} */ id) => /** @type {HTMLElement} */ (row.querySelector(`.dropdown-option[data-value="${id}"]`));
        expect(opt('toggle-proxy').hidden).toBe(true);
        expect(opt('toggle-window').hidden).toBe(false);
        opt('toggle-tun').click();
        // Picked, not saved: Delete lets go of the key toggle-window holds.
        const del = /** @type {HTMLElement} */ (row.lastElementChild);
        del.click();
        await flush();
        expect(invokeMock.mock.calls.map(([cmd, args]) => [cmd, /** @type {any} */ (args).action])).toEqual([
            [COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT, 'toggle-window'],
        ]);
        const stored = JSON.parse(localStorage.getItem('custom_shortcuts') || '{}');
        expect(stored['toggle-window']).toBe('');
        expect(stored['toggle-proxy']).toBe('CmdOrCtrl+Shift+P');
    });

    it('opens the rows only after turning on has replayed the saved keys', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'false');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        /** @type {(v?: unknown) => void} */
        let release = () => {};
        invokeMock.mockImplementationOnce(() => new Promise((r) => { release = r; }));
        openModal();
        const list = /** @type {HTMLElement} */ (document.getElementById('shortcut-list'));
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('shortcut-enable-toggle'));
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        await flush();
        expect(list.inert).toBe(true);
        release();
        await flush();
        expect(list.inert).toBe(false);
    });
});
