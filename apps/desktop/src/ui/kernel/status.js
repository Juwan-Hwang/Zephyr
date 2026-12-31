// @ts-check
import { t } from '../../i18n.js';
import { confirmedStopped, validRun } from '../../kernel-client/session.js';
import { appStore } from '../state.js';
import { Bus, Events } from '../events.js';
import { showNotification } from '../notifications.js';

/** A native process can have no listeners. Never promote an observed process
 * or local handshake to evidence about remote destinations.
 * @param {any} info */
export function kernelStatus(info) {
    const unknown = t('kernelUnconfirmed');
    /** @param {unknown} kind */
    const family = kind => {
        if (typeof kind !== 'string' || !Array.isArray(info?.families)) return unknown;
        const label = info.families.find((/** @type {any} */ entry) => entry?.kind === kind)?.displayName;
        return typeof label === 'string' && label ? label : unknown;
    };
    const fallback = family(info?.default?.kind);
    const level = info?.evidence?.level;
    const idle = info?.run === null && !info.runtimeUnconfirmed && level === 'stopped';
    if (idle) return { fallback, current: t('kernelStopped'), profile: '—', evidence: '' };
    if (!validRun(info?.run) || info.runtimeUnconfirmed) {
        return { fallback, current: unknown, profile: '—', evidence: '' };
    }
    const current = family(info.kind);
    if (info.native) {
        const count = info.evidence?.count;
        let evidence = unknown;
        if (level === 'process_only') evidence = t('kernelProcess');
        if (level === 'local_handshakes' && Number.isSafeInteger(count) && count > 0) {
            evidence = [t('kernelLocal'), count].join(' · ');
        }
        return { fallback, current, profile: t('kernelNative'), evidence };
    }
    const evidence = level === 'applied' ? t('kernelApplied')
        : ['managed_ready', 'routed_ready'].includes(level) ? t('kernelReady') : unknown;
    const profile = info.profileOverrideKnown !== true ? unknown
        : info.profileOverride === null ? t('kernelInherited') : family(info.profileOverride);
    return { fallback, current, profile, evidence };
}

/** @type {(() => void) | undefined} */
let dispose;
export function initKernelStatus() {
    dispose?.();
    const root = document.getElementById('kernel-status');
    if (!root) return;
    const release = root.querySelector('#kernel-release-guard');
    const onRelease = async () => {
        if (!(release instanceof HTMLButtonElement) || release.disabled || release.hidden) return;
        const restore = release.dataset.i18n === 'kernelProtectionRestore';
        release.disabled = true;
        try {
            const client = await import('../../kernel-client.js');
            if (restore) {
                try {
                    await client.restoreDisconnectProtection();
                } finally {
                    // A failed host cleanup can leave a pending protection marker.
                    await client.refreshKernelSession();
                }
                return;
            }
            if (!await client.releaseDisconnectRequirement(appStore.get('currentLang'))) return;
            await client.refreshKernelSession();
        } catch (error) {
            showNotification(t(restore && error === 'unconfirmed' ? 'kernelProtectionStopFirst' : 'kernelExtOperationError'), 'error');
        } finally {
            release.disabled = false;
        }
    };
    release?.addEventListener('click', onRelease);
    const render = () => {
        const info = appStore.get('kernelInfo');
        const restoring = info?.disconnectProtection === 'disabled';
        const stopFirst = restoring && !confirmedStopped(info) && (!validRun(info.run)
            || info.runtimeUnconfirmed || info.native || info.caps?.control === 'LocalRpc');
        if (release instanceof HTMLButtonElement) {
            const key = restoring ? 'kernelProtectionRestore' : 'kernelProtectionRelease';
            release.hidden = stopFirst || !['system', 'required_unavailable', 'disabled'].includes(info?.disconnectProtection);
            release.dataset.i18n = key;
            release.textContent = t(key);
        }
        const protection = info?.disconnectProtection === 'required_unavailable' ? t('kernelProtectionBlocked')
            : info?.disconnectProtection === 'system' ? t('stateOn')
            : info?.disconnectProtection === 'automatic' ? t('kernelProtectionAuto')
            : info?.disconnectProtection === 'app_requests' ? t('kernelProtectionRequests')
            : stopFirst ? [t('stateOff'), t('kernelProtectionStopFirst')].join(' · ')
            : restoring ? t('stateOff')
            : info?.disconnectProtection === 'unsupported' ? t('kernelProtectionUnsupported') : t('kernelUnconfirmed');
        const status = { ...kernelStatus(info), protection };
        for (const [field, value] of Object.entries(status)) {
            const element = root.querySelector('[data-kernel-status="' + field + '"]');
            if (element) element.textContent = value;
        }
    };
    render();
    const offSession = appStore.watchEach('kernelInfo', render);
    const offLocale = Bus.on(Events.I18N_APPLIED, render);
    dispose = () => { offSession(); offLocale(); release?.removeEventListener('click', onRelease); };
}
