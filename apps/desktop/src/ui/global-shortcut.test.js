import { describe, it, expect, vi, beforeEach } from 'vitest';
import { COMMANDS } from '@zephyr/shared';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const invokeMock = vi.hoisted(() => vi.fn(async () => {}));
vi.mock('../api.js', () => ({ invoke: invokeMock, listen: vi.fn(async () => () => {}), getCurrentWindow: vi.fn() }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('./os-notification.js', () => ({ sendOSNotification: vi.fn() }));
vi.mock('./sysproxy.js', () => ({ toggleSysProxy: vi.fn() }));
vi.mock('./tray.js', () => ({ updateTrayStatus: vi.fn(), updateTrayMenu: vi.fn() }));
vi.mock('./modes.js', () => ({ applyMode: vi.fn() }));

const { initShortcutSettings, initGlobalShortcut, setShortcutsEnabled } = await import('./global-shortcut.js');
const api = await import('../api.js');

const flush = () => new Promise((r) => setTimeout(r, 0));

function openModal() {
    document.body.innerHTML = '<button id="open-shortcut-settings-btn"></button>';
    initShortcutSettings();
    /** @type {HTMLElement} */ (document.getElementById('open-shortcut-settings-btn')).click();
}

describe('global shortcut settings', () => {
    beforeEach(() => {
        localStorage.clear();
        invokeMock.mockReset();
        invokeMock.mockImplementation(async () => {});
        document.body.innerHTML = '';
    });

    it('drops a window toggle pressed before shortcuts were switched off, even once back on', async () => {
        /** @type {(v: boolean) => void} */
        let answer = () => {};
        const win = {
            isVisible: vi.fn(() => new Promise((r) => { answer = r; })),
            hide: vi.fn(async () => {}),
        };
        vi.mocked(api.getCurrentWindow).mockReturnValue(/** @type {any} */ (win));
        await initGlobalShortcut();
        const handler = /** @type {any} */ (vi.mocked(api.listen).mock.calls.at(-1))[1];
        const press = handler({ payload: { action: 'toggle-window' } });
        const queued = handler({ payload: { action: 'toggle-window' } });
        await flush();
        expect(win.isVisible).toHaveBeenCalledTimes(1);
        await setShortcutsEnabled(false);
        await setShortcutsEnabled(true);
        answer(true);
        await Promise.all([press, queued]);
        expect(win.isVisible).toHaveBeenCalledTimes(1);
        expect(win.hide).not.toHaveBeenCalled();
        expect(invokeMock.mock.calls.some(([cmd]) => cmd === COMMANDS.SHOW_MAIN_WINDOW)).toBe(false);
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

    it('tears down a dialog it replaces, so its focus trap cannot steal focus later', async () => {
        // Earlier tests swap the DOM out from under their dialogs; each stale
        // trap retires itself on the next key, so let them go first.
        for (let i = 0; i < 20; i++) document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Shift' }));
        document.body.innerHTML = '<button id="open-shortcut-settings-btn"></button><button id="elsewhere"></button>';
        initShortcutSettings();
        const opener = /** @type {HTMLElement} */ (document.getElementById('open-shortcut-settings-btn'));
        opener.focus();
        opener.click();
        opener.click();
        expect(document.querySelectorAll('#shortcut-modal')).toHaveLength(1);
        /** @type {HTMLElement} */ (document.getElementById('shortcut-modal-done')).click();
        await new Promise((r) => requestAnimationFrame(() => r(undefined)));
        const elsewhere = /** @type {HTMLElement} */ (document.getElementById('elsewhere'));
        elsewhere.focus();
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
        elsewhere.dispatchEvent(new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true }));
        expect(document.activeElement).toBe(elsewhere);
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

    it('keeps the rows shut until the newest of several quick flips is done', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'false');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z', 'toggle-proxy': '' }));
        /** @type {Array<(v?: unknown) => void>} */
        const registers = [];
        invokeMock.mockImplementation((/** @type {string} */ cmd) => (cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT
            ? new Promise((r) => { registers.push(r); })
            : Promise.resolve()));
        openModal();
        const list = /** @type {HTMLElement} */ (document.getElementById('shortcut-list'));
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('shortcut-enable-toggle'));
        for (const on of [true, false, true]) {
            toggle.checked = on;
            toggle.dispatchEvent(new Event('change'));
        }
        await flush();
        expect(registers).toHaveLength(1);
        registers[0]();
        await flush();
        // The first "on" is done, but the later off and on are not.
        expect(registers).toHaveLength(2);
        expect(list.inert).toBe(true);
        registers[1]();
        await flush();
        expect(list.inert).toBe(false);
    });

    it('lets Delete wait for a Save in flight and release what it bound', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        /** @type {Array<(v?: unknown) => void>} */
        const registers = [];
        invokeMock.mockImplementation((/** @type {string} */ cmd) => (cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT
            ? new Promise((r) => { registers.push(r); })
            : Promise.resolve()));
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        /** @type {HTMLElement} */ (row.querySelector('button.select-common')).click();
        /** @type {HTMLElement} */ (row.querySelector('.dropdown-option[data-value="toggle-tun"]')).click();
        /** @type {HTMLElement} */ (row.querySelector('[data-shortcut-save]')).click();
        await flush();
        expect(registers).toHaveLength(1);
        /** @type {HTMLElement} */ (row.lastElementChild).click();
        await flush();
        expect(row.isConnected).toBe(true);
        registers[0]();
        await flush();
        expect(row.isConnected).toBe(false);
        expect(invokeMock.mock.calls.map(([cmd, args]) => [cmd, /** @type {any} */ (args).action])).toEqual([
            [COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT, 'toggle-window'],
            [COMMANDS.SHORTCUTS.REGISTER_SHORTCUT, 'toggle-tun'],
            [COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT, 'toggle-tun'],
        ]);
        const stored = JSON.parse(localStorage.getItem('custom_shortcuts') || '{}');
        expect(stored['toggle-window']).toBe('');
        expect(stored['toggle-tun']).toBe('');
    });

    it('retries a rate-limited registration once the cooldown has passed', async () => {
        vi.useFakeTimers();
        try {
            localStorage.setItem('global_shortcuts_enabled', 'true');
            localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
            invokeMock.mockImplementationOnce(async () => { throw new Error('register_shortcut:toggle-window rate limited (min 500ms interval), please wait'); });
            const { registerDefaultShortcuts } = await import('./global-shortcut.js');
            const done = registerDefaultShortcuts();
            const registerCalls = () => invokeMock.mock.calls.filter(([cmd, args]) => cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT && /** @type {any} */ (args).action === 'toggle-window');
            // Not before the cooldown has passed...
            await vi.advanceTimersByTimeAsync(490);
            expect(registerCalls()).toHaveLength(1);
            // ...and once after it.
            await vi.advanceTimersByTimeAsync(110);
            await done;
            expect(registerCalls()).toHaveLength(2);
        } finally {
            vi.useRealTimers();
        }
    });

    it('turning shortcuts off while a Save waits runs after it and leaves nothing bound', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        /** @type {Array<(v?: unknown) => void>} */
        const registers = [];
        invokeMock.mockImplementation((/** @type {string} */ cmd) => (cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT
            ? new Promise((r) => { registers.push(r); })
            : Promise.resolve()));
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        /** @type {HTMLElement} */ (row.querySelector('button.select-common')).click();
        /** @type {HTMLElement} */ (row.querySelector('.dropdown-option[data-value="toggle-tun"]')).click();
        /** @type {HTMLElement} */ (row.querySelector('[data-shortcut-save]')).click();
        await flush();
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('shortcut-enable-toggle'));
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        await flush();
        // Off waits for the Save in flight instead of racing it.
        expect(localStorage.getItem('global_shortcuts_enabled')).toBe('true');
        registers[0]();
        await flush();
        expect(localStorage.getItem('global_shortcuts_enabled')).toBe('false');
        const calls = invokeMock.mock.calls.map(([cmd, args]) => [cmd, /** @type {any} */ (args).action]);
        expect(calls.at(-1)?.[0]).toBe(COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT);
        expect(calls.filter(([cmd, a]) => cmd === COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT && a === 'toggle-tun')).toHaveLength(1);
    });

    it('a dialog opened again waits for the switches of the one before', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'false');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        /** @type {(v?: unknown) => void} */
        let release = () => {};
        invokeMock.mockImplementationOnce(() => new Promise((r) => { release = r; }));
        openModal();
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('shortcut-enable-toggle'));
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        await flush();
        openModal();
        const again = /** @type {HTMLInputElement} */ (document.getElementById('shortcut-enable-toggle'));
        const list = /** @type {HTMLElement} */ (document.getElementById('shortcut-list'));
        expect(again.disabled).toBe(true);
        expect(list.inert).toBe(true);
        release();
        await flush();
        await flush();
        expect(again.disabled).toBe(false);
        expect(again.checked).toBe(true);
        expect(list.inert).toBe(false);
    });

    it('puts the old key back when a new key for the same action cannot be bound', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        invokeMock.mockImplementation(async (/** @type {string} */ cmd, /** @type {any} */ args) => {
            if (cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT && args.accelerator === 'CmdOrCtrl+Shift+K') throw new Error('taken');
        });
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        const input = /** @type {HTMLInputElement} */ (row.querySelector('input'));
        input.focus();
        input.dispatchEvent(new KeyboardEvent('keydown', { key: 'K', code: 'KeyK', ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true }));
        /** @type {HTMLElement} */ (row.querySelector('[data-shortcut-save]')).click();
        await flush();
        const registers = invokeMock.mock.calls.filter(([cmd]) => cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT).map(([, a]) => /** @type {any} */ (a));
        expect(registers.map((a) => a.accelerator)).toEqual(['CmdOrCtrl+Shift+K', 'CmdOrCtrl+Shift+Z']);
        expect(registers.every((a) => a.action === 'toggle-window')).toBe(true);
        expect(JSON.parse(localStorage.getItem('custom_shortcuts') || '{}')['toggle-window']).toBe('CmdOrCtrl+Shift+Z');
    });

    it('keeps recording through AltGr, which is a modifier on international layouts', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        invokeMock.mockImplementation(async () => {});
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        const input = /** @type {HTMLInputElement} */ (row.querySelector('input'));
        input.focus();
        input.dispatchEvent(new KeyboardEvent('keydown', { key: 'AltGraph', code: 'AltRight', ctrlKey: true, altKey: true, bubbles: true, cancelable: true }));
        expect(document.activeElement).toBe(input);
        input.dispatchEvent(new KeyboardEvent('keydown', { key: 'K', code: 'KeyK', ctrlKey: true, altKey: true, bubbles: true, cancelable: true }));
        /** @type {HTMLElement} */ (row.querySelector('[data-shortcut-save]')).click();
        await flush();
        const registers = invokeMock.mock.calls.filter(([cmd]) => cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT).map(([, a]) => /** @type {any} */ (a).accelerator);
        expect(registers).toEqual(['CmdOrCtrl+Alt+K']);
    });

    it('finishes a Delete queued behind a Save even when the dialog closes first', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        /** @type {Array<(v?: unknown) => void>} */
        const registers = [];
        invokeMock.mockImplementation((/** @type {string} */ cmd) => (cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT
            ? new Promise((r) => { registers.push(r); })
            : Promise.resolve()));
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        /** @type {HTMLElement} */ (row.querySelector('button.select-common')).click();
        /** @type {HTMLElement} */ (row.querySelector('.dropdown-option[data-value="toggle-tun"]')).click();
        /** @type {HTMLElement} */ (row.querySelector('[data-shortcut-save]')).click();
        await flush();
        /** @type {HTMLElement} */ (row.lastElementChild).click();
        /** @type {HTMLElement} */ (document.getElementById('shortcut-modal-done')).click();
        expect(row.isConnected).toBe(false);
        registers[0]();
        await flush();
        await flush();
        const stored = JSON.parse(localStorage.getItem('custom_shortcuts') || '{}');
        expect(stored['toggle-tun']).toBe('');
        expect(invokeMock.mock.calls.at(-1)).toEqual([COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT, { action: 'toggle-tun' }]);
    });

    it('keeps the saved key when neither the new key nor the old one can be bound', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        invokeMock.mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT) throw new Error('taken');
        });
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        const input = /** @type {HTMLInputElement} */ (row.querySelector('input'));
        input.focus();
        input.dispatchEvent(new KeyboardEvent('keydown', { key: 'K', code: 'KeyK', ctrlKey: true, shiftKey: true, bubbles: true, cancelable: true }));
        /** @type {HTMLElement} */ (row.querySelector('[data-shortcut-save]')).click();
        await flush();
        expect(JSON.parse(localStorage.getItem('custom_shortcuts') || '{}')['toggle-window']).toBe('CmdOrCtrl+Shift+Z');
        expect(row.dataset.saved).toBe('toggle-window');
    });

    it('keeps a new row with an action but no key instead of reporting it cleared', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        openModal();
        /** @type {HTMLElement} */ (document.getElementById('shortcut-add-btn')).click();
        const rows = document.querySelectorAll('#shortcut-list .shortcut-row');
        const row = /** @type {HTMLElement} */ (rows[rows.length - 1]);
        /** @type {HTMLElement} */ (row.querySelector('button.select-common')).click();
        /** @type {HTMLElement} */ (row.querySelector('.dropdown-option[data-value="toggle-tun"]')).click();
        /** @type {HTMLElement} */ (row.querySelector('[data-shortcut-save]')).click();
        await flush();
        expect(row.isConnected).toBe(true);
        expect(invokeMock).not.toHaveBeenCalled();
        expect(JSON.parse(localStorage.getItem('custom_shortcuts') || '{}')['toggle-window']).toBe('CmdOrCtrl+Shift+Z');
    });

    it('does not move a key when the OS will not release the old one', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        invokeMock.mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT) throw new Error('Failed to unregister shortcut: busy');
        });
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        /** @type {HTMLElement} */ (row.querySelector('button.select-common')).click();
        /** @type {HTMLElement} */ (row.querySelector('.dropdown-option[data-value="toggle-tun"]')).click();
        /** @type {HTMLElement} */ (row.querySelector('[data-shortcut-save]')).click();
        await flush();
        expect(invokeMock.mock.calls.some(([cmd]) => cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT)).toBe(false);
        const stored = JSON.parse(localStorage.getItem('custom_shortcuts') || '{}');
        expect(stored['toggle-window']).toBe('CmdOrCtrl+Shift+Z');
        expect(stored['toggle-tun'] || '').toBe('');
    });

    it('keeps the row and its key when the OS will not release it on Delete', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        invokeMock.mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT) throw new Error('Failed to unregister shortcut: busy');
        });
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        /** @type {HTMLElement} */ (row.lastElementChild).click();
        await flush();
        expect(row.isConnected).toBe(true);
        const stored = JSON.parse(localStorage.getItem('custom_shortcuts') || '{}');
        expect(stored['toggle-window']).toBe('CmdOrCtrl+Shift+Z');
    });

    it('moves focus to the next row when Delete pressed from the keyboard removes its row', async () => {
        for (let i = 0; i < 20; i++) document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Shift' }));
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z', 'toggle-proxy': 'CmdOrCtrl+Shift+P' }));
        openModal();
        await new Promise((r) => requestAnimationFrame(() => r(undefined)));
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        const other = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-proxy"]'));
        const del = /** @type {HTMLElement} */ (row.lastElementChild);
        del.focus();
        del.click();
        await flush();
        expect(row.isConnected).toBe(false);
        expect(document.activeElement).toBe(other.querySelector('button.select-common'));
        // The last row gone: focus lands on Done.
        const lastDel = /** @type {HTMLElement} */ (other.lastElementChild);
        lastDel.focus();
        lastDel.click();
        await flush();
        expect(document.activeElement).toBe(document.getElementById('shortcut-modal-done'));
    });

    it('binds the key again when Delete released it but could not store that', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'true');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        openModal();
        const row = /** @type {HTMLElement} */ (document.querySelector('.shortcut-row[data-action="toggle-window"]'));
        const setItem = vi.spyOn(localStorage, 'setItem').mockImplementation(() => { throw new Error('quota'); });
        try {
            /** @type {HTMLElement} */ (row.lastElementChild).click();
            await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
            await flush();
        } finally {
            setItem.mockRestore();
        }
        expect(row.isConnected).toBe(true);
        expect(invokeMock.mock.calls.map(([cmd, args]) => [cmd, /** @type {any} */ (args).action, /** @type {any} */ (args).accelerator])).toEqual([
            [COMMANDS.SHORTCUTS.UNREGISTER_SHORTCUT, 'toggle-window', undefined],
            [COMMANDS.SHORTCUTS.REGISTER_SHORTCUT, 'toggle-window', 'CmdOrCtrl+Shift+Z'],
        ]);
    });

    it('reports a saved key the OS will not bind when shortcuts are turned on', async () => {
        localStorage.setItem('global_shortcuts_enabled', 'false');
        localStorage.setItem('custom_shortcuts', JSON.stringify({ 'toggle-window': 'CmdOrCtrl+Shift+Z' }));
        invokeMock.mockImplementation(async (/** @type {string} */ cmd) => {
            if (cmd === COMMANDS.SHORTCUTS.REGISTER_SHORTCUT) throw new Error('Failed to register shortcut: taken');
        });
        const { showNotification } = await import('./notifications.js');
        vi.mocked(showNotification).mockClear();
        openModal();
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('shortcut-enable-toggle'));
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('taken'), 'error'));
        expect(toggle.checked).toBe(true);
    });

    it('lists the same bindable actions as the backend', () => {
        const here = path.dirname(fileURLToPath(import.meta.url));
        const js = fs.readFileSync(path.join(here, 'global-shortcut.js'), 'utf8');
        const rs = fs.readFileSync(path.join(here, '../../src-tauri/src/global_shortcut.rs'), 'utf8');
        const jsBlock = /const SUPPORTED_ACTIONS = \[([\s\S]*?)\];/.exec(js)?.[1] || '';
        const rsBlock = /const KNOWN_ACTIONS: \[&str; \d+\] = \[([\s\S]*?)\];/.exec(rs)?.[1] || '';
        const jsIds = [...jsBlock.matchAll(/id: '([^']+)'/g)].map((m) => m[1]);
        const rsIds = [...rsBlock.matchAll(/"([^"]+)"/g)].map((m) => m[1]);
        expect(jsIds.length).toBeGreaterThan(0);
        expect(rsIds).toEqual(jsIds);
    });
});
