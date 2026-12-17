// @ts-check
/**
 * Contract between the `unlock_check` command and the UI.
 *
 * The fixture is the JSON shape `zephyr_unlock::CheckResult` serializes to;
 * the crate's own test (`serialized_shape_matches_the_contract_fixture` in
 * crates/unlock/src/lib.rs) checks the Rust side against the same file. A
 * field renamed or retyped on either side fails one of the two tests.
 */
import { describe, it, expect } from 'vitest';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { classify, proofOf, serviceSpec, SERVICES } from './model.js';
import { translations } from '../../i18n.js';

const here = path.dirname(fileURLToPath(import.meta.url));
const repo = path.resolve(here, '../../../../..');
const fixturePath = path.join(repo, 'crates/unlock/tests/fixtures/contract/check-results.json');
const rulesPath = path.join(repo, 'crates/unlock/src/rules.rs');
const specPaths = ['ai.rs', 'streaming.rs'].map((f) => path.join(repo, 'crates/unlock/src', f));

/** @type {import('./model.js').UnlockResult[]} */
const results = JSON.parse(fs.readFileSync(fixturePath, 'utf8'));
const byId = Object.fromEntries(results.map((r) => [r.id, r]));

const VERDICTS = ['available', 'restricted', 'partial', 'undetermined'];
const BASES = ['service_response', 'official_list', 'inferred', 'none'];
const SURFACES = ['web', 'app', 'api', 'cli', 'ide', 'stream'];
const VERIFICATIONS = ['verified', 'partial', 'list_only', 'unverified'];

describe('unlock_check contract', () => {
    it('carries every field the UI reads, with the serialized types', () => {
        expect(results.length).toBeGreaterThan(0);
        for (const r of results) {
            expect(typeof r.id).toBe('string');
            expect(typeof r.name).toBe('string');
            expect(['ai', 'streaming']).toContain(r.category);
            expect(SURFACES).toContain(r.surface);
            expect(VERDICTS).toContain(r.verdict);
            expect(BASES).toContain(r.basis);
            expect(r.region === null || (typeof r.region === 'string' && /^[A-Z]{2}$/.test(r.region))).toBe(true);
            expect(r.reason === null || typeof r.reason === 'string').toBe(true);
            expect(r.note === null || typeof r.note === 'string').toBe(true);
            expect(r.note_key === null || typeof r.note_key === 'string').toBe(true);
            expect(Array.isArray(r.evidence)).toBe(true);
            for (const e of r.evidence) {
                expect(Object.keys(e).sort()).toEqual(['observed', 'request']);
                expect(typeof e.request).toBe('string');
                expect(typeof e.observed).toBe('string');
            }
            expect(Number.isInteger(r.elapsed_ms)).toBe(true);
            expect(VERIFICATIONS).toContain(r.verification);
            expect(r.verified_at).toMatch(/^\d{4}-\d{2}-\d{2}$/);
            expect(typeof r.rule_stale).toBe('boolean');
        }
    });

    it('names only services the UI knows', () => {
        for (const r of results) expect(serviceSpec(r.id), r.id).toBeTruthy();
    });

    it('lists the same services as the crate', () => {
        // Every `spec!("id", …)` in the crate's catalogue has a row in the UI,
        // and the UI has no row the crate cannot check.
        // A registration commented out is not in the catalogue: whole-line
        // comments are dropped before reading.
        const sources = specPaths.map((p) => fs.readFileSync(p, 'utf8').replace(/^\s*\/\/.*$/gm, ''));
        const crate = sources.flatMap((src) => [...src.matchAll(/\bspec!\s*\(\s*"([a-z_]+)"/g)].map((m) => m[1]));
        // Every invocation is read, however it is formatted: one this
        // cannot read fails here instead of being skipped.
        const invocations = sources.reduce((n, src) => n + [...src.matchAll(/\bspec!\s*\(/g)].length, 0);
        expect(crate.length).toBe(invocations);
        expect(crate.length).toBeGreaterThan(20);
        expect([...crate].sort()).toEqual(SERVICES.map((s) => s.id).sort());
    });

    it('classifies each fixture result into the expected outcome', () => {
        expect(classify(byId.openai_api)).toEqual({ outcome: 'ok', limited: false, pendingKind: null });
        expect(classify(byId.claude)).toEqual({ outcome: 'denied', limited: false, pendingKind: null });
        expect(classify(byId.netflix)).toEqual({ outcome: 'originals', limited: false, pendingKind: null });
        expect(classify(byId.codex)).toEqual({ outcome: 'ok', limited: false, pendingKind: null });
        expect(classify(byId.gemini)).toEqual({ outcome: 'pending', limited: false, pendingKind: 'challenge' });
    });

    it('reads the proof from basis and verification', () => {
        expect(proofOf(byId.openai_api)).toBe('verified');
        expect(proofOf(byId.claude)).toBe('verified');
        expect(proofOf(byId.netflix)).toBe('verified');
        expect(proofOf(byId.codex)).toBe('unverified');
        expect(proofOf(byId.gemini)).toBe('none');
    });

    it('marks a stale rule only through rule_stale', () => {
        expect(byId.codex.rule_stale).toBe(true);
        expect(results.filter((r) => r.rule_stale).map((r) => r.id)).toEqual(['codex']);
    });

    it('translates every note key the crate can attach, in every language', () => {
        // Comments are dropped first (block, then line comments that start a
        // line or follow code), so a key read below may sit after one.
        const src = fs.readFileSync(rulesPath, 'utf8')
            .replace(/\/\*[\s\S]*?\*\//g, ' ')
            .replace(/(^|[^:"])\/\/[^\n]*/gm, '$1');
        // Every invocation is counted, however it is formatted; one whose key
        // this cannot read fails here instead of being silently skipped.
        const invocations = [...src.matchAll(/\bnote!\s*\(/g)].length;
        const keys = [...src.matchAll(/\bnote!\s*\(\s*[A-Z_][A-Z0-9_]*\s*,\s*"([a-z_]+)"/g)].map((m) => m[1]);
        expect(keys.length).toBe(invocations);
        expect(keys.length).toBeGreaterThan(10);
        for (const r of results) if (r.note_key) expect(keys).toContain(r.note_key);
        for (const [lang, dict] of Object.entries(translations)) {
            for (const k of keys) {
                const v = /** @type {Record<string, unknown>} */ (dict)[`unlockNote_${k}`];
                expect(typeof v === 'string' && v.length > 0, `${lang}: unlockNote_${k}`).toBe(true);
            }
        }
    });
});
