import { describe, it, expect } from 'vitest';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { LOGO_DATA } from './logos.js';
import { serviceMark, onLogoError } from './mark.js';
import { classify, pendingKind, proofOf, exitSummary, countOutcomes, flagOf, SERVICES, GROUPS, servicesIn } from './model.js';

/** @param {Partial<import('./model.js').UnlockResult>} over */
const r = (over) => /** @type {import('./model.js').UnlockResult} */ ({
    id: 'x', name: 'X', category: 'ai', surface: 'web', verdict: 'available', basis: 'service_response',
    region: null, reason: null, note: null, note_key: null, evidence: [], elapsed_ms: 1,
    verification: 'verified', verified_at: '2026-12-15', rule_stale: false, ...over,
});

describe('unlock model', () => {
    it('maps verdicts to the four outcomes', () => {
        expect(classify(r({ verdict: 'available' })).outcome).toBe('ok');
        expect(classify(r({ verdict: 'restricted' })).outcome).toBe('denied');
        expect(classify(r({ verdict: 'partial', reason: 'originals_only' })).outcome).toBe('originals');
        expect(classify(r({ verdict: 'undetermined', reason: 'cf_challenge' }))).toEqual({ outcome: 'pending', limited: false, pendingKind: 'challenge' });
    });

    it('never calls an unverified data-centre flag a refusal', () => {
        expect(classify(r({ verdict: 'partial', reason: 'ip_type:dc' }))).toEqual({ outcome: 'pending', limited: false, pendingKind: 'datacenter' });
    });

    it('keeps a narrower offer as available, marked limited', () => {
        expect(classify(r({ verdict: 'partial', reason: 'overseas: 仅海外可看的内容' }))).toEqual({ outcome: 'ok', limited: true, pendingKind: null });
    });

    it('reads why no verdict was reached', () => {
        expect(pendingKind('timeout')).toBe('timeout');
        expect(pendingKind('connect failed')).toBe('network');
        expect(pendingKind('裝置驗證異常！')).toBe('challenge');
        expect(pendingKind('google_sorry: x')).toBe('challenge');
        expect(pendingKind('unrecognised 403')).toBe('unrecognised');
        expect(pendingKind('waf')).toBe('challenge');
        expect(pendingKind('429 rate limited')).toBe('busy');
        expect(pendingKind('app shell 503 server error')).toBe('busy');
        expect(pendingKind('unrecognised 500')).toBe('unrecognised');
    });

    it('grades the proof', () => {
        expect(proofOf(r({ basis: 'service_response' }))).toBe('verified');
        expect(proofOf(r({ basis: 'official_list' }))).toBe('list');
        expect(proofOf(r({ basis: 'inferred' }))).toBe('unverified');
        expect(proofOf(r({ basis: 'service_response', verification: 'unverified' }))).toBe('unverified');
        // Only the allowed side was ever captured: not shown as verified.
        expect(proofOf(r({ basis: 'service_response', verification: 'partial' }))).toBe('partial');
        // A partial rule read through its list is still partial; the basis shows the list.
        expect(proofOf(r({ basis: 'official_list', verification: 'partial' }))).toBe('partial');
        // A list-only rule's direct refusal (Gemini API, Copilot): its allowed side was never captured.
        expect(proofOf(r({ basis: 'service_response', verification: 'list_only' }))).toBe('partial');
        expect(proofOf(r({ basis: 'official_list', verification: 'list_only' }))).toBe('list');
        // The note text no longer decides the proof: only `verification` does.
        expect(proofOf(r({ basis: 'service_response', note: 'whether the app refuses it is unverified' }))).toBe('verified');
        expect(proofOf(r({ basis: 'none' }))).toBe('none');
    });

    it('summarises the exit and split routes from the evidence', () => {
        const s = exitSummary([
            r({ region: 'JP', evidence: [{ request: 'GET a/cdn-cgi/trace', observed: 'ip=203.0.113.9 loc=JP warp=off' }] }),
            r({ region: 'JP', evidence: [{ request: 'GET b/cdn-cgi/trace', observed: 'ip=203.0.113.9 loc=JP warp=off' }] }),
            r({ region: 'SG' }),
            r({ id: 'tiktok', region: 'CN' }),
        ]);
        expect(s).toEqual({ region: 'JP', ip: '203.0.113.9', others: ['SG'], varied: [] });
        // TikTok's store region never stands in for the exit.
        expect(exitSummary([r({ id: 'tiktok', region: 'CN' })]).region).toBeNull();
        // Regions a service names as the only one it serves are not exits.
        expect(exitSummary([r({ id: 'bbc_iplayer', region: 'GB' }), r({ id: 'bahamut', region: 'TW' })]).region).toBeNull();
        // Another service reporting CN is a real route.
        expect(exitSummary([r({ region: 'JP', evidence: [{ request: 'GET t/cdn-cgi/trace', observed: 'loc=JP' }] }), r({ region: 'CN' })]).others).toEqual(['CN']);
        // A response body quoted in other evidence is not a trace.
        expect(exitSummary([r({ region: null, evidence: [{ request: 'GET api.openai.com/v1/models', observed: '403 loc=US ip=192.0.2.1' }] })]).region).toBeNull();
        // A later trace of the same host gives the address the first lacked, without a second vote.
        const later = exitSummary([
            r({ region: 'JP', evidence: [{ request: 'GET chatgpt.com/cdn-cgi/trace', observed: 'ip= loc=JP warp=off' }] }),
            r({ region: 'JP', evidence: [{ request: 'GET chatgpt.com/cdn-cgi/trace', observed: 'ip=203.0.113.5 loc=JP warp=off' }] }),
        ]);
        expect(later.region).toBe('JP');
        expect(later.ip).toBe('203.0.113.5');
    });

    it('counts outcomes', () => {
        expect(countOutcomes([r({}), r({ verdict: 'restricted' }), r({ verdict: 'undetermined' })])).toEqual({ ok: 1, denied: 1, originals: 0, pending: 1 });
    });

    it('covers every service once, in a group', () => {
        expect(new Set(SERVICES.map((s) => s.id)).size).toBe(SERVICES.length);
        expect(GROUPS.flatMap((g) => servicesIn(g.id)).length).toBe(SERVICES.length);
    });

    it('builds a regional-indicator flag', () => {
        expect(flagOf('jp')).toBe('🇯🇵');
        expect(flagOf('')).toBe('');
        expect(flagOf('JPN')).toBe('');
    });
});

describe('unlock service logos', () => {
    const dir = path.join(path.dirname(fileURLToPath(import.meta.url)), 'logos');
    const files = fs.readdirSync(dir).filter((f) => /\.(svg|png)$/.test(f));

    it('gives every service a light and a dark logo file, both on disk', () => {
        for (const s of SERVICES) {
            for (const f of [s.logo.light, s.logo.dark]) {
                expect(files, `${s.id}: ${f}`).toContain(f);
                expect(fs.statSync(path.join(dir, f)).size, `${s.id}: ${f}`).toBeGreaterThan(0);
            }
            expect(['glyph', 'padded', 'wide', 'tile', 'bare']).toContain(s.logo.fit);
            expect(s.mark.length, `${s.id} keeps its lettered fallback`).toBeGreaterThan(0);
        }
    });

    it('pairs a theme-specific file with its counterpart', () => {
        for (const s of SERVICES) {
            if (s.logo.light === s.logo.dark) continue;
            expect(s.logo.light, s.id).toMatch(/-light\.(svg|png)$/);
            expect(s.logo.dark, s.id).toBe(s.logo.light.replace('-light.', '-dark.'));
        }
    });

    it('ships logos.js in step with the files (run scripts/build-unlock-logos.mjs)', () => {
        expect(Object.keys(LOGO_DATA).sort()).toEqual([...files].sort());
        for (const f of files) {
            const type = f.endsWith('.svg') ? 'image/svg+xml' : 'image/png';
            expect(LOGO_DATA[f], f).toBe(`data:${type};base64,${fs.readFileSync(path.join(dir, f)).toString('base64')}`);
        }
    });

    it('keeps every SVG self-contained and safe to inline', () => {
        for (const f of files.filter((n) => n.endsWith('.svg'))) {
            const svg = fs.readFileSync(path.join(dir, f), 'utf8');
            expect(svg, f).toMatch(/^<svg [^>]*xmlns="http:\/\/www\.w3\.org\/2000\/svg"/);
            expect(svg, f).toMatch(/viewBox="[-\d.]+ [-\d.]+ [\d.]+ [\d.]+"/);
            expect(svg, f).not.toMatch(/<script|<foreignObject|<style|@media|\son[a-z]+=|currentColor/i);
            // Every reference, in any quoting, stays inside the file.
            for (const [, dq, sq, bare] of svg.matchAll(/(?:xlink:)?href\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))/gi)) {
                const href = dq ?? sq ?? bare ?? '';
                expect(href.startsWith('#') || href.startsWith('data:image/'), `${f}: ${href.slice(0, 40)}`).toBe(true);
            }
            for (const [, ref] of svg.matchAll(/url\(\s*["']?([^)"']*)/gi)) expect(ref.startsWith('#'), `${f}: url(${ref.slice(0, 40)})`).toBe(true);
            expect(svg, f).not.toMatch(/@import|<image\b[^>]*?\bhref\s*=\s*(["']?)(?!#|data:)[^"'\s>]/i);
        }
    });

    it('renders one image per theme, or one for both, over the lettered fallback', () => {
        const chatgpt = /** @type {import('./model.js').ServiceSpec} */ (SERVICES.find((s) => s.id === 'chatgpt'));
        const html = serviceMark(chatgpt);
        expect(html).toContain('class="ul-logo is-light"');
        expect(html).toContain('class="ul-logo is-dark"');
        expect(html).toContain('<span class="ul-mark-t">G</span>');
        const netflix = /** @type {import('./model.js').ServiceSpec} */ (SERVICES.find((s) => s.id === 'netflix'));
        expect(serviceMark(netflix, { small: true }).match(/<img /g)?.length).toBe(1);
        expect(serviceMark(netflix, { small: true })).toContain('ul-mark has-logo is-sm');
        expect(serviceMark({ ...netflix, logo: { light: 'missing.svg', dark: 'missing.svg', fit: 'glyph' } })).not.toContain('<img');
    });

    it('falls back to the lettered mark when an image fails, in that image\'s theme only', () => {
        const host = new DOMParser().parseFromString(serviceMark(SERVICES[0]), 'text/html').body;
        const dark = /** @type {HTMLImageElement} */ (host.querySelector('img.is-dark'));
        onLogoError(/** @type {Event} */ (/** @type {unknown} */ ({ target: dark })));
        const mark = /** @type {HTMLElement} */ (host.querySelector('.ul-mark'));
        expect(mark.classList.contains('is-fallback-dark')).toBe(true);
        expect(mark.classList.contains('is-fallback-light') || mark.classList.contains('is-fallback')).toBe(false);
        const netflix = /** @type {import('./model.js').ServiceSpec} */ (SERVICES.find((s) => s.id === 'netflix'));
        const one = new DOMParser().parseFromString(serviceMark(netflix), 'text/html').body;
        onLogoError(/** @type {Event} */ (/** @type {unknown} */ ({ target: one.querySelector('img') })));
        expect(one.querySelector('.ul-mark')?.classList.contains('is-fallback')).toBe(true);
        // Marks drawn afterwards keep the fallback: a repaint that patches the
        // page in place keeps the broken image, which does not fail again.
        expect(serviceMark(SERVICES[0])).toMatch(/class="ul-mark has-logo is-fallback-dark"/);
        expect(serviceMark(netflix, { small: true })).toContain('ul-mark has-logo is-sm is-fallback"');
    });
});

describe('exit summary', () => {
    it('pairs the address with the country it was seen in', () => {
        /** @param {string} id @param {string} host @param {string} observed */
        const traced = (id, host, observed) => /** @type {any} */ ({ id, verdict: 'available', basis: 'official_list', region: null, reason: null, evidence: [{ request: `GET ${host}/cdn-cgi/trace`, observed }] });
        // JP wins the country vote with three different addresses; the SG
        // address repeats, so a global address vote would pick it instead.
        const results = [
            traced('chatgpt', 'chatgpt.com', 'ip=203.0.113.1 loc=JP warp=off'),
            traced('claude', 'claude.ai', 'ip=203.0.113.2 loc=JP warp=off'),
            traced('grok', 'grok.com', 'ip=203.0.113.3 loc=JP warp=off'),
            traced('openai_api', 'api.openai.com', 'ip=198.51.100.9 loc=SG warp=off'),
            traced('anthropic_api', 'api.anthropic.com', 'ip=198.51.100.9 loc=SG warp=off'),
        ];
        const s = exitSummary(results);
        expect(s.region).toBe('JP');
        expect(s.ip?.startsWith('203.0.113.')).toBe(true);
        expect(s.others).toEqual(['SG']);
        expect(s.varied).toEqual([]);
    });

    it('a host that answered from two regions shows another exit, not a route', () => {
        /** @param {string} id @param {string} host @param {string} observed */
        const traced = (id, host, observed) => /** @type {any} */ ({ id, verdict: 'available', basis: 'official_list', region: null, reason: null, evidence: [{ request: `GET ${host}/cdn-cgi/trace`, observed }] });
        const s = exitSummary([
            traced('chatgpt', 'chatgpt.com', 'ip=203.0.113.1 loc=JP warp=off'),
            traced('ios', 'chatgpt.com', 'ip=198.51.100.9 loc=SG warp=off'),
            traced('claude', 'claude.ai', 'ip=203.0.113.1 loc=JP warp=off'),
        ]);
        expect(s.region).toBe('JP');
        expect(s.others).toEqual([]);
        expect(s.varied).toEqual(['SG']);
    });

    it('a region copied from a result\'s own trace is not a route of its own', () => {
        // As the checks return them: the trace country is also the result's region.
        /** @param {string} id @param {string} host @param {string} loc @param {string} ip */
        const traced = (id, host, loc, ip) => /** @type {any} */ ({ id, verdict: 'available', basis: 'official_list', region: loc, reason: null, evidence: [{ request: `GET ${host}/cdn-cgi/trace`, observed: `ip=${ip} loc=${loc} warp=off` }] });
        const s = exitSummary([
            traced('openai_api', 'api.openai.com', 'JP', '203.0.113.1'),
            traced('codex', 'api.openai.com', 'SG', '198.51.100.9'),
            traced('chatgpt', 'chatgpt.com', 'JP', '203.0.113.1'),
            traced('claude', 'claude.ai', 'JP', '203.0.113.1'),
        ]);
        expect(s.region).toBe('JP');
        expect(s.others).toEqual([]);
        expect(s.varied).toEqual(['SG']);
        // A service's own reading that differs from its trace is still a route.
        const own = exitSummary([
            traced('chatgpt', 'chatgpt.com', 'JP', '203.0.113.1'),
            { .../** @type {any} */ (traced('gemini', 'gemini.google.com', 'JP', '203.0.113.1')), region: 'US' },
        ]);
        expect(own.others).toEqual(['US']);
    });

    it('counts one trace host once, however many services read it', () => {
        /** @param {string} id @param {string} host @param {string} observed */
        const traced = (id, host, observed) => /** @type {any} */ ({ id, verdict: 'available', basis: 'official_list', region: null, reason: null, evidence: [{ request: `GET ${host}/cdn-cgi/trace`, observed }] });
        const sg = 'ip=198.51.100.9 loc=SG warp=off';
        const s = exitSummary([
            traced('openai_api', 'api.openai.com', sg),
            traced('codex', 'api.openai.com', sg),
            traced('github_copilot', 'api.openai.com', sg),
            traced('cursor', 'api.openai.com', sg),
            traced('chatgpt', 'chatgpt.com', 'ip=203.0.113.1 loc=JP warp=off'),
            traced('claude', 'claude.ai', 'ip=203.0.113.1 loc=JP warp=off'),
        ]);
        expect(s).toEqual({ region: 'JP', ip: '203.0.113.1', others: ['SG'], varied: [] });
    });

    it('a shared host given different addresses still votes once', () => {
        /** @param {string} id @param {string} host @param {string} observed */
        const traced = (id, host, observed) => /** @type {any} */ ({ id, verdict: 'available', basis: 'official_list', region: null, reason: null, evidence: [{ request: `GET ${host}/cdn-cgi/trace`, observed }] });
        const s = exitSummary([
            traced('openai_api', 'api.openai.com', 'ip=198.51.100.9 loc=SG warp=off'),
            traced('codex', 'api.openai.com', 'ip=198.51.100.10 loc=SG warp=off'),
            traced('chatgpt', 'chatgpt.com', 'ip=203.0.113.1 loc=JP warp=off'),
            traced('claude', 'claude.ai', 'ip=203.0.113.1 loc=JP warp=off'),
        ]);
        expect(s.region).toBe('JP');
        expect(s.others).toEqual(['SG']);
    });
});
