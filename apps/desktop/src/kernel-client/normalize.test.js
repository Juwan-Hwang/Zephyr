import { afterEach, describe, expect, it, vi } from 'vitest';
import contract from '../../../../crates/kernel/tests/control/mihomo/desktop.json';
import preflightArgs from './preflight.test.json';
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

    it('keeps Windows service connection and lifecycle out of inventory and accepts no paths', async () => {
        const invoke = vi.fn().mockResolvedValueOnce([]).mockResolvedValueOnce({ state: 'not_installed' })
            .mockResolvedValueOnce({ state: 'ready' }).mockResolvedValueOnce(true);
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const bridge = await import('../kernel-client.js');
        await bridge.listKernels();
        expect(invoke).toHaveBeenCalledTimes(1);
        expect(await bridge.connectTunService()).toEqual({ state: 'not_installed' });
        expect(await bridge.installTunService()).toEqual({ state: 'ready' });
        expect(await bridge.uninstallTunService()).toBe(true);
        expect(invoke.mock.calls.slice(1)).toEqual([
            ['get_tun_service_status', undefined],
            ['install_tun_service', undefined],
            ['uninstall_tun_service', undefined],
        ]);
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
        expect(await bridge.cancelKernelPreflight(planId)).toBe(true);
        expect(invoke.mock.calls).toEqual([
            ['preview_native_kernel', undefined],
            ['preflight_native_kernel', { operationId: 'op' }],
            ['cancel_kernel_preflight', { id: 'plan' }],
        ]);
    });

    it.each([
        ['activateNativeKernel', 'activate_native_kernel'],
        ['switchKernel', 'switch_kernel'],
    ])('%s requires a plan and preserves the actual rollback generation', async (method, command) => {
        const run = { session: 'local', instance: 42, apply: 0 };
        const restored = { status: 'rolled_back', run };
        const failed = { status: 'recovery_failed' };
        const invoke = vi.fn().mockResolvedValueOnce(restored).mockRejectedValueOnce('unavailable')
            .mockRejectedValueOnce(failed).mockRejectedValueOnce('stopped');
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const activate = (await import('../kernel-client.js'))[method];
        await expect(activate({ path: 'not-a-ticket' })).rejects.toThrow();
        expect(invoke).not.toHaveBeenCalled();
        expect(await activate('ticket', { args: ['ignored'] })).toBe(restored);
        expect(invoke.mock.calls).toEqual([[command, { planId: 'ticket' }], ['get_kernel_session', undefined]]);
        await expect(activate('later')).rejects.toBe(failed);
        expect(invoke).toHaveBeenLastCalledWith('get_kernel_session', undefined);
    });

    it('offers a local repair without sending a second command or echoing file details', async () => {
        const invoke = vi.fn().mockRejectedValue({ status: 'blocked', reason: {
            state: 'rebuild_profile', path: 'private.yaml',
        } });
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke });
        vi.resetModules();
        const { activateNativeKernel } = await import('../kernel-client.js');
        const i18n = await import('../i18n.js');
        const failure = await activateNativeKernel('ticket').catch(error => error);
        expect(failure.message).toBe(i18n.t('kernelReapplyProfile'));
        expect(failure.reason).toEqual({ state: 'rebuild_profile' });
        expect(JSON.stringify(failure)).not.toContain('private.yaml');
        expect(invoke).toHaveBeenCalledTimes(1);
        for (const locale of locales) expect(translations[locale].kernelReapplyProfile).toBeTruthy();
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
        const run = { session: 'local', instance: 2, apply: 1 };
        const invoke = vi.fn(async command => {
            if (command === 'start_core') return { run };
            if (command === 'get_kernel_info') return { kind: 'mihomo' };
            return {
                info: { kind: 'mihomo', native: false, runtimeUnconfirmed: false, run,
                    caps: { kind: 'mihomo', control: 'ClashMihomo' }, evidence: { level: 'applied' } },
                facts: {}, activeConfig: 'test.yaml', controller: { port: 12345, secret: 'private-token' },
            };
        });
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
        expect(JSON.parse(saved)).not.toHaveProperty('kernelControl');
        expect(JSON.parse(saved)).not.toHaveProperty('kernelInfo');
        expect(saved).not.toContain('private-token');
        expect(await bridge.getKernelInfo()).toEqual({ kind: 'mihomo' });
        expect(invoke).toHaveBeenCalledTimes(3);
    });
});

describe('managed kernel preflight', () => {
    const run = { session: 'local', instance: 5, apply: 0 };
    it('does not request a switch without the displayed generation', async () => {
        const { invoke } = await setup();
        const { preflightKernelSwitch } = await import('../kernel-client.js');
        await expect(preflightKernelSwitch('sing-box', { ...run, apply: -1 })).rejects.toThrow('Stale');
        expect(invoke).not.toHaveBeenCalled();
    });

    async function setup(method = 'preflightKernel') {
        const pending = Promise.withResolvers();
        const invoke = vi.fn().mockReturnValueOnce(pending.promise).mockResolvedValue(true);
        const transformCallback = vi.fn(() => 17);
        const unregisterCallback = vi.fn();
        vi.stubGlobal('__TAURI_INTERNALS__', { invoke, transformCallback, unregisterCallback });
        vi.resetModules();
        const preflight = (await import('../kernel-client.js'))[method];
        const controller = new AbortController();
        const check = () => method === 'preflightKernelSwitch' ? preflight('sing-box', run, controller.signal) : preflight('sing-box', controller.signal);
        const send = frame => transformCallback.mock.calls[0][0](frame);
        return { pending, invoke, unregisterCallback, controller, check, send, transformCallback };
    }

    it('sends only the check intent and releases its channel and signal on completion', async () => {
        const { pending, invoke, unregisterCallback, controller, check, send } = await setup();
        const result = check();
        const ready = { planId: 'plan' };
        pending.resolve(ready);
        expect(await result).toBe(ready);
        controller.abort();
        send({ index: 0, message: 'late' });
        expect(invoke.mock.calls).toEqual([['preflight_kernel', preflightArgs]]);
        expect(unregisterCallback.mock.calls).toEqual([[17]]);
    });

    it('prepares a switch independently and only submits the returned id on request', async () => {
        const { pending, check, invoke, unregisterCallback } = await setup('preflightKernelSwitch');
        const preview = check();
        pending.resolve({ planId: 'opaque' });
        const { planId } = await preview;
        expect(invoke.mock.calls).toEqual([['preflight_kernel', {
            ...preflightArgs, intent: { action: 'switch', kind: 'sing-box', run },
        }]]);
        expect(unregisterCallback.mock.calls).toEqual([[17]]);
        const live = { status: 'observing', run: { session: 'local', instance: 6, apply: 0 } };
        invoke.mockResolvedValueOnce(live);
        const { switchKernel } = await import('../kernel-client.js');
        expect(await switchKernel(planId, { acceptedStale: true })).toBe(live);
        expect(invoke.mock.calls.slice(1)).toEqual([
            ['switch_kernel', { planId: 'opaque' }],
            ['get_kernel_session', undefined],
        ]);
    });

    it('discards a cancelled switch without activating it', async () => {
        const { pending, check, invoke, controller, send } = await setup('preflightKernelSwitch');
        const preview = check();
        send({ index: 0, message: 'switch-ticket' });
        controller.abort();
        pending.reject({ state: 'cancelled' });
        await expect(preview).rejects.toMatchObject({ name: 'AbortError' });
        expect(invoke.mock.calls.slice(1)).toEqual([['cancel_kernel_preflight', { id: 'switch-ticket' }]]);
    });

    it('explains a missing switch source without echoing private details or forcing a reload', async () => {
        const { pending, check, invoke } = await setup('preflightKernelSwitch');
        const preview = check();
        pending.reject({ state: 'rebuild_profile', path: 'private.yaml' });
        const failure = await preview.catch(error => error);
        expect(failure.message).toBe((await import('../i18n.js')).t('kernelReapplyProfile'));
        expect(JSON.stringify(failure)).not.toContain('private.yaml');
        expect(invoke).toHaveBeenCalledTimes(1);
    });

    it('never starts an already aborted check', async () => {
        const { check, invoke, controller, transformCallback } = await setup();
        controller.abort();
        await expect(check()).rejects.toMatchObject({ name: 'AbortError' });
        expect(invoke).not.toHaveBeenCalled();
        expect(transformCallback).not.toHaveBeenCalled();
    });

    it.each(['before', 'after'])('discards one operation on abort %s its ticket', async when => {
        const { pending, invoke, unregisterCallback, controller, check, send } = await setup();
        const result = check();
        if (when === 'before') controller.abort();
        send({ index: 1, end: true });
        send({ index: 1, message: 'other' });
        send({ index: 0, message: 'ticket' });
        send({ index: 0, message: 'duplicate' });
        if (when === 'after') controller.abort();
        expect(invoke.mock.calls.slice(1)).toEqual([['cancel_kernel_preflight', { id: 'ticket' }]]);
        pending.reject({ state: 'cancelled' });
        await expect(result).rejects.toMatchObject({ name: 'AbortError' });
        expect(unregisterCallback.mock.calls).toEqual([[17]]);
    });

    it.each(['missing', 'failed'])('discards a late plan when ticket cancellation is %s', async when => {
        const { pending, invoke, unregisterCallback, controller, check, send } = await setup();
        const result = check();
        if (when === 'failed') {
            invoke.mockRejectedValueOnce(new Error('unavailable'));
            send({ index: 0, message: 'ticket' });
        }
        controller.abort();
        pending.resolve({ planId: 'late' });
        await expect(result).rejects.toMatchObject({ name: 'AbortError' });
        expect(invoke).toHaveBeenLastCalledWith('cancel_kernel_preflight', { id: 'late' });
        expect(unregisterCallback.mock.calls).toEqual([[17]]);
    });

    it('preserves a backend refusal and releases the channel without a ticket', async () => {
        const { pending, unregisterCallback, check } = await setup();
        const result = check();
        pending.reject('protection');
        await expect(result).rejects.toBe('protection');
        expect(unregisterCallback.mock.calls).toEqual([[17]]);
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
