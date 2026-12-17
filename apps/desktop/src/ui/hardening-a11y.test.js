// @ts-check
import { describe, it, expect, vi, afterEach } from 'vitest';

const { invokeMock, confirmMock } = vi.hoisted(() => ({
    invokeMock: vi.fn().mockResolvedValue([]),
    confirmMock: vi.fn(),
}));

vi.mock('../api.js', () => ({
    invoke: invokeMock,
    closeAllConnections: vi.fn(),
    switchProxy: vi.fn(),
    getProxies: vi.fn(),
    SPECIAL_PROXY_NAMES: new Set(),
}));

vi.mock('./notifications.js', async (importOriginal) => ({
    ...(await importOriginal()),
    showConfirmModal: (
        /** @type {string} */ title,
        /** @type {string} */ message,
        /** @type {any} */ options,
    ) => confirmMock(title, message, options),
}));

import { updateModeUI } from './modes.js';
import { pluginExecuteHook } from './prism.js';
import { readSrc as read, parseIndex } from '../test/index-dom.js';

afterEach(() => {
    document.body.innerHTML = '';
    invokeMock.mockClear();
    confirmMock.mockClear();
});

describe('home and settings page switches and theme swatches accessibility', () => {
    it('app toggles have valid aria-labelledby and aria-describedby references', () => {
        const doc = parseIndex();
        const switches = [
            { toggleId: 'sys-proxy-toggle', titleId: 'sys-proxy-title', descId: 'proxy-status-text' },
            { toggleId: 'tun-proxy-toggle', titleId: 'home-tun-title', descId: 'tun-status-text' },
            { toggleId: 'setting-failover', titleId: 'setting-failover-title', descId: 'setting-failover-desc' },
            { toggleId: 'smart-toggle', titleId: 'smart-toggle-title', descId: 'smart-toggle-desc' },
            { toggleId: 'smart-auto-test-toggle', titleId: 'smart-auto-test-title', descId: 'smart-auto-test-desc' },
            { toggleId: 'dns-rewrite-toggle', titleId: 'setting-dns-rewrite-title', descId: 'setting-dns-rewrite-desc' },
            { toggleId: 'webrtc-leak-toggle', titleId: 'setting-webrtc-leak-title', descId: 'setting-webrtc-leak-desc' },
        ];
        for (const { toggleId, titleId, descId } of switches) {
            const toggle = doc.getElementById(toggleId);
            expect(toggle, toggleId).toBeTruthy();
            expect(toggle?.getAttribute('aria-labelledby')).toBe(titleId);
            expect(toggle?.getAttribute('aria-describedby')).toBe(descId);

            expect(doc.getElementById(titleId), titleId).toBeTruthy();
            expect(doc.getElementById(descId), descId).toBeTruthy();
        }

        const modalSwitches = [
            { file: 'ui/global-shortcut.js', toggleId: 'shortcut-enable-toggle', labelId: 'shortcut-enable-label' },
            { file: 'ui/settings.js', toggleId: 'log-app-toggle', labelId: 'log-app-label' },
            { file: 'ui/settings.js', toggleId: 'log-core-toggle', labelId: 'log-core-label' },
        ];
        for (const { file, toggleId, labelId } of modalSwitches) {
            const src = read(file);
            expect(src, file).toContain(`id="${labelId}"`);
            // The association must live on the toggle input itself: a bare
            // string search would stay green if the attribute moved to some
            // other element, so find the input tag by id and check its own
            // aria-labelledby.
            const inputTag = src
                .match(/<input[^>]*>/g)
                ?.find((tag) => tag.includes(`id="${toggleId}"`));
            expect(inputTag, `${file}:${toggleId}`).toBeTruthy();
            expect(inputTag, `${file}:${toggleId}`).toContain(
                `aria-labelledby="${labelId}"`,
            );
        }

        const portBtn = doc.getElementById('port-config-btn');
        expect(portBtn).toBeTruthy();
        expect(portBtn?.getAttribute('aria-labelledby')).toBe('setting-port-title current-port-display');
        expect(portBtn?.getAttribute('aria-describedby')).toBe('setting-port-desc');
        // The referenced IDs must resolve to real elements, otherwise the
        // association silently does nothing for screen readers.
        for (const id of (portBtn?.getAttribute('aria-labelledby') || '').split(/\s+/).filter(Boolean)) {
            expect(doc.getElementById(id), id).toBeTruthy();
        }
        for (const id of (portBtn?.getAttribute('aria-describedby') || '').split(/\s+/).filter(Boolean)) {
            expect(doc.getElementById(id), id).toBeTruthy();
        }
    });

    it('DNS and Port configuration modal inputs have valid aria-describedby associations', () => {
        const doc = parseIndex();
        const modalFields = [
            { inputId: 'dns-nameservers-input', descId: 'dns-nameservers-hint' },
            { inputId: 'dns-fallbacks-input', descId: 'dns-fallbacks-hint' },
            { inputId: 'port-mixed-input', descId: 'port-mixed-hint' },
            { inputId: 'port-socks-input', descId: 'port-socks-hint' },
            { inputId: 'port-redir-input', descId: 'port-zero-hint' },
            { inputId: 'port-tproxy-input', descId: 'port-zero-hint' },
        ];
        for (const { inputId, descId } of modalFields) {
            const input = doc.getElementById(inputId);
            expect(input, inputId).toBeTruthy();
            expect(input?.getAttribute('aria-describedby')).toBe(descId);
            expect(doc.getElementById(descId), descId).toBeTruthy();
        }
    });

    it('settings segmented controls carry role="group" and translatable aria-labels', () => {
        const doc = parseIndex();
        const controls = [
            { id: 'setting-theme-mode-container', key: 'theme' },
            { id: 'setting-home-mode-container', key: 'homePageMode' },
        ];
        for (const { id, key } of controls) {
            const el = doc.getElementById(id);
            expect(el, id).toBeTruthy();
            expect(el?.getAttribute('role')).toBe('group');
            expect(el?.getAttribute('aria-label')).toBeTruthy();
            expect(el?.getAttribute('data-i18n-aria-label')).toBe(key);
        }
    });

    it('preset and custom theme color swatches carry translatable aria-labels and titles', () => {
        const doc = parseIndex();
        const swatches = [
            { theme: 'blue', key: 'themeColorBlue' },
            { theme: 'green', key: 'themeColorGreen' },
            { theme: 'orange', key: 'themeColorOrange' },
            { theme: 'pink', key: 'themeColorPink' },
        ];
        for (const { theme, key } of swatches) {
            const btn = doc.querySelector(`button.theme-swatch[data-theme="${theme}"]`);
            expect(btn, theme).toBeTruthy();
            expect(btn?.getAttribute('aria-label')).toBeTruthy();
            expect(btn?.getAttribute('data-i18n-aria-label')).toBe(key);
            expect(btn?.getAttribute('title')).toBeTruthy();
            expect(btn?.getAttribute('data-i18n-title')).toBe(key);
        }

        const customInput = doc.getElementById('custom-theme-color');
        expect(customInput).toBeTruthy();
        expect(customInput?.getAttribute('aria-label')).toBe('Custom');
        expect(customInput?.getAttribute('data-i18n-aria-label')).toBe('themeColorCustom');
        expect(customInput?.getAttribute('title')).toBe('Custom');
        expect(customInput?.getAttribute('data-i18n-title')).toBe('themeColorCustom');
    });

    it('app opacity range slider carries aria-valuetext and aria-label', () => {
        const doc = parseIndex();
        const slider = doc.getElementById('setting-opacity');
        expect(slider).toBeTruthy();
        expect(slider?.tagName).toBe('INPUT');
        expect(slider?.getAttribute('type')).toBe('range');
        expect(slider?.getAttribute('aria-label')).toBeTruthy();
        expect(slider?.getAttribute('data-i18n-aria-label')).toBe('appOpacity');
        expect(slider?.getAttribute('aria-valuetext')).toBe('100%');
    });

    it('opacity init clamps saved values to the slider range and announces them', async () => {
        const { initThemeSettings } = await import('./settings/theme.js');
        document.body.innerHTML =
            '<input type="range" id="setting-opacity" min="10" max="100" value="100">' +
            '<span id="opacity-val-text">100%</span>';
        const slider = /** @type {HTMLInputElement} */ (document.getElementById('setting-opacity'));
        const valText = document.getElementById('opacity-val-text');
        const api = initThemeSettings({
            savedTheme: null,
            savedThemeMode: null,
            savedOpacity: 5,
            appMainContainer: null,
            appTitleIcon: null,
            themeCircles: [],
            customColorInput: null,
            opacitySlider: slider,
            opacityValText: valText,
            themeModeContainer: null,
            themeModeButtons: [],
            save: () => {},
        });
        // A saved 5 is below the slider minimum: everything must agree on 10.
        expect(slider.value).toBe('10');
        expect(slider.getAttribute('aria-valuetext')).toBe('10%');
        expect(valText?.textContent).toBe('10%');
        // A fractional saved value snaps to the slider's whole steps.
        document.body.innerHTML =
            '<input type="range" id="setting-opacity" min="10" max="100" value="100">' +
            '<span id="opacity-val-text">100%</span>';
        const slider2 = /** @type {HTMLInputElement} */ (document.getElementById('setting-opacity'));
        const valText2 = document.getElementById('opacity-val-text');
        const api2 = initThemeSettings({
            savedTheme: null,
            savedThemeMode: null,
            savedOpacity: 55.5,
            appMainContainer: null,
            appTitleIcon: null,
            themeCircles: [],
            customColorInput: null,
            opacitySlider: slider2,
            opacityValText: valText2,
            themeModeContainer: null,
            themeModeButtons: [],
            save: () => {},
        });
        expect(slider2.value).toBe('56');
        expect(slider2.getAttribute('aria-valuetext')).toBe('56%');
        expect(valText2?.textContent).toBe('56%');
        api2.cancelPendingOpacity();
        // Dragging the slider updates the announcement.
        slider.value = '50';
        slider.dispatchEvent(new Event('input', { bubbles: true }));
        expect(slider.getAttribute('aria-valuetext')).toBe('50%');
        expect(valText?.textContent).toBe('50%');
        api.cancelPendingOpacity();
    });

    it('a pending opacity save can be cancelled (restore defaults)', async () => {
        const { initThemeSettings } = await import('./settings/theme.js');
        document.body.innerHTML =
            '<input type="range" id="setting-opacity" min="10" max="100" value="100">';
        const slider = /** @type {HTMLInputElement} */ (document.getElementById('setting-opacity'));
        const api = initThemeSettings({
            savedTheme: null,
            savedThemeMode: null,
            savedOpacity: 100,
            appMainContainer: null,
            appTitleIcon: null,
            themeCircles: [],
            customColorInput: null,
            opacitySlider: slider,
            opacityValText: null,
            themeModeContainer: null,
            themeModeButtons: [],
            save: () => {},
        });
        invokeMock.mockClear();
        slider.value = '30';
        slider.dispatchEvent(new Event('input', { bubbles: true }));
        api.cancelPendingOpacity();
        await new Promise((resolve) => setTimeout(resolve, 120));
        // The debounced save must not fire after cancellation.
        expect(invokeMock).not.toHaveBeenCalled();
    });

    it('an uncancelled opacity input schedules a save', async () => {
        const { initThemeSettings } = await import('./settings/theme.js');
        document.body.innerHTML =
            '<input type="range" id="setting-opacity" min="10" max="100" value="100">';
        const slider = /** @type {HTMLInputElement} */ (document.getElementById('setting-opacity'));
        initThemeSettings({
            savedTheme: null,
            savedThemeMode: null,
            savedOpacity: 100,
            appMainContainer: null,
            appTitleIcon: null,
            themeCircles: [],
            customColorInput: null,
            opacitySlider: slider,
            opacityValText: null,
            themeModeContainer: null,
            themeModeButtons: [],
            save: () => {},
        });
        invokeMock.mockClear();
        slider.value = '30';
        slider.dispatchEvent(new Event('input', { bubbles: true }));
        await new Promise((resolve) => setTimeout(resolve, 120));
        // Without cancellation the debounced save must go through.
        expect(invokeMock).toHaveBeenCalledWith('patch_settings', { patch: { app_opacity: 30 } });
    });
});

describe('modal dialog accessibility', () => {
    it('modal overlays in index.html carry proper role, aria-modal, and valid aria-labelledby targets', () => {
        const doc = parseIndex();
        const modals = [
            'modal-bg',
            'plugin-panel',
            'dns-config-modal',
            'port-config-modal',
            'fullscreen-editor-overlay',
        ];

        for (const id of modals) {
            const el = doc.getElementById(id);
            expect(el, id).toBeTruthy();
            expect(el?.getAttribute('role'), id).toBe('dialog');
            expect(el?.getAttribute('aria-modal'), id).toBe('true');

            const titleId = el?.getAttribute('aria-labelledby');
            expect(titleId, `${id} aria-labelledby`).toBeTruthy();
            if (titleId) {
                expect(doc.getElementById(titleId), `${id} title element #${titleId}`).toBeTruthy();
            }
        }
    });
});

describe('menu triggers accessibility', () => {
    it('index.html dropdown triggers carry aria-haspopup="menu" and aria-expanded attributes', () => {
        const doc = parseIndex();
        const triggers = ['proxy-group-trigger', 'sort-btn', 'copy-env-format-btn', 'plugin-new-btn', 'plugin-more-btn'];
        for (const id of triggers) {
            const btn = doc.getElementById(id);
            expect(btn, id).toBeTruthy();
            expect(btn?.getAttribute('aria-haspopup')).toBe('menu');
            expect(btn?.getAttribute('aria-expanded')).toBe('false');
        }
    });

    it('proxy toolbar buttons carry translatable tooltips without overriding accessible names', () => {
        const doc = parseIndex();
        const buttons = [
            { id: 'proxy-group-trigger', titleKey: 'consoleNodePicker' },
            { id: 'sort-btn', titleKey: 'consoleSortHint' },
            { id: 'test-all-btn', titleKey: 'testLatency' },
        ];
        for (const { id, titleKey } of buttons) {
            const btn = doc.getElementById(id);
            expect(btn, id).toBeTruthy();
            expect(btn?.getAttribute('data-i18n-title')).toBe(titleKey);
            expect(btn?.getAttribute('title')).toBeTruthy();
            // The accessible name must keep coming from the button's visible
            // content (selected group / current sort mode); a static
            // aria-label would hide it from screen readers.
            expect(btn?.getAttribute('aria-label')).toBeNull();
        }
    });
});

describe('buttons carry translatable aria-labels', () => {
    it('index.html buttons carry translatable aria-labels', () => {
        const doc = parseIndex();
        for (const [id, key, hasTitle] of [
            ['fullscreen-editor-close-btn', 'close', false],
            ['btn-back-settings', 'backToSettings', false],
            ['add-tunnel-btn', 'add', false],
            ['open-plugins-btn', 'overrideTitle', true],
            ['update-all-sub-btn', 'updateAll', true],
            ['add-sub-btn', 'addSubscription', true],
            ['copy-env-btn', 'copyProxyEnv', true],
            ['rl-btn-new-group', 'ruleLibraryNewGroup', true],
            ['rl-btn-import', 'ruleLibraryImport', true],
            ['plugin-new-btn', 'overrideNew', true],
        ]) {
            const btn = doc.getElementById(id);
            expect(btn, id).toBeTruthy();
            expect(btn?.getAttribute('aria-label'), id).toBeTruthy();
            expect(btn?.getAttribute('data-i18n-aria-label'), id).toBe(key);
            if (hasTitle) {
                expect(btn?.getAttribute('title'), id).toBeTruthy();
                expect(btn?.getAttribute('data-i18n-title'), id).toBe(key);
            }
        }
    });

    it('modal close buttons built in JS carry aria-labels', () => {
        const files = {
            'ui/global-shortcut.js': ['shortcut-modal-close'],
            'ui/settings.js': ['log-modal-close', 'log-export-modal-close', 'smart-modal-close'],
            'ui/settings/subscriptions.js': ['edit-modal-close'],
        };
        for (const [file, ids] of Object.entries(files)) {
            const src = read(file);
            for (const id of ids) {
                const tag = src.match(new RegExp(`<button[^>]*id="${id}"[^>]*>`))?.[0] ?? '';
                expect(tag, id).toContain('aria-label="${escapeHtml(t.close');
            }
        }
    });
});

describe('proxy mode selector', () => {
    const mount = () => {
        document.body.innerHTML = `
            <div data-page="home">
                <div id="mode-selector-container" role="group">
                    <div id="mode-slider"></div>
                    <button data-mode="rule" aria-pressed="true">Rule</button>
                    <button data-mode="global" aria-pressed="false">Global</button>
                    <button data-mode="direct" aria-pressed="false">Direct</button>
                </div>
            </div>
            <div class="conn-row" role="button" data-mode="active"></div>
            <div id="dz-mode-seg"><button data-mode="rule" class="active">Rule</button></div>`;
    };

    it('index.html exposes the selector as a labelled group with pressed state', () => {
        const doc = parseIndex();
        const group = doc.getElementById('mode-selector-container');
        expect(group?.getAttribute('role')).toBe('group');
        expect(group?.getAttribute('data-i18n-aria-label')).toBe('mode');
        expect(group?.querySelectorAll('button[aria-pressed]').length).toBe(3);
    });

    it('marks only the matching home button as pressed', () => {
        mount();
        updateModeUI('global');
        const pressed = [...document.querySelectorAll('#mode-selector-container button')].map((b) => b.getAttribute('aria-pressed'));
        expect(pressed).toEqual(['false', 'true', 'false']);
        expect(document.querySelector('[data-mode="global"]')?.classList.contains('text-[var(--text-primary)]')).toBe(true);
        expect(document.getElementById('mode-slider')?.style.transform).toContain('100%');
    });

    it('leaves other [data-mode] elements alone', () => {
        mount();
        updateModeUI('direct');
        const row = document.querySelector('.conn-row');
        expect(row?.hasAttribute('aria-pressed')).toBe(false);
        expect(row?.className).toBe('conn-row');
        const consoleBtn = document.querySelector('#dz-mode-seg button');
        expect(consoleBtn?.hasAttribute('aria-pressed')).toBe(false);
        expect(consoleBtn?.className).toBe('active');
    });

    it('ignores unknown modes', () => {
        mount();
        updateModeUI('bogus');
        expect(document.querySelector('[data-mode="rule"]')?.getAttribute('aria-pressed')).toBe('true');
    });
});

describe('pluginExecuteHook', () => {
    it('sends the arguments the backend command expects', async () => {
        await pluginExecuteHook('on_config_load', { a: 1 });
        expect(invokeMock).toHaveBeenCalledWith('plugin_execute_hook', { hookName: 'on_config_load', config: {}, hookData: { a: 1 } });
    });

    it('defaults hook data and config to empty objects', async () => {
        await pluginExecuteHook('on_config_load');
        expect(invokeMock).toHaveBeenCalledWith('plugin_execute_hook', { hookName: 'on_config_load', config: {}, hookData: {} });
    });
});

describe('kv store and plugin action buttons accessibility', () => {
    it('kv store action buttons carry title and aria-label attributes', () => {
        const src = read('ui/plugins-smart.js');
        expect(src).toContain('class="kv-delete-key-btn');
        expect(src).toMatch(/class="kv-delete-key-btn[^>]*title="Delete key"/);
        expect(src).toMatch(/class="kv-delete-key-btn[^>]*aria-label="\${escapeAttr\(`Delete key \${String\(e\.key \?\? ''\)\}`\)}"/);

        expect(src).toContain('class="kv-edit-btn');
        expect(src).toMatch(/class="kv-edit-btn[^>]*title="Edit value"/);
        expect(src).toMatch(/class="kv-edit-btn[^>]*aria-label="\${escapeAttr\(`Edit value for \${String\(e\.key \?\? ''\)\}`\)}"/);
    });

    it('plugin list action buttons carry title and aria-label attributes', () => {
        const src = read('ui/plugins-smart.js');
        expect(src).toMatch(/data-action="\${isLoaded \? 'unload' : 'load'}"[^>]*aria-label=/);
        expect(src).toMatch(/data-action="execute"[^>]*aria-label=/);
        expect(src).toMatch(/data-action="delete"[^>]*aria-label=/);
    });
});

describe('subscription action buttons accessibility', () => {
    it('subscription card edit, delete, and update buttons carry aria-label attributes with subscription display name', () => {
        const src = read('ui/settings/subscriptions.js');
        expect(src).toMatch(/editBtn\.setAttribute\('aria-label',\s*`\$\{t\.editSubscription \|\| 'Edit'\}: \$\{displayName\}`\)/);
        expect(src).toMatch(/delBtn\.setAttribute\('aria-label',\s*`\$\{t\.delete \|\| 'Delete'\}: \$\{displayName\}`\)/);
        expect(src).toMatch(/updateBtn\.setAttribute\('aria-label',\s*`\$\{t\?\.update \|\| 'Update'\}: \$\{displayName\}`\)/);
    });
});

describe('tunnel item delete button accessibility and confirmation', () => {
    /**
     * Render tunnels and return the list plus the settings API.
     * @param {any[]} initialTunnels
     * @param {any} saveMock
     */
    async function renderTunnels(initialTunnels, saveMock) {
        const { initTunnelSettings } = await import('./settings/tunnels.js');
        const list = document.createElement('div');
        const empty = document.createElement('div');
        const api = initTunnelSettings({
            addTunnelBtn: null,
            tunnelsList: list,
            tunnelsEmpty: empty,
            initialTunnels: [],
            initialKnown: false,
            saveConfigToCore: saveMock,
        });
        // Read from the core while a.yaml runs, as the settings page does.
        api.setTunnels(initialTunnels, undefined, 'a.yaml');
        return { api, list, empty };
    }

    /** Let the async delete handler run to its next await point. */
    async function flush() {
        await new Promise((resolve) => setTimeout(resolve, 0));
        await new Promise((resolve) => setTimeout(resolve, 0));
    }

    /**
     * Click a delete button and hold its confirmation open.
     * @param {Element | null} delBtn
     * @returns {(value: boolean) => void} call it to resolve the pending confirmation
     */
    function clickAndHoldConfirm(delBtn) {
        /** @type {(value: boolean) => void} */
        let resolveConfirm = () => {};
        confirmMock.mockImplementationOnce(
            () => new Promise((resolve) => { resolveConfirm = resolve; }),
        );
        expect(delBtn).toBeTruthy();
        delBtn?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        return (value) => resolveConfirm(value);
    }

    /**
     * Render three tunnels and delete the middle one, then the first
     * one, while the first save is still pending. Saves run in action
     * order, so only the first save has been sent when this returns.
     * @returns {Promise<{ list: HTMLElement, saveMock: any, resolveSaves: ((value: boolean) => void)[], tunnelA: any, tunnelB: any, tunnelC: any }>}
     */
    async function deleteOverlappingTunnels() {
        const tunnelA = { network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' };
        const tunnelB = { network: ['tcp'], address: '127.0.0.1:9090', target: '2.2.2.2:80' };
        const tunnelC = { network: ['tcp'], address: '127.0.0.1:7070', target: '3.3.3.3:80' };
        /** @type {((value: boolean) => void)[]} */
        const resolveSaves = [];
        const saveMock = vi.fn(() => new Promise((resolve) => { resolveSaves.push(resolve); }));
        const { list } = await renderTunnels([tunnelA, tunnelB, tunnelC], saveMock);

        confirmMock.mockResolvedValue(true);
        const buttons = list.querySelectorAll('.btn-delete-icon');
        buttons[1]?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        await flush();
        expect(saveMock).toHaveBeenCalledTimes(1);

        // The second save waits behind the first: still one call until
        // the first save settles.
        buttons[0]?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        await flush();
        expect(saveMock).toHaveBeenCalledTimes(1);

        return { list, saveMock, resolveSaves, tunnelA, tunnelB, tunnelC };
    }

    it('tunnel item delete button carries the tunnel address in title and aria-label', async () => {
        const saveMock = vi.fn().mockResolvedValue(true);
        const { list } = await renderTunnels(
            [{ network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' }],
            saveMock,
        );

        const delBtn = list.querySelector('.btn-delete-icon');
        expect(delBtn).toBeTruthy();
        expect(delBtn?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:8080');
        expect(delBtn?.getAttribute('title')).toBe('Delete 127.0.0.1:8080');
    });

    it('cancelling the confirmation leaves the tunnel and saves nothing', async () => {
        confirmMock.mockResolvedValue(false);
        const saveMock = vi.fn().mockResolvedValue(true);
        const { list } = await renderTunnels(
            [{ network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' }],
            saveMock,
        );

        list.querySelector('.btn-delete-icon')?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        await flush();

        expect(confirmMock).toHaveBeenCalledTimes(1);
        expect(saveMock).not.toHaveBeenCalled();
        expect(list.querySelector('.btn-delete-icon')).toBeTruthy();
    });

    it('confirming the deletion saves the shortened list', async () => {
        confirmMock.mockResolvedValue(true);
        const saveMock = vi.fn().mockResolvedValue(true);
        const { list, empty } = await renderTunnels(
            [{ network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' }],
            saveMock,
        );

        list.querySelector('.btn-delete-icon')?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        await vi.waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));

        expect(saveMock).toHaveBeenCalledWith({ tunnels: [] }, 'a.yaml');
        expect(list.querySelector('.btn-delete-icon')).toBeNull();
        expect(empty.style.display).toBe('block');
    });

    it('a tunnel replaced while confirmation waits is not deleted', async () => {
        const saveMock = vi.fn().mockResolvedValue(true);
        const tunnelA = { network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' };
        const tunnelB = { network: ['tcp'], address: '127.0.0.1:9090', target: '2.2.2.2:80' };
        const { api, list } = await renderTunnels([tunnelA, tunnelB], saveMock);

        const resolveConfirm = clickAndHoldConfirm(list.querySelector('.btn-delete-icon'));
        await flush();
        expect(confirmMock).toHaveBeenCalledTimes(1);

        // The list is replaced from outside (e.g. settings reload) while
        // the confirmation is still waiting: tunnel A is gone entirely.
        api.setTunnels([{ network: ['tcp'], address: '10.0.0.1:9000', target: '3.3.3.3:80' }], undefined, 'a.yaml');
        resolveConfirm(true);
        await flush();

        expect(saveMock).not.toHaveBeenCalled();
        expect(list.textContent).toContain('10.0.0.1:9000');
    });

    it('a tunnel that moved while confirmation waits is still the one deleted', async () => {
        const saveMock = vi.fn().mockResolvedValue(true);
        const tunnelA = { network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' };
        const tunnelB = { network: ['tcp'], address: '127.0.0.1:9090', target: '2.2.2.2:80' };
        const { api, list } = await renderTunnels([tunnelA, tunnelB], saveMock);

        const buttons = list.querySelectorAll('.btn-delete-icon');
        const resolveConfirm = clickAndHoldConfirm(buttons[1]);
        await flush();

        // Same tunnels, swapped order: B now sits at index 0.
        api.setTunnels([tunnelB, tunnelA], undefined, 'a.yaml');
        resolveConfirm(true);
        await vi.waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));

        expect(saveMock).toHaveBeenCalledWith({ tunnels: [tunnelA] }, 'a.yaml');
    });

    it('a tunnel replaced by an identical copy while confirmation waits is still deleted', async () => {
        // A settings reload replaces the list objects while the
        // confirmation is open, but the same rule is still there: the
        // confirmed deletion must go through, not silently give up
        // because the object identity changed.
        const saveMock = vi.fn().mockResolvedValue(true);
        const tunnelA = { network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' };
        const tunnelB = { network: ['tcp'], address: '127.0.0.1:9090', target: '2.2.2.2:80' };
        const { api, list } = await renderTunnels([tunnelA, tunnelB], saveMock);

        const resolveConfirm = clickAndHoldConfirm(list.querySelector('.btn-delete-icon'));
        await flush();

        // Fresh objects, same values: identity fails, value match finds A.
        api.setTunnels([
            { network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' },
            { network: ['tcp'], address: '127.0.0.1:9090', target: '2.2.2.2:80' },
        ], undefined, 'a.yaml');
        resolveConfirm(true);
        await vi.waitFor(() => expect(saveMock).toHaveBeenCalledTimes(1));

        expect(saveMock).toHaveBeenCalledWith({
            tunnels: [{ network: ['tcp'], address: '127.0.0.1:9090', target: '2.2.2.2:80' }],
        }, 'a.yaml');
    });

    it('a confirmed deletion is abandoned when the value match is ambiguous', async () => {
        // Two identical rules: after a reload the confirmed button no
        // longer identifies one row, so the deletion must not pick one
        // at random.
        const saveMock = vi.fn().mockResolvedValue(true);
        const tunnel = { network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' };
        const { api, list } = await renderTunnels([tunnel, { ...tunnel }], saveMock);

        const resolveConfirm = clickAndHoldConfirm(list.querySelector('.btn-delete-icon'));
        await flush();

        api.setTunnels([{ ...tunnel }, { ...tunnel }], undefined, 'a.yaml');
        resolveConfirm(true);
        await flush();

        expect(saveMock).not.toHaveBeenCalled();
    });

    it('a failed save that a later save overrules is not put back', async () => {
        // Two deletions overlap: B (middle) is deleted first, then A
        // (before it) while B's save is still pending. Saves run in
        // action order, so B's save settles first and fails. A's save
        // was started later and sends the list without A and B: when the
        // core takes it, both deletions are what it runs, and the list
        // shows that.
        const { list, saveMock, resolveSaves, tunnelC } = await deleteOverlappingTunnels();

        resolveSaves[0](false);
        await vi.waitFor(() => expect(saveMock).toHaveBeenCalledTimes(2));
        expect(saveMock).toHaveBeenNthCalledWith(2, { tunnels: [tunnelC] }, 'a.yaml');
        resolveSaves[1](true);
        await flush();

        const remaining = list.querySelectorAll('.btn-delete-icon');
        expect(remaining).toHaveLength(1);
        expect(remaining[0]?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:7070');
    });

    it('both overlapping saves failing restores the original order', async () => {
        // Delete B, then A; both saves fail. B comes back before C,
        // and A must come back before B — not after it, where the
        // shared neighbour anchor alone would put it.
        const { list, saveMock, resolveSaves } = await deleteOverlappingTunnels();

        resolveSaves[0](false);
        await vi.waitFor(() => expect(saveMock).toHaveBeenCalledTimes(2));
        resolveSaves[1](false);
        await flush();

        const remaining = list.querySelectorAll('.btn-delete-icon');
        expect(remaining).toHaveLength(3);
        expect(remaining[0]?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:8080');
        expect(remaining[1]?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:9090');
        expect(remaining[2]?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:7070');
    });

    it('a failed save re-renders the row after a language apply ran mid-save', async () => {
        // The delete splices the row out, then waits on the save. A
        // language apply in between re-renders from the spliced list,
        // so the row is gone onscreen; when the save fails the restore
        // must re-render, or the row stays missing until the next add
        // or delete.
        const tunnel = { network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' };
        /** @type {(value: boolean) => void} */
        let resolveSave = () => {};
        const saveMock = vi.fn(() => new Promise((resolve) => { resolveSave = resolve; }));
        const { list } = await renderTunnels([tunnel], saveMock);

        confirmMock.mockResolvedValue(true);
        list.querySelector('.btn-delete-icon')?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        await flush();
        expect(saveMock).toHaveBeenCalledTimes(1);

        const { Bus, Events } = await import('./events.js');
        Bus.emit(Events.I18N_APPLIED);
        expect(list.querySelector('.btn-delete-icon')).toBeNull();

        resolveSave(false);
        await flush();
        expect(list.querySelector('.btn-delete-icon')?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:8080');
    });

    it('switching language re-renders the tunnel delete labels', async () => {
        // The labels are built from the current language at render time:
        // after a language switch they must follow without waiting for
        // the next add or delete. The dropdown applies translations
        // first (I18N_APPLIED fires while the store still holds the old
        // language) and only then updates the store, so the labels must
        // follow LANGUAGE_CHANGED, not the earlier apply.
        const { appStore } = await import('./state.js');
        const { Bus, Events } = await import('./events.js');
        const previousLang = appStore.get('currentLang');
        appStore.set('currentLang', 'en');
        try {
            const saveMock = vi.fn().mockResolvedValue(true);
            const { list } = await renderTunnels(
                [{ network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' }],
                saveMock,
            );
            expect(list.querySelector('.btn-delete-icon')?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:8080');

            // The apply fires first, store still English: no change yet.
            Bus.emit(Events.I18N_APPLIED);
            expect(list.querySelector('.btn-delete-icon')?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:8080');

            // The store updates, then LANGUAGE_CHANGED: labels follow.
            appStore.set('currentLang', 'zh');
            Bus.emit(Events.LANGUAGE_CHANGED);
            expect(list.querySelector('.btn-delete-icon')?.getAttribute('aria-label')).toBe('删除 127.0.0.1:8080');
            expect(list.querySelector('.btn-delete-icon')?.getAttribute('title')).toBe('删除 127.0.0.1:8080');
        } finally {
            appStore.set('currentLang', previousLang);
        }
    });

    it('tunnel item delete button uses the current language for title and aria-label', async () => {
        // The label is built from the current language at render time: a
        // lookup stuck on English would pass the default-language checks
        // above while showing the wrong text to other locales.
        const { appStore } = await import('./state.js');
        const previousLang = appStore.get('currentLang');
        appStore.set('currentLang', 'zh');
        try {
            const saveMock = vi.fn().mockResolvedValue(true);
            const { list } = await renderTunnels(
                [{ network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' }],
                saveMock,
            );
            const delBtn = list.querySelector('.btn-delete-icon');
            expect(delBtn?.getAttribute('aria-label')).toBe('删除 127.0.0.1:8080');
            expect(delBtn?.getAttribute('title')).toBe('删除 127.0.0.1:8080');
        } finally {
            appStore.set('currentLang', previousLang);
        }
    });

    it('a failed save does not reinsert the tunnel into a replaced list', async () => {
        // The list is replaced from outside (e.g. settings reload) while
        // the delete's save is still pending, and the save then fails:
        // the deleted tunnel must not be spliced back into the new list
        // at its stale index — that list is authoritative.
        const tunnelA = { network: ['tcp'], address: '127.0.0.1:8080', target: '1.1.1.1:80' };
        const tunnelB = { network: ['tcp'], address: '127.0.0.1:9090', target: '2.2.2.2:80' };
        /** @type {(value: boolean) => void} */
        let resolveSave = () => {};
        const saveMock = vi.fn(() => new Promise((resolve) => { resolveSave = resolve; }));
        const { api, list } = await renderTunnels([tunnelA, tunnelB], saveMock);

        confirmMock.mockResolvedValue(true);
        list.querySelector('.btn-delete-icon')?.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        await flush();
        expect(saveMock).toHaveBeenCalledTimes(1);

        api.setTunnels([tunnelB], undefined, 'a.yaml');
        resolveSave(false);
        await flush();

        // The new list is authoritative: re-rendering it shows only B.
        api.renderTunnels();
        const buttons = list.querySelectorAll('.btn-delete-icon');
        expect(buttons).toHaveLength(1);
        expect(buttons[0]?.getAttribute('aria-label')).toBe('Delete 127.0.0.1:9090');
    });
});
