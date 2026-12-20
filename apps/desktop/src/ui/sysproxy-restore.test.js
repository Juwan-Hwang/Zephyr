// @ts-nocheck
import { describe, it, expect, vi, beforeEach } from 'vitest';

const api = { getConfig: vi.fn(), invoke: vi.fn(async () => false) };
const store = { set: vi.fn(), get: vi.fn() };

vi.mock('../api.js', () => api);
vi.mock('./state.js', () => ({ appStore: store }));
vi.mock('./tray.js', () => ({ updateTrayStatus: vi.fn() }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('../i18n.js', () => ({ translations: {}, currentLang: 'en', t: (k) => k }));
vi.mock('../utils/logger.js', () => ({
    sysproxyLogger: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() },
}));
vi.mock('@zephyr/shared', () => ({
    COMMANDS: {
        RESTORE_SYS_PROXY: 'restore_sys_proxy',
        GET_SYS_PROXY: 'get_sys_proxy',
        ENABLE_SYSPROXY: 'enable_sysproxy',
        DISABLE_SYSPROXY: 'disable_sysproxy',
        HAS_SYSPROXY_OWNERSHIP: 'has_sysproxy_ownership',
        IS_SYSPROXY_OWNED_ACTIVE: 'is_sysproxy_owned_active',
    },
}));
const bypass = {
    currentBypassString: vi.fn(async () => 'localhost,10.0.0.0/8'),
    strictBypassString: vi.fn(async () => 'localhost,10.0.0.0/8'),
};
vi.mock('./sysproxy-bypass.js', () => bypass);

const { restoreSysProxy, setSysProxyEnabled, reapplySysProxyBypass, followCoreHttpListener } = await import('./sysproxy.js');

const restoreCalls = () => api.invoke.mock.calls.filter(([cmd]) => cmd === 'restore_sys_proxy');

describe('restoreSysProxy', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        api.invoke.mockImplementation(async () => false);
    });

    it('restores toward the port the running core listens on', async () => {
        api.getConfig.mockResolvedValue({ 'mixed-port': 7897 });
        await restoreSysProxy();
        expect(restoreCalls()).toEqual([['restore_sys_proxy', { server: '127.0.0.1:7897', bypass: 'localhost,10.0.0.0/8' }]]);
        expect(store.set).toHaveBeenCalledWith('isSysProxyEnabled', true);
    });

    it('falls back to the legacy http port', async () => {
        api.getConfig.mockResolvedValue({ port: 8080 });
        await restoreSysProxy();
        expect(restoreCalls()).toEqual([['restore_sys_proxy', { server: '127.0.0.1:8080', bypass: 'localhost,10.0.0.0/8' }]]);
    });

    it('leaves the proxy off when the core has no http listener', async () => {
        api.getConfig.mockResolvedValue({ 'socks-port': 7891 });
        await restoreSysProxy();
        expect(restoreCalls()).toEqual([]);
        expect(store.set).not.toHaveBeenCalledWith('isSysProxyEnabled', true);
    });
});

const enableCalls = () => api.invoke.mock.calls.filter(([cmd]) => cmd === 'enable_sysproxy');

describe('system proxy bypass list', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        api.invoke.mockImplementation(async () => false);
        api.getConfig.mockResolvedValue({ 'mixed-port': 7890 });
        bypass.currentBypassString.mockResolvedValue('localhost,10.0.0.0/8');
        bypass.strictBypassString.mockResolvedValue('localhost,10.0.0.0/8');
    });

    it('enabling passes the saved bypass list', async () => {
        await setSysProxyEnabled(true);
        expect(enableCalls()).toEqual([['enable_sysproxy', { server: '127.0.0.1:7890', bypass: 'localhost,10.0.0.0/8' }]]);
    });

    it('passes null when the settings cannot be read (backend default)', async () => {
        bypass.currentBypassString.mockResolvedValue(null);
        await setSysProxyEnabled(true);
        expect(enableCalls()).toEqual([['enable_sysproxy', { server: '127.0.0.1:7890', bypass: null }]]);
    });

    it('re-applies a proxy Zephyr has on', async () => {
        api.invoke.mockImplementation(async (cmd) => cmd === 'is_sysproxy_owned_active');
        await expect(reapplySysProxyBypass()).resolves.toBe(true);
        expect(enableCalls()).toEqual([['enable_sysproxy', { server: '127.0.0.1:7890', bypass: 'localhost,10.0.0.0/8' }]]);
    });

    it('rejects re-apply when bypass settings cannot be read instead of falling back to defaults', async () => {
        api.invoke.mockImplementation(async (cmd) => cmd === 'is_sysproxy_owned_active');
        bypass.strictBypassString.mockRejectedValueOnce(new Error('settings unreadable'));
        await expect(reapplySysProxyBypass()).rejects.toThrow('settings unreadable');
        expect(enableCalls()).toEqual([]);
    });

    it('quietly leaves a proxy the tray turned off during the re-apply, even when the bypass list cannot be read', async () => {
        let owned = true;
        api.invoke.mockImplementation(async (cmd) => cmd === 'is_sysproxy_owned_active' && owned);
        bypass.strictBypassString.mockImplementationOnce(async () => {
            // The tray's System Proxy action runs in the backend meanwhile.
            owned = false;
            throw new Error('settings unreadable');
        });
        await expect(reapplySysProxyBypass()).resolves.toBe(false);
        expect(enableCalls()).toEqual([]);
    });

    it('quietly leaves a proxy the tray turned off during the re-apply when the core has no HTTP listener', async () => {
        let owned = true;
        api.invoke.mockImplementation(async (cmd) => cmd === 'is_sysproxy_owned_active' && owned);
        api.getConfig.mockImplementationOnce(async () => {
            // The tray's System Proxy action runs in the backend meanwhile.
            owned = false;
            return { 'socks-port': 7891 };
        });
        await expect(reapplySysProxyBypass()).resolves.toBe(false);
        expect(enableCalls()).toEqual([]);
    });

    it('leaves a proxy that is off alone', async () => {
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'is_sysproxy_owned_active' || cmd === 'get_sys_proxy') return false;
            return cmd === 'has_sysproxy_ownership';
        });
        await expect(reapplySysProxyBypass()).resolves.toBe(false);
        expect(api.invoke).toHaveBeenCalledWith('is_sysproxy_owned_active');
        expect(enableCalls()).toEqual([]);
    });

    it("leaves the system proxy alone when backend ownership check rejects another program's proxy", async () => {
        api.invoke.mockImplementation(async (cmd) => {
            if (cmd === 'is_sysproxy_owned_active') return false;
            return cmd === 'get_sys_proxy' || cmd === 'has_sysproxy_ownership';
        });
        await expect(reapplySysProxyBypass()).resolves.toBe(false);
        expect(api.invoke).toHaveBeenCalledWith('is_sysproxy_owned_active');
        expect(enableCalls()).toEqual([]);
    });
});

describe('followCoreHttpListener', () => {
    const enableCalls = () => api.invoke.mock.calls.filter(([cmd]) => cmd === 'enable_sysproxy');
    const disableCalls = () => api.invoke.mock.calls.filter(([cmd]) => cmd === 'disable_sysproxy');

    beforeEach(() => {
        vi.clearAllMocks();
        api.invoke.mockImplementation(async (cmd) => cmd === 'is_sysproxy_owned_active');
    });

    it('points its own proxy at the listener the core moved to', async () => {
        api.getConfig.mockResolvedValue({ 'mixed-port': 7891 });
        await expect(followCoreHttpListener()).resolves.toBe('followed');
        expect(enableCalls()).toEqual([['enable_sysproxy', { server: '127.0.0.1:7891', bypass: 'localhost,10.0.0.0/8' }]]);
        expect(disableCalls()).toEqual([]);
    });

    it('turns its own proxy off when the core has no HTTP listener left', async () => {
        api.getConfig.mockResolvedValue({ 'socks-port': 7891 });
        await expect(followCoreHttpListener()).resolves.toBe('disabled');
        expect(disableCalls()).toHaveLength(1);
        expect(enableCalls()).toEqual([]);
        expect(store.set).toHaveBeenCalledWith('isSysProxyEnabled', false);
    });

    it('reads the listener once, so one going away between reads cannot make the change throw', async () => {
        api.getConfig.mockReset().mockResolvedValueOnce({ 'mixed-port': 7891 }).mockResolvedValue({ 'socks-port': 7891 });
        await expect(followCoreHttpListener()).resolves.toBe('followed');
        expect(api.getConfig).toHaveBeenCalledTimes(1);
        expect(enableCalls()).toEqual([['enable_sysproxy', { server: '127.0.0.1:7891', bypass: 'localhost,10.0.0.0/8' }]]);
    });

    it('turns its own proxy off without a listener even when the bypass list cannot be read', async () => {
        bypass.strictBypassString.mockRejectedValueOnce(new Error('settings unreadable'));
        api.getConfig.mockResolvedValue({ 'socks-port': 7891 });
        await expect(followCoreHttpListener()).resolves.toBe('disabled');
        expect(disableCalls()).toHaveLength(1);
        expect(enableCalls()).toEqual([]);
    });

    it('does not enable with an unreadable bypass list', async () => {
        bypass.strictBypassString.mockRejectedValueOnce(new Error('settings unreadable'));
        api.getConfig.mockResolvedValue({ 'mixed-port': 7891 });
        await expect(followCoreHttpListener()).rejects.toThrow('settings unreadable');
        expect(enableCalls()).toEqual([]);
        expect(disableCalls()).toEqual([]);
    });

    it('keeps a proxy the tray turned off while the follow waited off', async () => {
        let owned = true;
        api.invoke.mockImplementation(async (cmd) => cmd === 'is_sysproxy_owned_active' && owned);
        api.getConfig.mockImplementation(async () => {
            // The tray's System Proxy action runs in the backend meanwhile.
            owned = false;
            return { 'mixed-port': 7891 };
        });
        await expect(followCoreHttpListener()).resolves.toBe('unchanged');
        expect(enableCalls()).toEqual([]);

        owned = true;
        api.getConfig.mockImplementation(async () => {
            owned = false;
            return { 'socks-port': 7891 };
        });
        await expect(followCoreHttpListener()).resolves.toBe('unchanged');
        expect(disableCalls()).toEqual([]);
    });

    it('leaves a proxy the tray turned off alone even when the bypass list cannot be read', async () => {
        let owned = true;
        api.invoke.mockImplementation(async (cmd) => cmd === 'is_sysproxy_owned_active' && owned);
        bypass.strictBypassString.mockRejectedValueOnce(new Error('settings unreadable'));
        api.getConfig.mockImplementation(async () => {
            owned = false;
            return { 'mixed-port': 7891 };
        });
        await expect(followCoreHttpListener()).resolves.toBe('unchanged');
        expect(enableCalls()).toEqual([]);
        expect(disableCalls()).toEqual([]);
    });

    it("leaves another program's proxy alone", async () => {
        api.invoke.mockImplementation(async () => false);
        api.getConfig.mockResolvedValue({ 'socks-port': 7891 });
        await expect(followCoreHttpListener()).resolves.toBe('unchanged');
        expect(disableCalls()).toEqual([]);
        expect(enableCalls()).toEqual([]);
    });
});
