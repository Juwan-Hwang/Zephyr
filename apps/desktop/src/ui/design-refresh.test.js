// @ts-check
import { describe, it, expect } from 'vitest';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const SRC = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const ROOT = path.resolve(SRC, '../../..');
const read = (/** @type {string} */ rel) => fs.readFileSync(path.join(SRC, rel), 'utf8');
const readRoot = (/** @type {string} */ rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8');

describe('proxy card meta line', () => {
    it('shows protocol · transport layer (TRANSPORT_MAP), not the proxy.udp capability', () => {
        const src = read('ui/proxies.js');
        expect(src).toMatch(/return transport === '-' \? abbr : `\$\{abbr\} · \$\{transport\}`/);
        expect(src).toMatch(/metaText\.textContent = proxyMetaLabel\(proxy, groupNow\)/);
        expect(src).toMatch(/meta\.textContent = proxyMetaLabel\(proxy, groupNow\)/);
        expect(src).not.toMatch(/`\$\{abbr\} · UDP`/);
        expect(src).toMatch(/'HYSTERIA2': 'QUIC'/);
    });

    it('never guesses TCP for unknown types and has no transport for non-proxy types', () => {
        const src = read('ui/proxies.js');
        expect(src).toMatch(/TRANSPORT_MAP\[upperType\] \|\| '-'/);
        for (const t of ['REJECTDROP', 'DNS', 'SMART']) {
            expect(src).toMatch(new RegExp(`'${t}': '-'`));
        }
        for (const t of ['MIERU', 'MASQUE', 'SUDOKU', 'TRUSTTUNNEL']) {
            expect(src).toMatch(new RegExp(`PROTOCOL_ABBR[\\s\\S]*'${t}':`));
        }
    });
});

describe('motion tokens', () => {
    const vars = () => readRoot('packages/tokens/build/css/variables.css');
    /** @param {string} v */
    const ms = (v) => (v.endsWith('ms') ? parseFloat(v) : parseFloat(v) * 1000);
    /** @param {string} name */
    const get = (name) => {
        const m = vars().match(new RegExp(`--zephyr-time-${name}:\\s*([^;]+);`));
        return m ? m[1].trim() : '';
    };

    it('durations are named in ascending order (micro < standard < slow)', () => {
        expect(ms(get('micro'))).toBeLessThan(ms(get('standard')));
        expect(ms(get('standard'))).toBeLessThan(ms(get('slow')));
        expect(vars()).not.toMatch(/--zephyr-time-fast/);
        expect(vars()).not.toMatch(/--zephyr-transition-fast/);
    });

    it('committed token build is in sync with the token sources', () => {
        const prim = JSON.parse(readRoot('packages/tokens/src/primitive.json'));
        for (const [k, v] of Object.entries(prim.time)) {
            expect(get(k), `time.${k}`).toBe(/** @type {{value: string}} */ (v).value);
        }
    });

    // src/tokens-variables.css is a gitignored build:css output; only compare when present.
    it.skipIf(!fs.existsSync(path.join(SRC, 'tokens-variables.css')))('desktop copy of the token build matches packages/tokens', () => {
        expect(read('tokens-variables.css')).toBe(vars());
    });

    it('desktop motion scale reads from the shared tokens, no stale names', () => {
        const css = read('styles.css');
        expect(css).toMatch(/--motion-slow:\s*var\(--zephyr-time-slow\)/);
        const all = [css, read('index.html')].join('\n');
        expect(all).not.toMatch(/--zephyr-time-fast|--zephyr-transition-fast|--zephyr-easing-smooth|--zephyr-easing-ease-in\)/);
    });
});

describe('subscription expiry text', () => {
    it('darkens the light theme\'s warning ink so the small text stays readable', () => {
        const css = read('styles.css');
        expect(css).toMatch(/html:not\(\.dark\) \.sub-expiry\[data-tone="warning"\] \{ color: color-mix\(in srgb, var\(--zephyr-color-warning\) 62%, #000\); \}/);
    });

    it('lightens the dark theme\'s danger ink so the small text stays readable', () => {
        const css = read('styles.css');
        expect(css).toMatch(/html\.dark \.sub-expiry\[data-tone="danger"\] \{ color: #f87171; \}/);
    });
});

describe('Windows country-flag font', () => {
    it('ships the woff2 and scopes it to regional indicators / flag tags', () => {
        expect(fs.existsSync(path.join(SRC, 'fonts/ZephyrCountryFlags.woff2'))).toBe(true);
        const css = read('styles.css');
        expect(css).toMatch(/font-family: "Zephyr Country Flags";/);
        expect(css).toMatch(/unicode-range: U\+1F1E6-1F1FF, U\+1F3F4, U\+E0062-E007F;/);
        expect(css).toMatch(/--font-sans: "Zephyr Country Flags",/);
    });

    it('CSP lets the app load its own fonts', () => {
        const conf = JSON.parse(fs.readFileSync(path.join(SRC, '../src-tauri/tauri.conf.json'), 'utf8'));
        const csp = String(conf.app.security.csp);
        // font-src wins when present; default-src only applies without it.
        const src = csp.match(/(?:^|;)\s*font-src\s+([^;]*)/)?.[1] ?? csp.match(/(?:^|;)\s*default-src\s+([^;]*)/)?.[1] ?? '';
        expect(src).toMatch(/(?:^|\s)'self'(?:\s|$)/);
    });

    it('NOTICE credits Catrinity Flags under the OFL', () => {
        const notice = readRoot('NOTICE');
        expect(notice).toMatch(/Catrinity Flags/);
        expect(notice).toMatch(/SIL OPEN FONT LICENSE Version 1\.1/);
    });
});

describe('page enter transition', () => {
    it('does not transform a page while a fixed overlay inside it is open', () => {
        const css = read('styles.css');
        const fade = css.match(/@keyframes page-enter-fade \{([\s\S]*?)\n\}/);
        expect(fade).toBeTruthy();
        expect(fade?.[1]).not.toMatch(/transform/);
        expect(css).toMatch(/\[data-page\]\.page-enter:has\(\.fixed:not\(\.hidden\)\) \{\s*animation-name: page-enter-fade;/);
        expect(read('index.html')).toMatch(/id="plugin-panel" class="hidden fixed /);
    });
});

describe('node card latency slot', () => {
    it('never leaves a hidden per-node button fading out on top of the latency value', () => {
        const css = read('styles.css');
        // Taken out of the flow, the hidden re-test / download buttons sit at the
        // start of the latency slot: they must be invisible at once, not after a fade.
        const rule = css.match(/\.glass-card:not\(:hover\):not\(:focus-within\) \.node-retest-btn:not\(\.is-spinning\):not\(:focus-visible\) \{([^}]*)\}/);
        expect(rule).toBeTruthy();
        expect(rule?.[1]).toMatch(/position: absolute;/);
        expect(rule?.[1]).toMatch(/visibility: hidden;/);
        expect(rule?.[1]).toMatch(/transition: none;/);
    });

    it('centres dot, protocol, both buttons and latency on one fixed line', () => {
        const src = read('ui/proxies.js');
        const css = read('styles.css');
        expect(src).toMatch(/bottom\.className = 'node-card-foot flex items-center /);
        expect(src).toMatch(/right\.className = 'node-card-actions flex items-center /);
        expect(src).not.toMatch(/(bottom|right)\.className = '[^']*items-end/);
        // A fixed line height: the row does not grow when the buttons enter the flow.
        expect(css).toMatch(/\.node-card-foot \{ height: 20px; margin-bottom: -2px; \}/);
        expect(css).toMatch(/\.node-card-actions > \[id\^="latency-"\] \{ display: inline-flex; align-items: center; justify-content: flex-end; min-width: 4\.5ch; height: 100%; \}/);
    });

    it('labels the download test switch like its neighbours', () => {
        expect(read('index.html')).toMatch(/id="setting-speed-test-enabled" aria-labelledby="setting-speed-test-enabled-title" aria-describedby="setting-speed-test-enabled-desc"/);
    });
});

describe('dark glass cards', () => {
    const css = () => read('styles.css');

    it('draws in-page glass cards without backdrop-filter in the dark theme, overlays keep it', () => {
        const m = css().match(/html\.dark \.glass-card:not\(([^)]*)\)\s*\{([^}]*)\}/);
        expect(m).not.toBeNull();
        const [, excluded, body] = /** @type {RegExpMatchArray} */ (m);
        expect(body).toMatch(/(^|[^-])backdrop-filter:\s*none/);
        expect(body).toMatch(/-webkit-backdrop-filter:\s*none/);
        for (const overlay of ['.fixed', '.fixed .glass-card', '[role="dialog"]', '.toast', '.core-error-card.is-floating']) {
            expect(excluded).toContain(overlay);
        }
    });

    it('keeps the traffic card figures: the stats row under the chart does not shrink', () => {
        expect(css()).toMatch(/\.dz-chart-meta \{[^}]*flex-shrink:\s*0/);
    });
});

/**
 * Drops Rust comments (and, unless keepStrings, string literal contents) so the
 * source checks below only see code: a comment or a log message in the callback
 * must not change what the test reads.
 * @param {string} src
 * @param {boolean} [keepStrings]
 */
function rustCode(src, keepStrings = false) {
    let out = '';
    for (let i = 0; i < src.length; i++) {
        if (src.startsWith('//', i)) {
            while (i < src.length && src[i] !== '\n') i++;
            out += '\n';
        } else if (src.startsWith('/*', i)) {
            const end = src.indexOf('*/', i + 2);
            i = end < 0 ? src.length : end + 1;
            out += ' ';
        } else if (src[i] === '"') {
            let j = i + 1;
            while (j < src.length && src[j] !== '"') j += src[j] === '\\' ? 2 : 1;
            out += keepStrings ? src.slice(i, j + 1) : '""';
            i = j;
        } else {
            out += src[i];
        }
    }
    return out;
}

describe('main window recreated from lightweight mode', () => {
    it('is built from the same tauri.conf.json window definition as the first window', () => {
        const conf = JSON.parse(fs.readFileSync(path.join(SRC, '../src-tauri/tauri.conf.json'), 'utf8'));
        const main = conf.app.windows.find((/** @type {{ label: string }} */ w) => w.label === 'main');
        // Without this Windows draws a square 1px frame and shadow around the rounded window.
        expect(main.shadow).toBe(false);
        expect(main.transparent).toBe(true);
        const lib = fs.readFileSync(path.join(SRC, '../src-tauri/src/lib.rs'), 'utf8');
        const body = rustCode(lib.match(/pub\(crate\) fn recreate_main_window\([\s\S]*?\n\}\n/)?.[0] ?? '');
        // The settings read from tauri.conf.json must be the ones handed to the builder.
        const cfgVar = body.match(/let (\w+) = main_window_config\(app\);/)?.[1];
        expect(cfgVar).toBeTruthy();
        expect(body).toContain(`WebviewWindowBuilder::from_config(app, &${cfgVar})?`);
        expect(body.match(/let \w+ = main_window_config\(app\);/g)).toHaveLength(1);
        expect(body).not.toMatch(/WebviewWindowBuilder::new\(/);
        // Nothing in the builder chain may override the configured window settings
        // (a later `.shadow(true)` would bring the frame back): only the page-load hook is added.
        // The chain is read at bracket depth 0 so line breaks and the hook's own body do not matter.
        const builderVar = body.match(/let (\w+) = tauri::WebviewWindowBuilder::from_config\(/)?.[1];
        expect(builderVar).toBeTruthy();
        const start = body.indexOf('WebviewWindowBuilder::from_config(');
        const chained = [];
        for (let i = start, depth = 0; i < body.length; i++) {
            const ch = body[i];
            if (ch === '(' || ch === '{' || ch === '[') depth++;
            else if (ch === ')' || ch === '}' || ch === ']') depth--;
            else if (depth === 0 && ch === ';') break;
            else if (depth === 0 && ch === '.') chained.push(body.slice(i + 1).match(/^\s*(\w+)/)?.[1]);
        }
        expect(chained).toEqual(['on_page_load']);
        // The window is built from that builder as is.
        expect(body).toMatch(new RegExp(`let \\w+ = ${builderVar}\\s*\\.\\s*build\\(\\)\\?;`));
        expect(body.match(new RegExp(`\\b${builderVar}\\b`, 'g'))).toHaveLength(2);
        expect(body).not.toMatch(/\.\s*(set_)?shadow\(/);
        const helper = rustCode(lib.match(/fn main_window_config\([\s\S]*?\n\}\n/)?.[0] ?? '', true);
        expect(helper).toMatch(/\.find\(\|(\w+)\| \1\.label == "main"\)/);
        expect(helper).toMatch(/shadow: false,/);
        // The configured definition is handed on untouched apart from starting hidden.
        const helperVar = helper.match(/let mut (\w+) = app/)?.[1];
        expect(helperVar).toBeTruthy();
        const assigned = [...helper.matchAll(new RegExp(`^\\s*${helperVar}\\.(\\w+)\\s*=`, 'gm'))].map((m) => m[1]);
        expect(assigned).toEqual(['visible']);
        // ...and is returned as is, not rebuilt with other fields (`WindowConfig { shadow: true, ..config }`).
        expect(helper).toMatch(new RegExp(`\\n\\s*${helperVar}\\.visible = false;\\s*\\n\\s*${helperVar}\\s*\\n\\}\\n$`));
        expect(helper.slice(helper.indexOf('{\n')).match(/WindowConfig \{/g)).toHaveLength(1);
        expect(helper).not.toMatch(/shadow:\s*true/);
    });
});
