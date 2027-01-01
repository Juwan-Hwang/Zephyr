// @ts-check
import { t } from '../../i18n.js';

/** @param {any} n */
const count = n => Number.isSafeInteger(n) && n >= 0;

/** Only counts and known source locations may reach either review surface.
 * @param {any} reason
 */
export function repairMessage(reason) {
    const loss = reason?.profile_loss;
    const audit = reason?.audit;
    const lines = [];
    if (loss && typeof loss.retain === 'boolean' && [loss.dropped, loss.stale, loss.impacts].every(count)) {
        if (loss.impacts) lines.push(t('kernelExtImpacts', { n: loss.impacts }));
        if (loss.dropped) lines.push(t('kernelExtDropped', { n: loss.dropped }));
        if (loss.stale) lines.push(t('kernelExtStale', { n: loss.stale }));
        if (loss.retain && !lines.length) lines.push(t('kernelExtIncomplete'));
    } else if (audit && count(audit.index) && audit.index < Number.MAX_SAFE_INTEGER) {
        if (audit.section === 'rule'
            && ['implicit_direct', 'protection_lost', 'rejection_weakened', 'rule_target_lost', 'path_unknown'].includes(audit.code)) {
            lines.push(t('kernelExtUnsafeRule', { n: audit.index + 1 }));
        } else if (['dialer_lost', 'group_loses_exit', 'selection_lost', 'ambiguous_name', 'path_unknown', 'implicit_direct', 'protection_lost'].includes(audit.code)) {
            const section = audit.section === 'group' ? 'proxy-groups' : audit.section === 'proxy' ? 'proxies' : null;
            if (section) lines.push(t('kernelExtUnsafePath', { path: `${section}[${audit.index}]` }));
            if (audit.section === 'proxy_provider' && count(audit.member)) {
                lines.push(t('kernelExtUnsafePath', { path: `proxy-providers[${audit.index}].proxies[${audit.member}]` }));
            }
        }
    }
    return lines.join(' · ');
}

/** This preview is for a checked switch or static reselection, never a
 * check-only or retained plan. Stale data still requires host consent.
 * @param {any} ready
 */
export function switchSummary(ready) {
    const review = ready.managed;
    const choices = review?.selectorDefaults;
    if (!['activate', 'restart'].includes(review?.intent) || review.retain !== false
        || !Array.isArray(review.impacts) || !Array.isArray(review.staleSeconds) || !review.staleSeconds.every(count)
        || !count(review.dropped) || !['compared', 'unchecked'].includes(choices?.status)) {
        throw new TypeError('Invalid switch review');
    }
    const lines = [];
    if (review.impacts.length) lines.push(t('kernelExtImpacts', { n: review.impacts.length }));
    if (choices.status === 'compared') {
        const { changed, missing, unchecked } = choices;
        if (![changed, missing, unchecked].every(count)) throw new TypeError('Invalid selection counts');
        lines.push(t('kernelChoiceCounts', { changed, missing, dropped: review.dropped }));
        if (unchecked) lines.push(`${t('kernelExtUnchecked')} · ${unchecked}`);
    } else {
        lines.push(t('kernelExtUnchecked'));
        if (review.dropped) lines.push(t('kernelExtDropped', { n: review.dropped }));
    }
    if (review.staleSeconds.length) lines.push(t('kernelExtStale', { n: review.staleSeconds.length }));
    if (review.udpRejected === true) lines.push(t('kernelExtUdpRejected'));
    const version = typeof ready.version === 'string' && /^[vV]?\d{1,20}\.\d{1,20}(?:\.\d{1,20})?(?:-(?:alpha|beta|rc)(?:\.\d{1,4})?)?$/.test(ready.version)
        ? ` ${ready.version}` : '';
    lines.push(`${ready.kind}${version} · ${t('kernelExtChecked')}`, t('updCoreHint'));
    return lines.join('\n');
}
