// @vitest-environment happy-dom
import { describe, it, expect, vi } from 'vitest';

const getConfig = vi.fn();
const patchConfig = vi.fn(async () => {});
async function defaultDnsInvoke(command) {
    if (command === 'speed_test_ready_generation') return 7;
    return command === 'apply_runtime_dns' ? patchConfig() : null;
}
vi.mock('../api.js', () => ({
    getConfig,
    patchConfig,
    closeAllConnections: vi.fn(async () => {}),
    invoke: vi.fn(defaultDnsInvoke),
}));
const getSetting = vi.fn(async () => false);
const saveSettingChecked = vi.fn(async () => true);
vi.mock('./settings-helpers.js', () => ({
    getSetting,
    saveSetting: vi.fn(async () => {}),
    saveSettingChecked,
    saveSettingsChecked: vi.fn(async () => true),
}));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));

describe('DNS rewrite switch at startup', () => {
    it('times out a stuck saved-choice read and ignores its late legacy migration', async () => {
        vi.resetModules();
        vi.useFakeTimers();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = document.getElementById('dns-rewrite-toggle');
        const { invoke } = await import('../api.js');
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        vi.mocked(invoke).mockReset().mockImplementation(defaultDnsInvoke);
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        patchConfig.mockReset().mockResolvedValue(undefined);
        saveSettingChecked.mockReset().mockResolvedValue(true);
        let finishRead;
        getSetting.mockReset().mockResolvedValue(false).mockImplementationOnce(() => new Promise((resolve) => { finishRead = resolve; }));
        localStorage.setItem('dnsRewrite', 'true');
        const startup = initDnsRewriteToggle();
        let settled = false;
        void startup.then(() => { settled = true; });
        try {
            await vi.advanceTimersByTimeAsync(9999);
            expect(settled).toBe(false);
            expect(patchConfig).not.toHaveBeenCalled();
            await vi.advanceTimersByTimeAsync(1);
            await startup;
            expect(toggle.disabled).toBe(true);
            await vi.advanceTimersByTimeAsync(1000);
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(false);
            expect(patchConfig).toHaveBeenCalledOnce();
            expect(getSetting).toHaveBeenCalledTimes(2);
            finishRead(null);
            await vi.advanceTimersByTimeAsync(0);
            expect(saveSettingChecked).not.toHaveBeenCalled();
            expect(localStorage.getItem('dnsRewrite')).toBe('true');
            expect(patchConfig).toHaveBeenCalledOnce();
        } finally {
            finishRead?.(null);
            try { await vi.advanceTimersByTimeAsync(11_000); await startup; }
            finally { localStorage.removeItem('dnsRewrite'); vi.clearAllTimers(); vi.useRealTimers(); getSetting.mockReset().mockResolvedValue(false); }
        }
    });

    it('retries startup after GET_SETTINGS stalls while preparing DNS servers', async () => {
        vi.resetModules();
        vi.useFakeTimers();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = document.getElementById('dns-rewrite-toggle');
        const { invoke } = await import('../api.js');
        const { initDnsRewriteToggle, DEFAULT_DNS_CONFIG } = await import('./dns-shared.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockReset().mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
        patchConfig.mockReset().mockResolvedValue(undefined);
        let settingsReads = 0;
        let finishRead;
        vi.mocked(invoke).mockReset().mockImplementation(async (command) => {
            if (command === 'get_settings') {
                if (++settingsReads === 1) return new Promise((resolve) => { finishRead = resolve; });
                return {};
            }
            return defaultDnsInvoke(command);
        });
        const startup = initDnsRewriteToggle();
        try {
            await vi.advanceTimersByTimeAsync(9999);
            expect(patchConfig).not.toHaveBeenCalled();
            await vi.advanceTimersByTimeAsync(1);
            await startup;
            expect(toggle.disabled).toBe(true);
            await vi.advanceTimersByTimeAsync(1000);
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(true);
            expect(settingsReads).toBe(2);
            expect(invoke).toHaveBeenCalledWith('apply_runtime_dns', expect.objectContaining({ generation: 7,
                dns: expect.objectContaining({ nameserver: DEFAULT_DNS_CONFIG.nameserver }) }));
            finishRead({ dns_nameservers: ['192.0.2.9'] });
            await vi.advanceTimersByTimeAsync(0);
            expect(patchConfig).toHaveBeenCalledOnce();
        } finally {
            finishRead?.({});
            try { await vi.advanceTimersByTimeAsync(11_000); await startup; }
            finally { vi.clearAllTimers(); vi.useRealTimers(); vi.mocked(invoke).mockImplementation(defaultDnsInvoke); getSetting.mockReset().mockResolvedValue(false); }
        }
    });

    it.each([false, true])('refreshes a DNS editor read crossing Reset before opening (reopened=%s)', async (reopened) => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle"><button id="dns-config-btn"></button>'
            + '<textarea id="dns-nameservers-input"></textarea><textarea id="dns-fallbacks-input"></textarea>';
        const { invoke } = await import('../api.js');
        const { initDnsRewriteToggle, resetDnsDefaults, DEFAULT_DNS_CONFIG } = await import('./dns-shared.js');
        const { saveSettingsChecked } = await import('./settings-helpers.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockReset().mockResolvedValue(false);
        patchConfig.mockReset().mockResolvedValue(undefined);
        vi.mocked(saveSettingsChecked).mockReset().mockResolvedValue(true);
        let reads = 0;
        let finishOld;
        vi.mocked(invoke).mockReset().mockImplementation(async (command) => {
            if (command === 'get_settings') {
                if (++reads === 1) return new Promise((resolve) => { finishOld = resolve; });
                return {};
            }
            return defaultDnsInvoke(command);
        });
        try {
            await initDnsRewriteToggle();
            document.getElementById('dns-config-btn').click();
            await vi.waitFor(() => expect(finishOld).toBeTypeOf('function'));
            await resetDnsDefaults();
            if (reopened) {
                document.getElementById('dns-config-btn').click();
                await vi.waitFor(() => expect(document.getElementById('dns-nameservers-input').value).toBe(DEFAULT_DNS_CONFIG.nameserver.join('\n')));
            }
            finishOld({ dns_nameservers: ['192.0.2.9'], dns_fallbacks: ['192.0.2.10'] });
            await vi.waitFor(() => expect(document.getElementById('dns-nameservers-input').value).toBe(DEFAULT_DNS_CONFIG.nameserver.join('\n')));
            expect(document.getElementById('dns-fallbacks-input').value).toBe(DEFAULT_DNS_CONFIG.fallback.join('\n'));
        } finally { finishOld?.({}); vi.mocked(invoke).mockImplementation(defaultDnsInvoke); }
    });

    it('clears unknown after readiness reconciles a pending enabled choice', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = document.getElementById('dns-rewrite-toggle');
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        const { invoke } = await import('../api.js');
        vi.mocked(invoke).mockReset().mockImplementation(defaultDnsInvoke);
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => false);
        patchConfig.mockReset().mockResolvedValue(undefined);
        try {
            await initDnsRewriteToggle();
            patchConfig.mockClear().mockRejectedValueOnce(new Error('DNS update outcome is unconfirmed; reload or restart the core, then retry'));
            toggle.checked = true;
            toggle.dispatchEvent(new Event('change'));
            await vi.waitFor(() => expect(toggle.indeterminate).toBe(true));
            expect(toggle.disabled).toBe(true);
            Bus.emit(Events.DNS_RECONCILE, { ready: true });
            await vi.waitFor(() => expect(toggle.disabled).toBe(false));
            expect(toggle.checked).toBe(true);
            expect(toggle.indeterminate).toBe(false);
            expect(patchConfig).toHaveBeenCalledTimes(2);
        } finally {
            getSetting.mockImplementation(async () => false);
            patchConfig.mockReset().mockResolvedValue(undefined);
        }
    });

    it.each([false, true])('drops a reconciliation read superseded by a confirmed reload (rejected=%s)', async (rejected) => {
        vi.resetModules();
        vi.useFakeTimers();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
        patchConfig.mockReset().mockResolvedValue(undefined);
        let finishRead;
        try {
            await initDnsRewriteToggle();
            expect(toggle.checked).toBe(true);
            getConfig.mockImplementationOnce(() => new Promise((resolve, reject) => {
                finishRead = () => rejected ? reject(new Error('old read failed')) : resolve({ dns: { enable: true } });
            }));
            Bus.emit(Events.DNS_RECONCILE, { ready: true });
            await vi.advanceTimersByTimeAsync(0);
            expect(finishRead).toBeTypeOf('function');
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, restoreDns: false });
            patchConfig.mockClear();
            finishRead();
            await vi.advanceTimersByTimeAsync(0);
            expect(toggle.checked).toBe(false);
            await vi.advanceTimersByTimeAsync(20_000);
            expect(patchConfig).not.toHaveBeenCalled();
        } finally {
            finishRead?.();
            vi.clearAllTimers(); vi.useRealTimers();
            getSetting.mockImplementation(async () => false);
        }
    });

    it.each([false, true])('reconciles queued readiness only if no later write enters recovery (failed=%s)', async (failed) => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
        patchConfig.mockReset().mockResolvedValue(undefined);
        let finish;
        patchConfig.mockImplementationOnce(() => new Promise((resolve, reject) => {
            finish = () => failed ? reject(new Error('DNS update outcome is unconfirmed')) : resolve(undefined);
        }));
        const startup = initDnsRewriteToggle();
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            Bus.emit(Events.DNS_RECONCILE, { ready: true });
            finish();
            await startup;
            await vi.waitFor(() => expect(toggle.disabled).toBe(failed));
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect(patchConfig).toHaveBeenCalledTimes(failed ? 1 : 2);
            if (!failed) expect(toggle.checked).toBe(true);
            expect(toggle.indeterminate).toBe(failed);
        } finally {
            finish?.();
            try { await startup; }
            finally { getSetting.mockImplementation(async () => false); }
        }
    });

    it('refreshes a DNS draft opened during Restore Defaults before accepting its save', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">'
            + '<button id="dns-config-btn"></button><textarea id="dns-nameservers-input"></textarea>'
            + '<textarea id="dns-fallbacks-input"></textarea><button id="dns-config-save"></button>';
        const saveButton = document.getElementById('dns-config-save');
        const listeners = vi.spyOn(saveButton, 'addEventListener');
        const { initDnsRewriteToggle, resetDnsDefaults } = await import('./dns-shared.js');
        const { saveSettingsChecked } = await import('./settings-helpers.js');
        const { showNotification } = await import('./notifications.js');
        const { invoke } = await import('../api.js');
        let storedServers = ['192.0.2.1'];
        vi.mocked(invoke).mockImplementation(async (command) => command === 'get_settings'
            ? { dns_nameservers: storedServers } : defaultDnsInvoke(command));
        getConfig.mockReset().mockResolvedValue({ dns: { enable: false } });
        getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? false
            : key === 'dns_nameservers' ? ['192.0.2.1'] : fallback);
        patchConfig.mockReset().mockResolvedValue(undefined);
        await initDnsRewriteToggle();
        let finish;
        patchConfig.mockImplementationOnce(() => new Promise((resolve) => { finish = () => resolve(undefined); }));
        const resetting = resetDnsDefaults();
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            document.getElementById('dns-config-btn').click();
            await vi.waitFor(() => expect(document.getElementById('dns-nameservers-input').value).toBe('192.0.2.1'));
            finish();
            await resetting;
            storedServers = null;
            vi.mocked(saveSettingsChecked).mockClear();
            vi.mocked(showNotification).mockClear();
            const onSave = listeners.mock.calls.find(([type]) => type === 'click')[1];
            await onSave.call(saveButton);
            expect(saveSettingsChecked).not.toHaveBeenCalled();
            expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
            const nameservers = document.getElementById('dns-nameservers-input');
            const { DEFAULT_DNS_CONFIG } = await import('./dns-shared.js');
            expect(nameservers.value).toBe(DEFAULT_DNS_CONFIG.nameserver.join('\n'));
            nameservers.value = '192.0.2.2';
            await onSave.call(saveButton);
            expect(saveSettingsChecked).toHaveBeenCalledWith(expect.objectContaining({ dns_nameservers: ['192.0.2.2'] }));
        } finally {
            finish?.();
            try { await resetting; }
            finally {
                listeners.mockRestore(); getSetting.mockImplementation(async () => false);
                vi.mocked(invoke).mockImplementation(defaultDnsInvoke);
            }
        }
    });

    it('confirms removal of a surviving overlay before showing a saved-off preference', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { invoke } = await import('../api.js');
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockReset().mockResolvedValue(false);
        patchConfig.mockReset().mockResolvedValue(undefined);
        vi.mocked(invoke).mockClear();
        /** @type {() => void} */
        let confirmDisabled = () => {};
        patchConfig.mockImplementationOnce(() => new Promise((resolve) => { confirmDisabled = () => resolve(undefined); }));
        const startup = initDnsRewriteToggle();
        try {
            await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith('apply_runtime_dns', { enabled: false, dns: null, generation: 7 }));
            expect(toggle.disabled).toBe(true);
            expect(toggle.indeterminate).toBe(true);
            confirmDisabled();
            await startup;
            expect(toggle.checked).toBe(false);
            expect(toggle.indeterminate).toBe(false);
            expect(toggle.disabled).toBe(false);
            expect(patchConfig).toHaveBeenCalledOnce();
        } finally { confirmDisabled(); await startup; }
    });

    it.each([false, true])('keeps a saved-off startup unconfirmed until disabling succeeds (unknown=%s)', async (unknown) => {
        vi.resetModules();
        vi.useFakeTimers();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockReset().mockResolvedValue(false);
        patchConfig.mockReset().mockResolvedValue(undefined);
        patchConfig.mockRejectedValueOnce(new Error(unknown
            ? 'DNS update outcome is unconfirmed; reload or restart the core, then retry'
            : 'Core rejected DNS update with HTTP 400'));
        try {
            await initDnsRewriteToggle();
            expect(toggle.indeterminate).toBe(true);
            expect(toggle.disabled).toBe(true);
            expect(patchConfig).toHaveBeenCalledOnce();
            await vi.advanceTimersByTimeAsync(1000);
            if (unknown) {
                expect(toggle.indeterminate).toBe(true);
                expect(toggle.disabled).toBe(true);
                expect(patchConfig).toHaveBeenCalledOnce();
            } else {
                expect(toggle.checked).toBe(false);
                expect(toggle.indeterminate).toBe(false);
                expect(toggle.disabled).toBe(false);
                expect(patchConfig).toHaveBeenCalledTimes(2);
            }
        } finally { patchConfig.mockReset().mockResolvedValue(undefined); vi.useRealTimers(); }
    });

    it.each([false, true])('keeps an unverified startup indeterminate after refused disables and allows retry (checked=%s)', async (checked) => {
        vi.resetModules();
        vi.useFakeTimers();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        toggle.checked = checked;
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockReset().mockResolvedValue(false);
        patchConfig.mockReset().mockRejectedValue(new Error('Core rejected DNS update with HTTP 400'));
        try {
            const { initDnsRewriteToggle } = await import('./dns-shared.js');
            await initDnsRewriteToggle();
            await vi.advanceTimersByTimeAsync(20_000);
            expect(toggle.checked).toBe(checked);
            expect(toggle.indeterminate).toBe(true);
            expect(toggle.disabled).toBe(false);
            patchConfig.mockClear().mockResolvedValue(undefined);
            toggle.checked = false;
            toggle.dispatchEvent(new Event('change'));
            await vi.advanceTimersByTimeAsync(0);
            expect(patchConfig).toHaveBeenCalledOnce();
            expect(toggle.checked).toBe(false);
            expect(toggle.indeterminate).toBe(false);
        } finally { vi.clearAllTimers(); vi.useRealTimers(); patchConfig.mockReset().mockResolvedValue(undefined); }
    });

    it('a failed startup read is retried after a core restart, so the switch is not left disabled', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockRejectedValueOnce(new Error('core not ready'));
        await initDnsRewriteToggle();
        expect(toggle.disabled).toBe(true);

        getConfig.mockResolvedValue({ dns: { enable: true } });
        Bus.emit(Events.CORE_RESTARTED, {});
        await vi.waitFor(() => expect(toggle.disabled).toBe(false));
        expect(toggle.checked).toBe(false);
    });

    it('a restart inside a network change waits for its recovery instead of re-applying DNS onto the bare profile', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        const { appStore } = await import('./state.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
        patchConfig.mockReset().mockResolvedValue(undefined);
        try {
            await initDnsRewriteToggle();
            await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledOnce());
            patchConfig.mockClear();
            // A profile switch: the restart lands while the switch holds the lock.
            appStore.set('isNetworkUpdating', true);
            Bus.emit(Events.CORE_RESTARTED, {});
            await new Promise((resolve) => setTimeout(resolve, 20));
            expect(patchConfig).not.toHaveBeenCalled();
            // Its recovery rebuilds and reloads: the rewrite is restored once, after it.
            /** @type {Promise<unknown>[]} */
            const restoring = [];
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor: (/** @type {Promise<unknown>} */ p) => { restoring.push(p); } });
            await expect(Promise.all(restoring)).resolves.toEqual([true]);
            expect(patchConfig).toHaveBeenCalledOnce();
            appStore.set('isNetworkUpdating', false);
            await new Promise((resolve) => setTimeout(resolve, 20));
            expect(patchConfig).toHaveBeenCalledOnce();
        } finally {
            appStore.set('isNetworkUpdating', false);
            getSetting.mockImplementation(async () => false);
        }
    });

    it('a restart inside a network change still restores DNS when no recovery reload follows', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        const { appStore } = await import('./state.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
        patchConfig.mockReset().mockResolvedValue(undefined);
        try {
            await initDnsRewriteToggle();
            await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledOnce());
            patchConfig.mockClear();
            appStore.set('isNetworkUpdating', true);
            Bus.emit(Events.CORE_RESTARTED, {});
            await new Promise((resolve) => setTimeout(resolve, 20));
            expect(patchConfig).not.toHaveBeenCalled();
            appStore.set('isNetworkUpdating', false);
            await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledOnce());
        } finally {
            appStore.set('isNetworkUpdating', false);
            getSetting.mockImplementation(async () => false);
        }
    });

    it('a failed startup read is retried on its own when no restart comes', async () => {
        vi.resetModules();
        vi.useFakeTimers();
        try {
            document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
            const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
            const { initDnsRewriteToggle } = await import('./dns-shared.js');
            getConfig.mockReset();
            getConfig.mockRejectedValueOnce(new Error('core busy'));
            getConfig.mockRejectedValueOnce(new Error('core busy'));
            getConfig.mockResolvedValue({ dns: { enable: false } });
            await initDnsRewriteToggle();
            expect(toggle.disabled).toBe(true);
            await vi.advanceTimersByTimeAsync(1000);
            expect(toggle.disabled).toBe(true);
            await vi.advanceTimersByTimeAsync(2000);
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(false);
            expect(getConfig).toHaveBeenCalledTimes(3);
        } finally {
            vi.useRealTimers();
        }
    });

    it.each([false, true])('restores saved DNS even when the profile enables DNS (enabled=%s)', async (enabled) => {
        vi.resetModules();
        vi.useFakeTimers();
        try {
            document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
            const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
            const { initDnsRewriteToggle } = await import('./dns-shared.js');
            getConfig.mockReset();
            getConfig.mockResolvedValue({ dns: { enable: enabled } });
            getSetting.mockImplementation(async (key, fallback) => (key === 'dns_rewrite_enabled' ? true : fallback));
            patchConfig.mockClear();
            patchConfig.mockRejectedValueOnce(new Error('core not ready'));
            await initDnsRewriteToggle();
            expect(toggle.checked).toBe(false);
            expect(toggle.disabled).toBe(true);
            await vi.advanceTimersByTimeAsync(1000);
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(true);
            expect(patchConfig).toHaveBeenCalledTimes(2);
            expect(saveSettingChecked).toHaveBeenCalledWith('dns_rewrite_enabled', true, expect.any(Function));
        } finally {
            vi.useRealTimers();
            getSetting.mockImplementation(async () => false);
        }
    });
    it('a startup retry follows an unsaved "off" kept after a failed Restore Defaults save', async () => {
        vi.resetModules();
        vi.useFakeTimers();
        try {
            document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
            const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
            const { initDnsRewriteToggle, rememberUnsavedDnsChoice } = await import('./dns-shared.js');
            const { invoke } = await import('../api.js');
            getConfig.mockReset();
            patchConfig.mockClear();
            saveSettingChecked.mockClear();
            getConfig.mockRejectedValueOnce(new Error('core busy'));
            getConfig.mockResolvedValue({ dns: { enable: false } });
            getSetting.mockImplementation(async (key, fallback) => (key === 'dns_rewrite_enabled' ? true : fallback));
            await initDnsRewriteToggle();
            expect(toggle.disabled).toBe(true);
            // The reset turned the rewrite off but could not save it.
            rememberUnsavedDnsChoice(false);
            await vi.advanceTimersByTimeAsync(1000);
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(false);
            expect(patchConfig).toHaveBeenCalledOnce();
            expect(invoke).toHaveBeenLastCalledWith('apply_runtime_dns', { enabled: false, dns: null, generation: 7 });
            expect(saveSettingChecked).toHaveBeenCalledWith('dns_rewrite_enabled', false, expect.any(Function));
        } finally {
            vi.useRealTimers();
            getSetting.mockImplementation(async () => false);
        }
    });
    it('a startup re-apply that saves the choice forgets the unsaved one', async () => {
        vi.resetModules();
        try {
            document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
            const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
            const { initDnsRewriteToggle, rememberUnsavedDnsChoice, dnsRewriteWanted } = await import('./dns-shared.js');
            getConfig.mockReset();
            getConfig.mockResolvedValue({ dns: { enable: false } });
            getSetting.mockImplementation(async () => false);
            // An earlier test saved the same value: only this test's save counts.
            saveSettingChecked.mockClear();
            rememberUnsavedDnsChoice(true);
            await initDnsRewriteToggle();
            await vi.waitFor(() => expect(toggle.checked).toBe(true));
            expect(saveSettingChecked).toHaveBeenCalledWith('dns_rewrite_enabled', true, expect.any(Function));
            // Later the setting is turned off elsewhere: the saved value counts again.
            expect(await dnsRewriteWanted()).toBe(false);
        } finally {
            getSetting.mockImplementation(async () => false);
        }
    });
    it('when every startup read fails, the switch is enabled once the retries are used up', async () => {
        vi.resetModules();
        vi.useFakeTimers();
        try {
            document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
            const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
            const { initDnsRewriteToggle } = await import('./dns-shared.js');
            getConfig.mockReset();
            getConfig.mockRejectedValue(new Error('core down'));
            await initDnsRewriteToggle();
            expect(toggle.disabled).toBe(true);
            await vi.advanceTimersByTimeAsync(1000 * (1 + 2 + 3 + 4 + 5));
            expect(getConfig).toHaveBeenCalledTimes(6);
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(false);
        } finally {
            vi.useRealTimers();
        }
    });
    it('when the saved choice cannot be read, the switch keeps its known choice', async () => {
        vi.resetModules();
        vi.useFakeTimers();
        try {
            document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle" checked>';
            const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
            const { initDnsRewriteToggle } = await import('./dns-shared.js');
            getConfig.mockReset();
            getConfig.mockResolvedValue({ dns: { enable: true } });
            getSetting.mockImplementation(async () => { throw new Error('settings unreadable'); });
            await initDnsRewriteToggle();
            await vi.advanceTimersByTimeAsync(1000 * (1 + 2 + 3 + 4 + 5));
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(true);
        } finally {
            getSetting.mockImplementation(async () => false);
            vi.useRealTimers();
        }
    });

    it.each([false, true])('server edits follow the saved choice and synchronize a successful overlay (enabled=%s)', async (enabled) => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">'
            + '<textarea id="dns-nameservers-input">https://dns.example/dns-query</textarea>'
            + '<textarea id="dns-fallbacks-input"></textarea><button id="dns-config-save"></button>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const saveButton = /** @type {HTMLButtonElement} */ (document.getElementById('dns-config-save'));
        const listeners = vi.spyOn(saveButton, 'addEventListener');
        const { invoke } = await import('../api.js');
        const { saveSettingsChecked } = await import('./settings-helpers.js');
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => false);
        vi.mocked(invoke).mockImplementation(async (command) => command === 'get_settings' ? {} : defaultDnsInvoke(command));
        try {
            await initDnsRewriteToggle();
            expect(toggle.checked).toBe(false);
            // A stale checkbox neither opts in nor hides a successful retry.
            toggle.checked = !enabled;
            getSetting.mockImplementation(async () => enabled);
            patchConfig.mockClear();
            getSetting.mockClear();
            vi.mocked(saveSettingsChecked).mockClear();
            const onSave = /** @type {() => Promise<void>} */ (/** @type {unknown} */ (listeners.mock.calls.find(([type]) => type === 'click')?.[1]));
            expect(onSave).toBeTypeOf('function');
            await onSave.call(saveButton);
            expect(getSetting).toHaveBeenCalledWith('dns_rewrite_enabled', null);
            expect(saveSettingsChecked).toHaveBeenCalledWith({ dns_nameservers: ['https://dns.example/dns-query'], dns_fallbacks: null });
            expect(patchConfig).toHaveBeenCalledTimes(enabled ? 1 : 0);
            if (enabled) expect(toggle.checked).toBe(true);
        } finally {
            listeners.mockRestore();
            getSetting.mockImplementation(async () => false);
            vi.mocked(invoke).mockImplementation(defaultDnsInvoke);
        }
    });

    it('defers DNS restoration after an uncertain reload until a confirmed reload', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        const { showNotification } = await import('./notifications.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
        try {
            await initDnsRewriteToggle();
            patchConfig.mockClear();
            vi.mocked(showNotification).mockClear();
            /** @type {Promise<unknown>[]} */
            const waits = [];
            const waitFor = (/** @type {Promise<unknown>} */ done) => { waits.push(done); };
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: false, restoreRuntime: true, waitFor });
            await Promise.all(waits);
            expect(patchConfig).not.toHaveBeenCalled();
            expect(showNotification).toHaveBeenCalledWith(expect.any(String), 'warning');
            waits.length = 0;
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor });
            await Promise.all(waits);
            expect(patchConfig).toHaveBeenCalledOnce();
        } finally {
            getSetting.mockImplementation(async () => false);
        }
    });

    it('discards a native-retired DNS reply so the replacement can restore its choice', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
        patchConfig.mockReset().mockResolvedValue(undefined);
        let finish;
        try {
            await initDnsRewriteToggle();
            patchConfig.mockClear();
            patchConfig.mockImplementationOnce(() => new Promise((_resolve, reject) => { finish = reject; }));
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            Bus.emit(Events.CORE_RESTARTED);
            finish(new Error('DNS_UPDATE_RETIRED: The core receiving the DNS update was replaced'));
            await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledTimes(2));
            const toggle = document.getElementById('dns-rewrite-toggle');
            await vi.waitFor(() => expect(toggle.checked).toBe(true));
            expect(toggle.indeterminate).toBe(false);
            expect(toggle.disabled).toBe(false);
        } finally { finish?.(new Error('DNS_UPDATE_RETIRED: cleanup')); getSetting.mockImplementation(async () => false); }
    });

    it.each([false, true])('retains unconfirmed intent and rejects disabled changes (enabled=%s)', async (enabled) => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        const { showNotification } = await import('./notifications.js');
        const { invoke } = await import('../api.js');
        const { saveSettingsChecked } = await import('./settings-helpers.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => !enabled);
        patchConfig.mockReset();
        patchConfig.mockResolvedValue(undefined);
        await initDnsRewriteToggle();
        patchConfig.mockClear();
        vi.mocked(invoke).mockClear();
        saveSettingChecked.mockClear();
        vi.mocked(saveSettingsChecked).mockClear();
        patchConfig.mockRejectedValueOnce(new Error('DNS update outcome is unconfirmed; reload or restart the core, then retry'));
        toggle.checked = enabled;
        toggle.dispatchEvent(new Event('change'));
        await vi.waitFor(() => expect(toggle.indeterminate).toBe(true));
        expect(toggle.disabled).toBe(true);
        expect(showNotification).toHaveBeenCalledWith(expect.stringContaining('reload or restart'), 'warning');
        toggle.dispatchEvent(new Event('change'));
        await Promise.resolve(); await Promise.resolve();
        expect(patchConfig).toHaveBeenCalledOnce();
        /** @type {Promise<unknown>[]} */
        const waits = [];
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor: (done) => waits.push(done) });
        await Promise.all(waits);
        expect(toggle.indeterminate).toBe(false);
        expect(toggle.disabled).toBe(false);
        expect(toggle.checked).toBe(enabled);
        const writes = /** @type {any[]} */ (vi.mocked(invoke).mock.calls.filter(([command]) => command === 'apply_runtime_dns'));
        expect(writes.map(([, args]) => args.enabled)).toEqual(enabled ? [true, true] : [false]);
        // Pending off needs no overlay after reload; pending on needs exactly
        // one new restoration. The disabled synthetic event adds neither.
        expect(patchConfig).toHaveBeenCalledTimes(enabled ? 2 : 1);
        if (!enabled) expect(saveSettingsChecked).toHaveBeenCalledWith({ dns_rewrite_enabled: false }, expect.any(Function));
        getSetting.mockImplementation(async () => false);
    });

    it('discards an old definite refusal after a newer reload is confirmed', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        const { showNotification } = await import('./notifications.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => false);
        patchConfig.mockReset();
        patchConfig.mockResolvedValue(undefined);
        await initDnsRewriteToggle();
        // The startup disable is separate from the user write below.
        patchConfig.mockClear();
        /** @type {(error: Error) => void} */
        let rejectOld = () => {};
        patchConfig.mockImplementationOnce(() => new Promise((_, reject) => { rejectOld = reject; }));
        vi.mocked(showNotification).mockClear();
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledOnce());
        /** @type {Promise<unknown>[]} */
        const waits = [];
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor: (done) => waits.push(done) });
        rejectOld(new Error('Core rejected DNS update with HTTP 400'));
        await Promise.all(waits);
        expect(toggle.indeterminate).toBe(false);
        expect(toggle.disabled).toBe(false);
        expect(toggle.checked).toBe(false);
        expect(showNotification).toHaveBeenCalledExactlyOnceWith(expect.any(String), 'warning');
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledTimes(2));
    });

    it.each([false, true])('keeps a newer confirmed reload when an old DNS reply arrives (native unknown=%s)', async (nativeUnknown) => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle, dnsRewriteWanted } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        const { invoke } = await import('../api.js');
        let nativeGeneration = 7;
        vi.mocked(invoke).mockImplementation(async (command) => command === 'speed_test_ready_generation' ? nativeGeneration : defaultDnsInvoke(command));
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => false);
        patchConfig.mockReset();
        patchConfig.mockResolvedValue(undefined);
        await initDnsRewriteToggle();
        patchConfig.mockClear();
        /** @type {() => void} */
        let finishWrite = () => {};
        patchConfig.mockImplementationOnce(() => new Promise((resolve, reject) => {
            finishWrite = () => nativeUnknown
                ? reject(new Error('DNS update outcome is unconfirmed; reload or restart the core, then retry'))
                : resolve(undefined);
        }));
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledOnce());
        /** @type {Promise<unknown>[]} */
        const waits = [];
        const waitFor = (/** @type {Promise<unknown>} */ done) => { waits.push(done); };
        try {
            nativeGeneration = 8;
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor });
            finishWrite();
            await Promise.all(waits);
            expect(toggle.indeterminate).toBe(false);
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(false);
            expect(await dnsRewriteWanted()).toBe(false);
            expect(patchConfig).toHaveBeenCalledOnce();
            expect(invoke).toHaveBeenCalledWith('apply_runtime_dns', expect.objectContaining({ enabled: true, generation: 7 }));
            // Native generation admission prevents an old request from entering
            // after the reload. A fresh user choice can use the new generation.
            toggle.checked = true;
            toggle.dispatchEvent(new Event('change'));
            await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledTimes(2));
            expect(invoke).toHaveBeenCalledWith('apply_runtime_dns', expect.objectContaining({ enabled: true, generation: 8 }));
        } finally {
            finishWrite();
            await Promise.all(waits);
            vi.mocked(invoke).mockImplementation(defaultDnsInvoke);
        }
    });

    it('cancels a pending saved-off restore even when an uncertain reset suppresses DNS restoration', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        getSetting.mockReset().mockResolvedValue(false);
        patchConfig.mockReset().mockResolvedValue(undefined);
        await initDnsRewriteToggle();
        let release;
        getSetting.mockImplementationOnce(() => new Promise((resolve) => { release = () => resolve(false); }));
        const waits = [];
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor: (done) => waits.push(done) });
        try {
            await vi.waitFor(() => expect(release).toBeTypeOf('function'));
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: false, restoreRuntime: true, restoreDns: false });
            release();
            await Promise.all(waits);
            expect(toggle.indeterminate).toBe(true);
            expect(toggle.disabled).toBe(true);
        } finally { release?.(); await Promise.all(waits); }
    });

    it('closes runtime admission before a server-save continuation resumes after an uncertain reload', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">'
            + '<textarea id="dns-nameservers-input">https://dns.example/dns-query</textarea>'
            + '<textarea id="dns-fallbacks-input"></textarea><button id="dns-config-save"></button>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const saveButton = /** @type {HTMLButtonElement} */ (document.getElementById('dns-config-save'));
        const listeners = vi.spyOn(saveButton, 'addEventListener');
        const { saveSettingsChecked } = await import('./settings-helpers.js');
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => false);
        patchConfig.mockReset();
        patchConfig.mockResolvedValue(undefined);
        await initDnsRewriteToggle();
        patchConfig.mockClear();
        /** @type {() => void} */
        let releaseSave = () => {};
        vi.mocked(saveSettingsChecked).mockClear();
        vi.mocked(saveSettingsChecked).mockImplementationOnce(() => new Promise((resolve) => { releaseSave = () => resolve(true); }));
        getSetting.mockImplementation(async () => true);
        const onSave = /** @type {() => Promise<void>} */ (/** @type {unknown} */ (listeners.mock.calls.find(([type]) => type === 'click')?.[1]));
        const saving = onSave.call(saveButton);
        try {
            await vi.waitFor(() => expect(saveSettingsChecked).toHaveBeenCalledOnce());
            /** @type {Promise<unknown>[]} */
            const waits = [];
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: false, restoreRuntime: true, waitFor: (done) => waits.push(done) });
            expect(toggle.disabled).toBe(true);
            expect(toggle.indeterminate).toBe(true);
            releaseSave();
            await saving;
            await Promise.all(waits);
            expect(patchConfig).not.toHaveBeenCalled();
        } finally {
            releaseSave();
            await saving;
            getSetting.mockImplementation(async () => false);
            listeners.mockRestore();
        }
    });

    it('clears the confirmed overlay indicator when the saved preference cannot be read after reload', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => true);
        patchConfig.mockReset();
        patchConfig.mockResolvedValue(undefined);
        try {
            await initDnsRewriteToggle();
            expect(toggle.checked).toBe(true);
            getSetting.mockRejectedValueOnce(new Error('settings unavailable'));
            const writes = patchConfig.mock.calls.length;
            /** @type {Promise<unknown>[]} */
            const waits = [];
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor: (done) => waits.push(done) });
            expect(toggle.checked).toBe(false);
            await Promise.all(waits);
            expect(toggle.checked).toBe(false);
            expect(toggle.indeterminate).toBe(false);
            expect(patchConfig).toHaveBeenCalledTimes(writes);
        } finally {
            getSetting.mockImplementation(async () => false);
        }
    });

    it('rolls a definite refusal back to the confirmed overlay state rather than the saved on preference', async () => {
        vi.resetModules();
        vi.useFakeTimers();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => false);
        patchConfig.mockReset();
        patchConfig.mockResolvedValue(undefined);
        try {
            await initDnsRewriteToggle();
            getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
            patchConfig.mockRejectedValue(new Error('Core rejected DNS update with HTTP 400'));
            /** @type {Promise<unknown>[]} */
            const waits = [];
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor: (done) => waits.push(done) });
            await vi.advanceTimersByTimeAsync(2500);
            await Promise.all(waits);
            expect(toggle.checked).toBe(false);
            toggle.checked = true;
            toggle.dispatchEvent(new Event('change'));
            await vi.advanceTimersByTimeAsync(0);
            expect(toggle.checked).toBe(false);
            expect(toggle.indeterminate).toBe(false);
        } finally {
            getSetting.mockImplementation(async () => false);
            patchConfig.mockReset();
            patchConfig.mockResolvedValue(undefined);
            vi.useRealTimers();
        }
    });

    it('retains the last applied enable when its queued save is retired and the newer disable fails', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = document.getElementById('dns-rewrite-toggle');
        const { invoke } = await import('../api.js');
        const { initDnsRewriteToggle, dnsRewriteWanted } = await import('./dns-shared.js');
        const { showNotification } = await import('./notifications.js');
        vi.mocked(showNotification).mockClear();
        vi.mocked(invoke).mockReset().mockImplementation(defaultDnsInvoke);
        getConfig.mockReset().mockResolvedValue({ dns: { enable: true } });
        let saved = false;
        getSetting.mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? saved : fallback);
        patchConfig.mockReset().mockResolvedValue(undefined);
        saveSettingChecked.mockReset().mockResolvedValue(true);
        await initDnsRewriteToggle();
        patchConfig.mockClear().mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error('Core rejected DNS update with HTTP 400'));
        let finishSave;
        let dispatched;
        saveSettingChecked.mockImplementationOnce((_key, enabled, shouldSave) => new Promise((resolve) => {
            finishSave = () => {
                dispatched = shouldSave();
                if (dispatched) saved = enabled;
                resolve(true);
            };
        }));
        try {
            toggle.checked = true;
            toggle.dispatchEvent(new Event('change'));
            await vi.waitFor(() => expect(finishSave).toBeTypeOf('function'));
            toggle.checked = false;
            toggle.dispatchEvent(new Event('change'));
            finishSave();
            await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledTimes(2));
            await vi.waitFor(() => expect(toggle.checked).toBe(true));
            expect(dispatched).toBe(false);
            expect(saved).toBe(false);
            expect(toggle.indeterminate).toBe(false);
            expect(await dnsRewriteWanted()).toBe(true);
            expect(vi.mocked(showNotification).mock.calls.some(([, level]) => level === 'warning')).toBe(false);
        } finally {
            finishSave?.();
            vi.mocked(invoke).mockImplementation(defaultDnsInvoke);
            getSetting.mockImplementation(async () => false);
            patchConfig.mockReset().mockResolvedValue(undefined);
            saveSettingChecked.mockReset().mockResolvedValue(true);
        }
    });

    it('keeps a later disable after a reset in both runtime and preferences', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { invoke } = await import('../api.js');
        const { saveSettingsChecked } = await import('./settings-helpers.js');
        const { initDnsRewriteToggle, resetDnsDefaults } = await import('./dns-shared.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => false);
        await initDnsRewriteToggle();
        /** @type {() => void} */
        let finishReset = () => {};
        const held = new Promise((resolve) => { finishReset = () => resolve(undefined); });
        /** @type {string[]} */
        const order = [];
        vi.mocked(invoke).mockImplementation(async (command, args) => {
            if (command === 'speed_test_ready_generation') return 7;
            if (command !== 'apply_runtime_dns') return null;
            order.push(args.enabled ? 'enable' : 'disable');
            if (args.enabled) await held;
            return null;
        });
        vi.mocked(saveSettingsChecked).mockImplementation(async () => { order.push('save-reset'); return true; });
        saveSettingChecked.mockImplementation(async (_key, enabled) => { order.push(`save:${enabled}`); return true; });
        const reset = resetDnsDefaults();
        try {
            await vi.waitFor(() => expect(order).toEqual(['enable']));
            toggle.checked = false;
            toggle.dispatchEvent(new Event('change'));
            finishReset();
            await reset;
            await vi.waitFor(() => expect(order).toEqual(['enable', 'save-reset', 'disable', 'save:false']));
            expect(toggle.checked).toBe(false);
            expect(saveSettingsChecked).toHaveBeenCalledWith({ dns_rewrite_enabled: true, dns_nameservers: null, dns_fallbacks: null });
        } finally {
            finishReset();
            await reset;
            vi.mocked(invoke).mockImplementation(defaultDnsInvoke);
            vi.mocked(saveSettingsChecked).mockImplementation(async () => true);
            saveSettingChecked.mockImplementation(async () => true);
        }
    });

    it.each([true, false])('retains default servers after an unsaved reset when the next choice is %s', async (enabled) => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle"><button id="dns-config-btn"></button>'
            + '<textarea id="dns-nameservers-input"></textarea><textarea id="dns-fallbacks-input"></textarea>';
        const { invoke } = await import('../api.js');
        const { saveSettingsChecked } = await import('./settings-helpers.js');
        const { initDnsRewriteToggle, resetDnsDefaults, DEFAULT_DNS_CONFIG } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        getConfig.mockReset();
        getConfig.mockResolvedValue({ dns: { enable: true } });
        getSetting.mockImplementation(async () => false);
        vi.mocked(invoke).mockClear();
        vi.mocked(invoke).mockImplementation(async (command) => command === 'get_settings'
            ? { dns_nameservers: ['https://old.example/dns-query'], dns_fallbacks: ['9.9.9.9'] } : defaultDnsInvoke(command));
        vi.mocked(saveSettingsChecked).mockClear();
        vi.mocked(saveSettingsChecked).mockRejectedValueOnce(new Error('disk full'));
        try {
            await initDnsRewriteToggle();
            // Count only the reset and its following choice, not startup disable.
            vi.mocked(invoke).mockClear();
            await expect(resetDnsDefaults()).rejects.toThrow('disk full');
            document.getElementById('dns-config-btn')?.click();
            await vi.waitFor(() => expect(/** @type {HTMLTextAreaElement} */ (document.getElementById('dns-nameservers-input')).value).toBe(DEFAULT_DNS_CONFIG.nameserver.join('\n')));
            expect(/** @type {HTMLTextAreaElement} */ (document.getElementById('dns-fallbacks-input')).value).toBe(DEFAULT_DNS_CONFIG.fallback.join('\n'));
            /** @type {Promise<unknown>[]} */
            const waits = [];
            if (enabled) {
                Bus.emit(Events.CONFIG_UPDATED, { reloaded: true, waitFor: (done) => waits.push(done) });
                await Promise.all(waits);
            } else {
                const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
                toggle.checked = false;
                toggle.dispatchEvent(new Event('change'));
                await vi.waitFor(() => expect(saveSettingsChecked).toHaveBeenCalledTimes(2));
            }
            const writes = /** @type {any[]} */ (vi.mocked(invoke).mock.calls.filter(([command]) => command === 'apply_runtime_dns'));
            expect(writes).toHaveLength(2);
            expect(writes[1][1].enabled).toBe(enabled);
            if (enabled) {
                expect(writes[1][1].dns.nameserver).toEqual(DEFAULT_DNS_CONFIG.nameserver);
                expect(writes[1][1].dns.fallback).toEqual(DEFAULT_DNS_CONFIG.fallback);
                expect(saveSettingsChecked).toHaveBeenLastCalledWith({ dns_rewrite_enabled: true, dns_nameservers: null, dns_fallbacks: null }, expect.any(Function));
            } else {
                expect(saveSettingsChecked).toHaveBeenLastCalledWith({ dns_rewrite_enabled: false, dns_nameservers: null, dns_fallbacks: null }, expect.any(Function));
            }
        } finally {
            vi.mocked(invoke).mockImplementation(defaultDnsInvoke);
            vi.mocked(saveSettingsChecked).mockImplementation(async () => true);
        }
    });

    it('the DNS config button works while the startup read is still waiting on the core', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">'
            + '<button id="dns-config-btn"></button>'
            + '<div id="dns-config-modal" class="hidden"><div class="glass-card">'
            + '<textarea id="dns-nameservers-input"></textarea><textarea id="dns-fallbacks-input"></textarea>'
            + '<button id="dns-config-cancel"></button><button id="dns-config-save"></button></div></div>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        getConfig.mockReset();
        getConfig.mockImplementation(() => new Promise(() => {}));
        void initDnsRewriteToggle();
        await vi.waitFor(() => expect(getConfig).toHaveBeenCalled());
        expect(toggle.disabled).toBe(true);
        document.getElementById('dns-config-btn')?.click();
        const modal = /** @type {HTMLElement} */ (document.getElementById('dns-config-modal'));
        await vi.waitFor(() => expect(modal.classList.contains('hidden')).toBe(false));
        expect(toggle.disabled).toBe(true);
        getConfig.mockReset();
    });

    it('still restores DNS when CORE_RESTARTED arrives while startup sync awaits getConfig', async () => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('dns-rewrite-toggle'));
        const { invoke } = await import('../api.js');
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        const { Bus, Events } = await import('./events.js');
        vi.mocked(invoke).mockReset().mockImplementation(defaultDnsInvoke);
        patchConfig.mockReset().mockResolvedValue(undefined);
        getSetting.mockReset().mockImplementation(async (key, fallback) => key === 'dns_rewrite_enabled' ? true : fallback);
        let resolveFirstConfig;
        getConfig.mockReset().mockImplementationOnce(() => new Promise((resolve) => { resolveFirstConfig = resolve; }))
            .mockResolvedValue({ dns: { enable: true } });
        const startup = initDnsRewriteToggle();
        try {
            await vi.waitFor(() => expect(getConfig).toHaveBeenCalledTimes(1));
            Bus.emit(Events.CORE_RESTARTED);
            resolveFirstConfig({ dns: { enable: true } });
            await startup;
            await vi.waitFor(() => expect(patchConfig).toHaveBeenCalledTimes(1));
            expect(toggle.disabled).toBe(false);
            expect(toggle.checked).toBe(true);
        } finally {
            resolveFirstConfig?.({ dns: { enable: true } });
            await startup;
            getSetting.mockReset().mockResolvedValue(false);
        }
    });
});

describe('DNS ownership across kernel changes', () => {
    it.each([null, 'ClashSingBox'])('leaves the extension untouched and follows the verified overlay after rollback (%s)', async control => {
        vi.resetModules();
        document.body.innerHTML = '<input type="checkbox" id="dns-rewrite-toggle">';
        const toggle = document.getElementById('dns-rewrite-toggle');
        const { appStore } = await import('./state.js');
        const { Bus, Events } = await import('./events.js');
        const { initDnsRewriteToggle } = await import('./dns-shared.js');
        appStore.set('kernelControl', control);
        getConfig.mockClear();
        patchConfig.mockClear();
        getSetting.mockClear();
        await initDnsRewriteToggle();
        Bus.emit(Events.CORE_RESTARTED, { prepared: true });
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        expect(toggle.disabled).toBe(true);
        expect(toggle.indeterminate).toBe(true);
        appStore.set('kernelControl', 'ClashMihomo');
        for (const dnsOverlay of [true, false]) {
            Bus.emit(Events.CORE_RESTARTED, { prepared: true, dnsOverlay });
            expect(toggle.disabled).toBe(false);
            expect(toggle.indeterminate).toBe(false);
            expect(toggle.checked).toBe(dnsOverlay);
        }
        await new Promise(resolve => setTimeout(resolve, 0));
        expect(getConfig).not.toHaveBeenCalled();
        expect(getSetting).not.toHaveBeenCalled();
        expect(patchConfig).not.toHaveBeenCalled();
    });
});
