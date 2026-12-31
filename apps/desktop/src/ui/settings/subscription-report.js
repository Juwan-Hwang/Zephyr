// @ts-check
import { t } from '../../i18n.js';

/**
 * Only render evidence from the last committed update in the profile list.
 * Never attach a late notification to a new profile with the same name.
 * @param {unknown} report
 * @returns {HTMLParagraphElement | null}
 */
export function subscriptionReport(report) {
    if (!report || typeof report !== 'object') return null;
    const { variants, added, verifiedVersion, warning } = /** @type {Record<string, unknown>} */ (report);
    if (typeof variants !== 'number' || !Number.isSafeInteger(variants) || variants < 0
        || typeof added !== 'number' || !Number.isSafeInteger(added) || added < 0
        || typeof verifiedVersion !== 'boolean') return null;
    let text;
    switch (warning) {
        case undefined:
            text = variants || added ? t('subVariants', { variants, added }) : t('subNoVariants');
            break;
        case 'download': case 'deadline':
            text = t('subSecondUnavailable');
            break;
        case 'primary': case 'secondary': case 'unsupportedBase': case 'conflict': case 'layout': case 'replay':
            text = t('subMergeSkipped');
            break;
        default: return null;
    }
    const line = document.createElement('p');
    line.className = 'sub-variants mt-2 text-xs ' + (warning ? 'text-amber-500' : 'text-[var(--text-muted)]');
    line.textContent = verifiedVersion ? text : [text, t('subVersionUnverified')].join(' · ');
    return line;
}
