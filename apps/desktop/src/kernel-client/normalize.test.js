import { afterEach, describe, expect, it, vi } from 'vitest';
import contract from '../../../../crates/kernel/tests/control/mihomo/desktop.json';
import labels from './translations.test.json';
import { normalize } from './normalize.js';
import * as client from '../kernel-client.js';
import * as api from '../api.js';
import * as traffic from '../websocket.js';
import { locales } from '../locale.js';
import { appStore } from '../ui/state.js';
import { t, translations, setLanguage, currentLang } from '../i18n.js';

afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
});

describe('direct Clash controller', () => {
    it('agrees with Rust and retains each original object', () => {
        expect(client.transport).toBe('direct-clash');
        const { configs, proxies, providers, dialect, expected } = contract;
        for (const data of [configs, proxies, providers]) expect(normalize(data, dialect)).toBe(data);
        expect(configs.mode).toBe(expected.mode);
        expect(configs.tun.enable).toBe(expected.tun);
        expect(proxies.proxies.GLOBAL.now).toBe(expected.selected);
        expect(() => normalize({}, 'unknown')).toThrow();
    });

    it('only requests discovery explicitly and cannot supply a release URL', async () => {
        const invoke = vi.fn().mockResolvedValueOnce([]).mockResolvedValueOnce({ tag: 'v1.15.0' });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const bridge = await import('../kernel-client.js');
        await bridge.listKernels();
        expect(invoke).toHaveBeenCalledTimes(1);
        expect(await bridge.checkKernelUpdate('sing-box')).toEqual({ tag: 'v1.15.0' });
        expect(invoke).toHaveBeenLastCalledWith('check_kernel_update', { kind: 'sing-box' });
    });

    it('identifies installations by family and cancels only the issued ticket', async () => {
        const invoke = vi.fn().mockResolvedValueOnce([]).mockResolvedValueOnce('ticket').mockResolvedValueOnce(true);
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const bridge = await import('../kernel-client.js');
        expect(await bridge.listKernels()).toEqual([]);
        const ticket = await bridge.installKernel('sing-box');
        expect(await bridge.cancelKernelInstall('sing-box', ticket)).toBe(true);
        expect(invoke.mock.calls).toEqual([
            ['list_kernels', undefined],
            ['install_kernel', { kind: 'sing-box' }],
            ['cancel_kernel_install', { kind: 'sing-box', ticket: 'ticket' }],
        ]);
    });

    it('keeps pin, discovered release and interrupted cleanup targets separate', async () => {
        const invoke = vi.fn().mockResolvedValue(undefined);
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const bridge = await import('../kernel-client.js');
        const kind = 'sing-box';
        const latestTag = 'v1.14.11';
        const archiveSha256 = 'f'.repeat(64);
        await bridge.installKernel(kind, latestTag);
        await bridge.uninstallKernel(kind, latestTag);
        await bridge.uninstallKernel(kind);
        await bridge.uninstallKernel(kind, latestTag, { archiveSha256, cleanupOnly: true });
        expect(invoke.mock.calls).toEqual([
            ['install_kernel', { kind, latestTag }],
            ['uninstall_kernel', { kind, latestTag }],
            ['uninstall_kernel', { kind }],
            ['uninstall_kernel', { kind, latestTag, archiveSha256, cleanupOnly: true }],
        ]);
    });

    it('opens the native picker without a path and checks only on explicit request', async () => {
        const invoke = vi.fn().mockResolvedValueOnce({ operationId: 'op' })
            .mockResolvedValueOnce({ planId: 'plan' }).mockResolvedValueOnce(true);
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const bridge = await import('../kernel-client.js');
        const { operationId } = await bridge.previewNativeKernel({ path: 'private.json' });
        expect(invoke.mock.calls).toEqual([['preview_native_kernel', undefined]]);
        const { planId } = await bridge.preflightNativeKernel(operationId);
        expect(await bridge.cancelNativePreflight(planId)).toBe(true);
        expect(invoke.mock.calls).toEqual([
            ['preview_native_kernel', undefined],
            ['preflight_native_kernel', { operationId: 'op' }],
            ['cancel_native_preflight', { id: 'plan' }],
        ]);
    });

    it('keeps both streams unwrapped and touches no frame fields', () => {
        expect(client.getConnections).toBe(api.getConnections);
        expect(client.connectTraffic).toBe(traffic.connectTraffic);
        const trap = () => { throw new Error('unexpected traversal'); };
        const frame = new Proxy({}, { get: trap, ownKeys: trap });
        for (let i = 0; i < 10_000; i++) {
            if (normalize(frame, contract.dialect) !== frame) throw new Error('copied frame');
        }
    });

    it('publishes only the family on restart and never persists controller state', async () => {
        vi.useFakeTimers();
        const invoke = vi.fn(async command => command === 'get_kernel_info'
            ? { kind: 'mihomo' }
            : { port: 12345, secret: 'private-token', kernel: 'mihomo' });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const bridge = await import('../kernel-client.js');
        const { appStore: store } = await import('../ui/state.js');
        store.set('kernel', 'unknown');
        await bridge.restartCore('test.yaml');
        expect(store.get('kernel')).toBe('mihomo');
        expect(JSON.stringify(store.get())).not.toContain('private-token');
        await vi.advanceTimersByTimeAsync(150);
        const saved = localStorage.getItem('zephyr.app');
        expect(JSON.parse(saved)).not.toHaveProperty('kernel');
        expect(saved).not.toContain('private-token');
        expect(await bridge.getKernelInfo()).toEqual({ kind: 'mihomo' });
        expect(invoke).toHaveBeenCalledTimes(2);
    });
});

describe('kernel labels', () => {
    it('matches the previous page text through dictionary and t() lookups in every locale', () => {
        const before = currentLang;
        try {
            expect(Object.keys(translations).sort()).toEqual([...locales].sort());
            expect(Object.keys(labels).sort()).toEqual([...locales].sort());
            for (const [lang, entries] of Object.entries(labels)) {
                setLanguage(lang);
                for (const [key, original] of Object.entries(entries)) {
                    expect(translations[lang][key]).toBe(original);
                    expect(t(key)).toBe(original);
                    expect(t(key, {})).toBe(original);
                }
            }
            appStore.set('kernel', 'sing-box');
            setLanguage('en');
            expect(t('core')).toBe('sing-box Core');
            expect(translations.en.failedToConnect).toContain('sing-box');
        } finally {
            appStore.set('kernel', 'mihomo');
            setLanguage(before);
        }
    });
});
