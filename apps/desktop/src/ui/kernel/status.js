// @ts-check
import { t } from '../../i18n.js';
import { validRun } from '../../kernel-client/session.js';
import { appStore } from '../state.js';
import { Bus, Events } from '../events.js';

/** @param {unknown} kind */
function family(kind) {
    return kind === 'mihomo' || kind === 'sing-box' ? kind : t('unknown');
}

/** A native process can have no listeners. Never promote an observed process
 * or local handshake to evidence about remote destinations.
 * @param {any} info */
export function kernelStatus(info) {
    const fallback = family(info?.default?.kind);
    const level = info?.evidence?.level;
    const idle = info?.run === null && !info.runtimeUnconfirmed && level === 'stopped';
    const unknown = t('kernelUnconfirmed');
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
        : level === 'managed_ready' ? t('kernelReady') : unknown;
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
    const render = () => {
        const status = kernelStatus(appStore.get('kernelInfo'));
        for (const [field, value] of Object.entries(status)) {
            const element = root.querySelector('[data-kernel-status="' + field + '"]');
            if (element) element.textContent = value;
        }
    };
    render();
    const offSession = appStore.watchEach('kernelInfo', render);
    const offLocale = Bus.on(Events.I18N_APPLIED, render);
    dispose = () => { offSession(); offLocale(); };
}
