import { afterEach, expect, it, vi } from 'vitest';
import { setLanguage, translations, currentLang } from '../../i18n.js';
import { locales } from '../../locale.js';
import { appStore } from '../state.js';
import { initKernelStatus, kernelStatus } from './status.js';

vi.mock('../../kernel-client.js', () => ({ releaseDisconnectRequirement: vi.fn(), restoreDisconnectProtection: vi.fn(), refreshKernelSession: vi.fn() }));

const live = {
    families: [{ kind: 'mihomo', displayName: 'Mihomo' }, { kind: 'sing-box', displayName: 'sing-box' }],
    kind: 'sing-box', run: { session: 'local', instance: 1, apply: 0 },
    default: { kind: 'mihomo' }, profileOverride: 'sing-box', profileOverrideKnown: true,
    native: false, runtimeUnconfirmed: false, evidence: { level: 'managed_ready' },
};
const initial = currentLang;
afterEach(() => {
    document.body.replaceChildren();
    initKernelStatus();
    appStore.set('kernelInfo', null);
    setLanguage(initial);
});

it('shows the active family independently from its source and global preference', () => {
    setLanguage('en');
    expect(kernelStatus(live)).toEqual({ current: 'sing-box', profile: 'sing-box', fallback: 'Mihomo', evidence: 'Local controller ready' });
    expect(kernelStatus({ ...live, kind: 'future' }).current).toBe('Unconfirmed');
    expect(kernelStatus({ ...live, families: null }).fallback).toBe('Unconfirmed');
    expect(kernelStatus({ ...live, kind: 'future', families: [{ kind: 'future', displayName: 'Example' }] }).current).toBe('Example');
    expect(kernelStatus({ ...live, profileOverride: null }).profile).toBe('Use global default');
    expect(kernelStatus({ ...live, profileOverrideKnown: false }).profile).toBe('Unconfirmed');
    expect(kernelStatus({ ...live, runtimeUnconfirmed: true }).current).toBe('Unconfirmed');
    expect(kernelStatus({ ...live, run: null, evidence: { level: 'stopped' } }).current).toBe('Stopped');
});

it('only shows observed local evidence for native documents', () => {
    setLanguage('en');
    const native = { ...live, native: true };
    expect(kernelStatus(native).evidence).toBe('Unconfirmed');
    expect(kernelStatus({ ...native, evidence: { level: 'process_only' } }).evidence).toBe('Process started');
    expect(kernelStatus({ ...native, evidence: { level: 'local_handshakes', count: 2 } }))
        .toMatchObject({ profile: 'Native configuration', evidence: 'Local listeners verified · 2' });
});

it('distinguishes a blocked start from an unsupported feature and never infers system protection', () => {
    document.body.innerHTML = '<dl id="kernel-status"><dd data-kernel-status="protection"></dd></dl>';
    setLanguage('en');
    initKernelStatus();
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'unsupported' });
    expect(document.body.textContent).toBe(translations.en.kernelProtectionUnsupported);
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'app_requests' });
    expect(document.body.textContent).toBe(translations.en.kernelProtectionRequests);
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'disabled' });
    expect(document.body.textContent).toBe(translations.en.stateOff);
    appStore.set('kernelInfo', { ...live, run: null, disconnectProtection: 'required_unavailable' });
    expect(document.body.textContent).toBe(translations.en.kernelProtectionBlocked);
    setLanguage('zh');
    expect(document.body.textContent).toBe(translations.zh.kernelProtectionBlocked);
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'protected' });
    expect(document.body.textContent).toBe(translations.zh.kernelUnconfirmed);
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'automatic' });
    expect(document.body.textContent).toBe(translations.zh.kernelProtectionAuto);
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'system' });
    expect(document.body.textContent).toBe(translations.zh.stateOn);
});

it('requires a confirmed stop for sessions without device evidence', () => {
    document.body.innerHTML = '<dl id="kernel-status"><dd data-kernel-status="protection"></dd><dd><button id="kernel-release-guard"></button></dd></dl>';
    const button = document.querySelector('button');
    const disabled = { ...live, disconnectProtection: 'disabled' };
    setLanguage('en');
    initKernelStatus();
    for (const extra of [{ native: true }, { runtimeUnconfirmed: true }, { caps: { control: 'LocalRpc' } }]) {
        appStore.set('kernelInfo', { ...disabled, ...extra });
        expect(button.hidden).toBe(true);
        expect(document.body.textContent).toContain(translations.en.kernelProtectionStopFirst);
    }
    appStore.set('kernelInfo', { ...disabled, run: null, evidence: { level: 'stopped' } });
    expect(button.hidden).toBe(false);
    expect(button.textContent).toBe(translations.en.kernelProtectionRestore);
    expect(document.body.textContent).not.toContain(translations.en.kernelProtectionStopFirst);
});

it('only refreshes protection after a single native confirmation', async () => {
    const client = await import('../../kernel-client.js');
    vi.mocked(client.releaseDisconnectRequirement).mockResolvedValueOnce(false).mockResolvedValueOnce(true);
    document.body.innerHTML = '<dl id="kernel-status"><dd><button id="kernel-release-guard"></button></dd></dl>';
    const button = /** @type {HTMLButtonElement} */ (document.getElementById('kernel-release-guard'));
    initKernelStatus();
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'automatic' });
    expect(button.hidden).toBe(true);
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'system' });
    expect(button.hidden).toBe(false);
    button.click();
    button.click();
    await vi.waitFor(() => expect(button.disabled).toBe(false));
    expect(client.releaseDisconnectRequirement).toHaveBeenCalledOnce();
    expect(client.refreshKernelSession).not.toHaveBeenCalled();
    button.click();
    await vi.waitFor(() => expect(client.refreshKernelSession).toHaveBeenCalledOnce());
    appStore.set('kernelInfo', { ...live, disconnectProtection: 'disabled' });
    expect(button.hidden).toBe(false);
    expect(button.textContent).toBe(translations[currentLang].kernelProtectionRestore);
    button.click();
    button.click();
    await vi.waitFor(() => expect(client.refreshKernelSession).toHaveBeenCalledTimes(2));
    expect(client.restoreDisconnectProtection).toHaveBeenCalledOnce();
    expect(client.releaseDisconnectRequirement).toHaveBeenCalledTimes(2);
});

it('replaces metadata together on session updates and repaints translated labels without IPC', () => {
    document.body.innerHTML = '<dl id="kernel-status"><dd data-kernel-status="current"></dd><dd data-kernel-status="profile"></dd><dd data-kernel-status="fallback"></dd><dd data-kernel-status="evidence"></dd></dl>';
    setLanguage('en');
    initKernelStatus();
    appStore.set('kernelInfo', { ...live, displayName: 'private', token: 'secret' });
    expect(document.body.textContent).toBe('sing-boxsing-boxMihomoLocal controller ready');
    setLanguage('zh');
    expect(document.body.textContent).toBe('sing-boxsing-boxMihomo本地控制器已就绪');
    appStore.set('kernelInfo', null);
    expect(document.body.textContent).not.toContain('sing-box');
    for (const locale of locales) {
        for (const key of Object.keys(translations.en).filter(key => key.startsWith('kernel'))) {
            expect(translations[locale][key], locale + ' ' + key).toBeTruthy();
        }
    }
});
