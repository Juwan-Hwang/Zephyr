import { expect, it, vi } from 'vitest';
import { repairMessage, switchSummary } from './review-details.js';

vi.mock('../../i18n.js', () => ({ t: (key, values) => [key, ...Object.values(values ?? {})].join(':') }));

const ready = {
    kind: 'sing-box', version: '1.14.10+private',
    managed: {
        intent: 'activate', retain: false, dropped: 2, impacts: ['private'], staleSeconds: [10, 35],
        diagnostics: [['Warning', 'private']], selectorDefaults: { status: 'unchecked' },
    },
};

it('separates unchecked defaults from a passed check and puts loss before restart cost', () => {
    expect(switchSummary(ready).split('\n')).toEqual([
        'kernelExtImpacts:1', 'kernelExtUnchecked', 'kernelExtDropped:2', 'kernelExtStale:2',
        'sing-box · kernelExtChecked', 'updCoreHint',
    ]);
});

it('explains a rejected fallback UDP only when the review reports it', () => {
    const summary = switchSummary({ ...ready, managed: { ...ready.managed, udpRejected: true } });
    expect(summary.split('\n')).toContain('kernelExtUdpRejected');
    expect(switchSummary({ ...ready, managed: { ...ready.managed, udpRejected: 'yes' } }))
        .not.toContain('kernelExtUdpRejected');
});

it('does not conflate unchecked members or missing defaults with dropped nodes', () => {
    const selectorDefaults = { status: 'compared', changed: 1, missing: 3, unchecked: 4 };
    const summary = switchSummary({ ...ready, version: 'v1.14.10', managed: { ...ready.managed, selectorDefaults } });
    expect(summary.split('\n')).toEqual([
        'kernelExtImpacts:1', 'kernelChoiceCounts:1:3:2', 'kernelExtUnchecked · 4', 'kernelExtStale:2',
        'sing-box v1.14.10 · kernelExtChecked', 'updCoreHint',
    ]);
});

it.each([
    ['group', 'group_loses_exit', 'proxy-groups[3]'],
    ['proxy', 'dialer_lost', 'proxies[3]'],
    ['proxy_provider', 'path_unknown', 'proxy-providers[3].proxies[1]'],
])('uses only numeric source coordinates from the %s audit', (section, code, path) => {
    const audit = { section, code, index: 3, member: 1, name: 'private' };
    expect(repairMessage({ audit })).toBe(`kernelExtUnsafePath:${path}`);
    for (const invalid of [{ code: 'private' }, { section: 'private' }, { index: -1 }, { index: 'private' }]) {
        expect(repairMessage({ audit: { ...audit, ...invalid } })).toBe('');
    }
});
