import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('../i18n.js', () => ({ t: (/** @type {string} */ k) => k, currentLang: 'en' }));
vi.mock('./exit-ip.js', () => ({ exitIpFor: vi.fn(), refreshExitIp: vi.fn() }));
vi.mock('./speed-test.js', () => ({ isSpeedTestBusy: vi.fn(() => false) }));
vi.mock('./tray.js', () => ({ copyToClipboard: vi.fn(async () => true) }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));

const { buildDetailRows, exitIpSummary, typeLabel, openNodeDetails, closeNodeDetails, adoptNodeDetails, dropOrphanedNodeDetails } = await import('./node-details.js');
const exitIp = await import('./exit-ip.js');
const speedTest = await import('./speed-test.js');

const FULL = {
    ip: '3.5.140.2', country: 'US', source: 'ip-info.com', country_name: 'United States',
    continent_name: 'North America', is_eu: false, region: 'Washington', region_code: 'WA',
    city: 'Seattle', district: 'Downtown', postal: '98101', latitude: 47.6062, longitude: -122.3321,
    timezone: 'America/Los_Angeles', asn: 16509, as_name: 'Amazon.com, Inc.', isp: 'Amazon.com, Inc.',
    org: 'AWS', connection_type: 'Corporate', user_type: 'hosting', is_anycast: true,
};

beforeEach(() => { vi.mocked(exitIp.exitIpFor).mockReset().mockResolvedValue(FULL); });

describe('node details rows', () => {
    it('leaves another home surface\'s card open during scoped cleanup', async () => {
        document.body.innerHTML = '<section data-page="home" id="home"></section><section data-page="console" id="console"><button id="node">IP</button></section>';
        const anchor = document.getElementById('node');
        try {
            await openNodeDetails(anchor, 'node', FULL);
            closeNodeDetails(false, document.getElementById('home'));
            expect(document.querySelector('.nd-pop')).not.toBeNull();
            expect(anchor.getAttribute('aria-expanded')).toBe('true');
            closeNodeDetails(false, document.getElementById('console'));
            expect(document.querySelector('.nd-pop')).toBeNull();
        } finally { closeNodeDetails(); document.body.innerHTML = ''; }
    });
    it('deduplicates country aliases in localized location rows', () => {
        const location = (info, lang) => buildDetailRows(info, { lang }).find((row) => row.id === 'location')?.value;
        expect(location({ ip: '203.0.113.9', country: 'SG', source: 'ip-info.com', city: 'Singapore', region: 'singapore' }, 'zh')).toBe('新加坡');
        expect(location({ ip: '203.0.113.9', country: 'JP', source: 'ip-info.com', city: 'Osaka' }, 'en')).toBe('Osaka, Japan');
    });

    it('lists every known value in order', () => {
        const rows = buildDetailRows(FULL, { now: Date.UTC(2026, 10, 26, 6, 0), lang: 'en' });
        expect(rows.map((r) => r.id)).toEqual(['ip', 'location', 'continent', 'postal', 'coords', 'timezone', 'isp', 'org', 'asn', 'connection', 'iptype', 'anycast', 'eu']);
        const v = Object.fromEntries(rows.map((r) => [r.id, r.value]));
        expect(v.location).toBe('Downtown, Seattle, Washington, United States');
        expect(v.coords).toBe('47.6062, -122.3321');
        expect(v.timezone.replace(/\s+/g, ' ')).toBe('America/Los_Angeles · 10:00 PM');
        expect(v.asn).toBe('AS16509 · Amazon.com, Inc.');
        expect(v.connection).toBe('ndTypeBusiness');
        expect(v.iptype).toBe('ndTypeHosting');
        expect(v.anycast).toBe('ndYes');
        expect(v.eu).toBe('ndNo');
        expect(rows.find((r) => r.id === 'ip')?.label).toBe('ndIp');
    });

    it('keeps negative flags while hiding absent fields and a repeated organization', () => {
        const rows = buildDetailRows({ ip: '198.51.100.1', country: 'DE', source: 'cloudflare', isp: 'X', org: 'X', is_eu: true, is_anycast: false });
        expect(rows.map((r) => r.id)).toEqual(['ip', 'location', 'isp', 'anycast', 'eu']);
        expect(rows.find((row) => row.id === 'anycast')?.value).toBe('ndNo');
        expect(rows[1].value).toBe('Germany');
    });

    it('shows what Cloudflare says about the exit: data centre, WARP and Gateway', () => {
        const meta = buildDetailRows({ ip: '203.0.113.9', country: 'TR', source: 'cloudflare', colo: 'IST', colo_city: 'Arnavutkoy' });
        expect(meta.find((row) => row.id === 'colo')?.value).toBe('IST · Arnavutkoy');
        expect(meta.some((row) => row.id === 'warp' || row.id === 'gateway')).toBe(false);
        const trace = Object.fromEntries(buildDetailRows({ ip: '203.0.113.9', country: 'JP', source: 'cloudflare', colo: 'NRT', warp: 'plus', gateway: 'off' }).map((r) => [r.id, r.value]));
        expect(trace).toMatchObject({ colo: 'NRT', warp: 'WARP+', gateway: 'ndNo' });
        const on = Object.fromEntries(buildDetailRows({ ip: '203.0.113.9', country: 'JP', source: 'cloudflare', warp: 'on', gateway: 'on' }).map((r) => [r.id, r.value]));
        expect(on).toMatchObject({ warp: 'ndYes', gateway: 'ndYes' });
        // A value the card does not know is left out rather than shown raw.
        expect(buildDetailRows({ ip: '203.0.113.9', country: 'JP', source: 'cloudflare', warp: 'maybe' }).some((r) => r.id === 'warp')).toBe(false);
        for (const odd of ['constructor', 'toString', '__proto__']) {
            const rows = buildDetailRows({ ip: '203.0.113.9', country: 'JP', source: 'cloudflare', warp: odd, gateway: odd });
            expect(rows.some((r) => r.id === 'warp' || r.id === 'gateway')).toBe(false);
        }
    });

    it('keeps unknown types as given and drops repeated place names', () => {
        expect(typeLabel('Satellite')).toBe('Satellite');
        expect(typeLabel('residential')).toBe('ndTypeResidential');
        const rows = buildDetailRows({ ip: '203.0.113.9', country: 'JP', source: 'ip-info.com', city: 'Osaka', region: 'Osaka', timezone: 'Not/AZone' });
        const v = Object.fromEntries(rows.map((r) => [r.id, r.value]));
        expect(v.location).toBe('Osaka, Japan');
        expect(v.timezone).toBe('Not/AZone');
    });

    it('summarises as IP · city, country with the ISP as tooltip', () => {
        expect(exitIpSummary(FULL, 'en')).toEqual({ ip: 'IP 3.5.140.2', place: 'Seattle, United States', title: 'Amazon.com, Inc.' });
        expect(exitIpSummary({ ip: '2602:feda:30:cafe:ec49:3578:0:2a7', country: 'US', source: 'cloudflare', isp: 'ISP' }, 'en'))
            .toEqual({ ip: 'IP 2602:feda:…:2a7', place: 'United States', title: 'ISP\n2602:feda:30:cafe:ec49:3578:0:2a7' });
        expect(exitIpSummary({ ip: '2602::30:cafe:ec49:3578:2a7', country: 'US', source: 'cloudflare', isp: 'ISP' }, 'en'))
            .toEqual({ ip: 'IP 2602::30:…:2a7', place: 'United States', title: 'ISP\n2602::30:cafe:ec49:3578:2a7' });
        expect(exitIpSummary({ ip: '2001:db8:85a3:0:1234::', country: 'US', source: 'cloudflare', isp: 'ISP' }, 'en'))
            .toEqual({ ip: 'IP 2001:db8:…::', place: 'United States', title: 'ISP\n2001:db8:85a3:0:1234::' });
        expect(exitIpSummary({ ip: 'ffff::ffff:255.255.255.255', country: 'US', source: 'cloudflare', isp: 'ISP' }, 'en'))
            .toEqual({ ip: 'IP ffff::…:255.255.255.255', place: 'United States', title: 'ISP\nffff::ffff:255.255.255.255' });
        expect(exitIpSummary({ ip: '2001:db8::1', country: 'US', source: 'cloudflare' }, 'en').ip).toBe('IP 2001:db8::1');
        expect(exitIpSummary({ ip: '1.1.1.1', country: 'AU', source: 'cloudflare' }, 'en')).toEqual({ ip: 'IP 1.1.1.1', place: 'Australia', title: '' });
        expect(exitIpSummary({ ip: '1.1.1.1', country: 'SG', source: 'ip-info.com', city: 'Singapore', country_name: 'Singapore' }, 'en').place).toBe('Singapore');
        // No country_name: the city still is the country.
        expect(exitIpSummary({ ip: '1.1.1.1', country: 'SG', source: 'ip-info.com', city: 'Singapore' }, 'en').place).toBe('Singapore');
        expect(exitIpSummary({ ip: '1.1.1.1', country: 'SG', source: 'ip-info.com', city: 'Singapore' }, 'zh').place).toBe('新加坡');
    });
});

describe('node details card', () => {
    beforeEach(() => { document.body.innerHTML = '<button id="a" aria-expanded="false">IP</button>'; });

    it('validates the current adapter instead of opening an old displayed address', async () => {
        vi.mocked(exitIp.exitIpFor).mockResolvedValue({ ...FULL, ip: '198.51.100.4', nodeId: 'new' });
        try {
            await openNodeDetails(document.getElementById('a'), 'node', { ...FULL, nodeId: 'old' });
            expect(exitIp.exitIpFor).toHaveBeenCalledWith('node', { immediate: true });
            expect(document.querySelector('.nd-body')?.textContent).toContain('198.51.100.4');
            expect(document.querySelector('.nd-body')?.textContent).not.toContain(FULL.ip);
        } finally { closeNodeDetails(); }
    });

    it('closes same-name details when a replacement anchor belongs to another adapter', async () => {
        vi.mocked(exitIp.exitIpFor).mockResolvedValue({ ...FULL, nodeId: 'old' });
        try {
            await openNodeDetails(document.getElementById('a'), 'node');
            document.getElementById('a').remove();
            const replacement = document.createElement('button');
            replacement.dataset.nodeId = 'new';
            document.body.append(replacement);
            adoptNodeDetails(replacement, 'node');
            expect(document.querySelector('.nd-pop')).toBeNull();
            expect(replacement.getAttribute('aria-expanded')).not.toBe('true');
        } finally { closeNodeDetails(); }
    });

    it('closes and preserves focus when the sidebar moves its anchor', async () => {
        const anchor = document.getElementById('a');
        await openNodeDetails(anchor, 'node', FULL);
        document.querySelector('.nd-head button').focus();
        document.dispatchEvent(new Event('zephyr:sidebar-change'));
        expect(document.querySelector('.nd-pop')).toBeNull();
        expect(anchor.getAttribute('aria-expanded')).toBe('false');
        expect(document.activeElement).toBe(anchor);
    });

    it('opens as a dialog with the source note, refreshes, and closes on Escape', async () => {
        /** @type {any} */ (exitIp.exitIpFor).mockResolvedValue(FULL);
        /** @type {any} */ (exitIp.refreshExitIp).mockResolvedValue(null);
        const a = /** @type {HTMLElement} */ (document.getElementById('a'));
        await openNodeDetails(a, 'US 01');
        const pop = /** @type {HTMLElement} */ (document.querySelector('[role="dialog"]'));
        expect(pop).not.toBeNull();
        expect(a.getAttribute('aria-expanded')).toBe('true');
        expect(pop.querySelector('.nd-foot')?.textContent).toBe('ndSourceIpInfo');
        expect(pop.querySelectorAll('dt')).toHaveLength(13);
        /** @type {HTMLElement} */ (pop.querySelector('.nd-head button')).click();
        await Promise.resolve(); await Promise.resolve();
        expect(exitIp.refreshExitIp).toHaveBeenCalledWith('US 01');
        expect(pop.querySelector('.nd-empty')?.textContent).toBe('ndUnavailable');
        document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
        expect(document.querySelector('[role="dialog"]')).toBeNull();
        expect(a.getAttribute('aria-expanded')).toBe('false');
        expect(document.activeElement).toBe(a);
    });

    it('opens the displayed result without another lookup while diagnostics are paused', async () => {
        vi.mocked(exitIp.exitIpFor).mockClear();
        vi.mocked(exitIp.exitIpFor).mockResolvedValue(null);
        const wasBusy = speedTest.isSpeedTestBusy();
        vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(true);
        try {
            await openNodeDetails(/** @type {HTMLElement} */ (document.getElementById('a')), 'x', FULL);
            expect(exitIp.exitIpFor).not.toHaveBeenCalled();
            expect(document.querySelector('.nd-body')?.textContent).toContain(FULL.ip);
            expect(document.querySelector('.nd-empty')).toBeNull();
        } finally {
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(wasBusy);
            closeNodeDetails();
        }
    });

    it('keeps known details when refresh is paused by a download', async () => {
        await openNodeDetails(/** @type {HTMLElement} */ (document.getElementById('a')), 'x', FULL);
        vi.mocked(exitIp.refreshExitIp).mockClear();
        vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(true);
        try {
            /** @type {HTMLButtonElement} */ (document.querySelector('.nd-head button')).click();
            await Promise.resolve();
            expect(exitIp.refreshExitIp).not.toHaveBeenCalled();
            expect(document.querySelector('.nd-body')?.textContent).toContain(FULL.ip);
            expect(document.querySelector('.nd-body button')).not.toBeNull();
        } finally {
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(false);
            closeNodeDetails();
        }
    });

    it('closes on a click outside', async () => {
        /** @type {any} */ (exitIp.exitIpFor).mockResolvedValue({ ip: '1.1.1.1', country: '', source: 'cloudflare' });
        await openNodeDetails(/** @type {HTMLElement} */ (document.getElementById('a')), 'x');
        expect(document.querySelector('.nd-foot')?.textContent).toBe('ndSourceCloudflare');
        document.body.dispatchEvent(new MouseEvent('click', { bubbles: true }));
        expect(document.querySelector('[role="dialog"]')).toBeNull();
        closeNodeDetails();
    });

    it('closes when its page is hidden without moving focus from the new page', async () => {
        document.body.innerHTML = '<section data-page="home"><button id="a">IP</button></section><button id="outside">Other page</button>';
        vi.mocked(exitIp.exitIpFor).mockResolvedValue(FULL);
        await openNodeDetails(/** @type {HTMLElement} */ (document.getElementById('a')), 'x');
        const outside = /** @type {HTMLElement} */ (document.getElementById('outside'));
        outside.focus();
        document.querySelector('[data-page="home"]')?.classList.add('hidden');
        await Promise.resolve();
        expect(document.querySelector('[role="dialog"]')).toBeNull();
        expect(document.getElementById('a')?.getAttribute('aria-expanded')).toBe('false');
        expect(document.activeElement).toBe(outside);
    });

    it('closes when an anchor ancestor scrolls, but keeps scrolling within the details available', async () => {
        document.body.innerHTML = '<div id="scroller"><button id="a">IP</button></div>';
        /** @type {any} */ (exitIp.exitIpFor).mockResolvedValue(FULL);
        await openNodeDetails(/** @type {HTMLElement} */ (document.getElementById('a')), 'x');
        const pop = /** @type {HTMLElement} */ (document.querySelector('[role="dialog"]'));
        pop.dispatchEvent(new Event('scroll'));
        expect(document.querySelector('[role="dialog"]')).toBe(pop);
        document.getElementById('scroller')?.dispatchEvent(new Event('scroll'));
        expect(document.querySelector('[role="dialog"]')).toBeNull();
        expect(document.getElementById('a')?.getAttribute('aria-expanded')).toBe('false');
        expect(document.activeElement).toBe(document.getElementById('a'));
    });

    it('leaves unrelated focus in place when a refreshed address removes the anchor', async () => {
        document.body.innerHTML = '<div id="home-node"><button id="a">IP</button><button id="fallback">Node</button></div><button id="outside">Other</button>';
        /** @type {any} */ (exitIp.exitIpFor).mockResolvedValue(FULL);
        await openNodeDetails(/** @type {HTMLElement} */ (document.getElementById('a')), 'x');
        const outside = /** @type {HTMLElement} */ (document.getElementById('outside'));
        outside.focus();
        document.getElementById('a')?.remove();
        dropOrphanedNodeDetails();
        expect(document.querySelector('[role="dialog"]')).toBeNull();
        expect(document.activeElement).toBe(outside);
    });

    it.each(['resize', 'blur'])('returns focused dialog controls to the IP button on %s', async (event) => {
        /** @type {any} */ (exitIp.exitIpFor).mockResolvedValue(FULL);
        const anchor = /** @type {HTMLElement} */ (document.getElementById('a'));
        await openNodeDetails(anchor, 'x');
        window.dispatchEvent(new Event(event));
        expect(document.querySelector('[role="dialog"]')).toBeNull();
        expect(document.activeElement).toBe(anchor);
    });

    it('shows unavailable when a busy refresh supersedes the initial lookup', async () => {
        /** @type {(value: any) => void} */
        let finishInitial = () => {};
        vi.mocked(exitIp.exitIpFor).mockReturnValueOnce(new Promise((resolve) => { finishInitial = resolve; }));
        vi.mocked(exitIp.refreshExitIp).mockImplementationOnce(async () => {
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(true);
            return null;
        });
        const opening = openNodeDetails(/** @type {HTMLElement} */ (document.getElementById('a')), 'x');
        try {
            /** @type {HTMLButtonElement} */ (document.querySelector('.nd-head button')).click();
            await Promise.resolve(); await Promise.resolve();
            expect(document.querySelector('.nd-empty')?.textContent).toBe('ndUnavailable');
            expect(document.querySelector('[role="dialog"]')?.hasAttribute('aria-busy')).toBe(false);
            finishInitial(FULL);
            await opening;
            expect(document.querySelector('.nd-empty')?.textContent).toBe('ndUnavailable');
        } finally {
            finishInitial(FULL);
            await opening;
            vi.mocked(speedTest.isSpeedTestBusy).mockReturnValue(false);
            closeNodeDetails();
        }
    });

    it('keeps Copy focus when a pending refresh replaces the details', async () => {
        /** @type {any} */ (exitIp.exitIpFor).mockResolvedValue(FULL);
        /** @type {(value: any) => void} */
        let finish = () => {};
        /** @type {any} */ (exitIp.refreshExitIp).mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
        await openNodeDetails(/** @type {HTMLElement} */ (document.getElementById('a')), 'x');
        /** @type {HTMLButtonElement} */ (document.querySelector('.nd-head button')).click();
        const previousCopyButton = /** @type {HTMLElement} */ (document.querySelector('.nd-body button'));
        previousCopyButton.focus();
        finish({ ...FULL, ip: '192.0.2.44' });
        await Promise.resolve(); await Promise.resolve();
        expect(document.querySelector('.nd-body')?.textContent).toContain('192.0.2.44');
        const copyButton = document.querySelector('.nd-body button');
        expect(copyButton).not.toBe(previousCopyButton);
        expect(document.activeElement).toBe(copyButton);
        closeNodeDetails();
    });
});
