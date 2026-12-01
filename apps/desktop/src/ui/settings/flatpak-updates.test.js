// @ts-check
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, it, expect, beforeEach } from 'vitest';
import { applyFlatpakUpdateUi } from './flatpak-updates.js';
import { translations } from '../../i18n.js';

const here = path.dirname(fileURLToPath(import.meta.url));
const read = (/** @type {string} */ rel) => fs.readFileSync(path.resolve(here, rel), 'utf8');

/** The About section's update rows, as index.html builds them. */
function mountAboutRows() {
    document.body.innerHTML = `
        <div>
            <button id="check-update-btn" class="row-action" data-i18n="checkUpdate">Check for Updates</button>
            <span id="flatpak-update-pill" class="update-source-pill" hidden><span data-i18n="updatedByFlathub">Updated by Flathub</span></span>
        </div>
        <div id="row-client-update">
            <p id="setting-auto-update-client-desc" data-i18n="autoUpdateClientDesc">On startup</p>
            <input type="checkbox" id="setting-auto-update-client" checked>
        </div>`;
}

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));

describe('Flatpak build: About section update controls (#1449)', () => {
    beforeEach(mountAboutRows);

    it('swaps "Check for Updates" for the Flathub pill', () => {
        applyFlatpakUpdateUi();
        expect($('check-update-btn').hidden).toBe(false);
        expect($('flatpak-update-pill').hidden).toBe(false);
    });

    it('turns the client auto-check off, disables and dims it, and points to the software center', () => {
        applyFlatpakUpdateUi();
        const toggle = /** @type {HTMLInputElement} */ ($('setting-auto-update-client'));
        expect(toggle.checked).toBe(false);
        expect(toggle.disabled).toBe(true);
        expect($('row-client-update').classList.contains('is-disabled')).toBe(true);
        const desc = $('setting-auto-update-client-desc');
        expect(desc.dataset.i18n).toBe('autoUpdateClientFlatpakDesc');
        expect(desc.textContent).toBe(translations.en.autoUpdateClientFlatpakDesc);
    });

    it('is idempotent and tolerates missing rows', () => {
        applyFlatpakUpdateUi();
        applyFlatpakUpdateUi();
        expect($('flatpak-update-pill').hidden).toBe(false);
        document.body.innerHTML = '';
        expect(() => applyFlatpakUpdateUi()).not.toThrow();
    });

    it('leaves a non-Flatpak page alone (the pill starts hidden)', () => {
        expect($('check-update-btn').hidden).toBe(false);
        expect($('flatpak-update-pill').hidden).toBe(true);
    });
});

describe('Flatpak wiring', () => {
    it('index.html ships the pill hidden next to the button', () => {
        const html = read('../../index.html');
        expect(html).toMatch(/<span id="flatpak-update-pill" class="update-source-pill" hidden>/);
        expect(html).toContain('data-i18n="updatedByFlathub"');
    });

    it('every language carries both new strings', () => {
        for (const lang of ['en', 'zh', 'ja', 'ko', 'ru', 'es', 'fa', 'tk', 'my', 'ar', 'ur', 'sw', 'tr', 'vi']) {
            const table = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[lang]);
            expect(table, lang).toBeDefined();
            expect(table.updatedByFlathub, lang).toMatch(/Flathub/);
            expect(typeof table.autoUpdateClientFlatpakDesc, lang).toBe('string');
            expect(table.autoUpdateClientFlatpakDesc.length, lang).toBeGreaterThan(0);
        }
    });

    it('settings keeps the stored client auto-check preference in Flatpak builds', () => {
        const settings = read('../settings.js');
        const line = settings.split('\n').find((l) => l.includes('patch.auto_update_client'));
        expect(line).toContain('!isFlatpak');
        expect(settings).toMatch(/if \(isFlatpak\) applyFlatpakUpdateUi\(\);/);
    });

    it('the startup check skips the client in Flatpak builds', () => {
        const main = read('../../main.js');
        const body = main.slice(main.indexOf('async function hasClientUpdate'), main.indexOf('function scheduleAutoUpdateCheck'));
        expect(body).toContain('COMMANDS.GET_FLATPAK_MODE');
        expect(body.indexOf('GET_FLATPAK_MODE')).toBeLessThan(body.indexOf('GET_LATEST_CLIENT_VERSION'));
    });
});
