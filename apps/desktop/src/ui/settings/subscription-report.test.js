import { expect, it } from 'vitest';
import { t } from '../../i18n.js';
import { subscriptionReport } from './subscription-report.js';

const base = { verifiedVersion: true, variants: 0, added: 0 };

it('accepts only known warnings and unsigned safe counts', () => {
    for (const invalid of [null, {}, { ...base, warning: 'secret' }, { ...base, warning: '__proto__' },
        { ...base, variants: -1 }, { ...base, added: '<img>' }, { ...base, verifiedVersion: 'true' }]) {
        expect(subscriptionReport(invalid)).toBeNull();
    }
    expect(subscriptionReport(base)?.textContent).toBe(t('subNoVariants'));
    for (const warning of ['download', 'deadline']) {
        expect(subscriptionReport({ ...base, warning })?.textContent).toBe(t('subSecondUnavailable'));
    }
    for (const warning of ['unsupportedBase', 'primary', 'secondary', 'conflict', 'layout', 'replay']) {
        expect(subscriptionReport({ ...base, warning })?.textContent).toBe(t('subMergeSkipped'));
    }
    expect(subscriptionReport({ ...base, verifiedVersion: false })?.textContent).toContain(t('subVersionUnverified'));
});
