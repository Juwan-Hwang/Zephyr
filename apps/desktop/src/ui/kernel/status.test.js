import { afterEach, expect, it } from 'vitest';
import { setLanguage, translations, currentLang } from '../../i18n.js';
import { locales } from '../../locale.js';
import { appStore } from '../state.js';
import { initKernelStatus, kernelStatus } from './status.js';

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
