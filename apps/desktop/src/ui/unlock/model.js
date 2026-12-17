// @ts-check
/**
 * Unlock check: the services the backend checks (crates/unlock; the same
 * ids as its `catalog()`, ordered here by the on-screen groups), how they are
 * grouped on screen, and how a backend verdict maps to the four outcomes the
 * UI shows.
 *
 * Four outcomes, nothing else:
 *   ok        – the service lets this exit in (with the region it reported)
 *   denied    – the service refused it (in its own words, or the exit's
 *               country is not on its official list: `basis` says which)
 *   originals – Netflix: only Netflix originals are watchable
 *   pending   – no verdict could be read (challenge, WAF, timeout, network);
 *               this is NOT "unsupported"
 *
 * Pure functions only: no DOM, no IPC, so the mapping is easy to test.
 *
 * @module ui/unlock/model
 */

/**
 * @typedef {'available' | 'restricted' | 'partial' | 'undetermined'} Verdict
 * @typedef {'service_response' | 'official_list' | 'inferred' | 'none'} Basis
 * @typedef {'web' | 'app' | 'api' | 'cli' | 'ide' | 'stream'} Surface
 * @typedef {{ request: string, observed: string }} Evidence
 * @typedef {{
 *   id: string, name: string, category: 'ai' | 'streaming', surface: Surface,
 *   verdict: Verdict, basis: Basis, region: string | null, reason: string | null,
 *   note: string | null, note_key: string | null, evidence: Evidence[], elapsed_ms: number,
 *   verification: Verification, verified_at: string, rule_stale: boolean,
 * }} UnlockResult
 * @typedef {'verified' | 'partial' | 'list_only' | 'unverified'} Verification
 * @typedef {'ok' | 'denied' | 'originals' | 'pending'} Outcome
 * @typedef {'challenge' | 'timeout' | 'network' | 'busy' | 'unrecognised' | 'no_region' | 'datacenter'} PendingKind
 * @typedef {'verified' | 'partial' | 'list' | 'unverified' | 'none'} Proof
 * @typedef {'chat' | 'dev' | 'stream'} GroupId
 * @typedef {'glyph' | 'padded' | 'wide' | 'tile' | 'bare'} LogoFit
 * @typedef {{ light: string, dark: string, fit: LogoFit }} LogoSpec
 * @typedef {{ id: string, name: string, nameKey?: string, provider: string, surface: Surface, group: GroupId, mark: string, hue: number, logo: LogoSpec }} ServiceSpec
 */

/**
 * `mark`/`hue` draw the lettered fallback shown when a logo cannot load.
 * `logo` names the official artwork in ui/unlock/logos/ (sources and terms in
 * logos/SOURCES.md) for the light and the dark theme: brands that publish a
 * black and a white version get both, colour marks readable on either theme
 * use one file. `fit`: glyph sits inside the plate, padded is artwork with its
 * own disc or margin drawn larger to match, wide is a wordmark given
 * the plate's full width, tile is an app icon that fills the plate, bare drops
 * the plate for brands whose rules forbid putting the mark in a container
 * (Netflix's N symbol).
 */
/** @type {ReadonlyArray<ServiceSpec>} */
export const SERVICES = Object.freeze([
    { id: 'chatgpt', name: 'ChatGPT', provider: 'OpenAI', surface: 'web', group: 'chat', mark: 'G', hue: 160, logo: { light: 'chatgpt-light.svg', dark: 'chatgpt-dark.svg', fit: 'glyph' } },
    { id: 'chatgpt_ios', name: 'ChatGPT iOS', provider: 'OpenAI', surface: 'app', group: 'chat', mark: 'G', hue: 160, logo: { light: 'chatgpt-light.svg', dark: 'chatgpt-dark.svg', fit: 'glyph' } },
    { id: 'openai_api', name: 'OpenAI API', provider: 'OpenAI', surface: 'api', group: 'chat', mark: 'O', hue: 160, logo: { light: 'openai-light.svg', dark: 'openai-dark.svg', fit: 'padded' } },
    { id: 'claude', name: 'Claude', provider: 'Anthropic', surface: 'web', group: 'chat', mark: 'C', hue: 22, logo: { light: 'claude.svg', dark: 'claude.svg', fit: 'glyph' } },
    { id: 'anthropic_api', name: 'Claude API', provider: 'Anthropic', surface: 'api', group: 'chat', mark: 'A', hue: 22, logo: { light: 'anthropic-light.svg', dark: 'anthropic-dark.svg', fit: 'wide' } },
    { id: 'gemini', name: 'Gemini', provider: 'Google', surface: 'web', group: 'chat', mark: 'G', hue: 220, logo: { light: 'gemini.svg', dark: 'gemini.svg', fit: 'glyph' } },
    { id: 'gemini_api', name: 'Gemini API / AI Studio', provider: 'Google', surface: 'api', group: 'chat', mark: 'G', hue: 220, logo: { light: 'ai-studio.png', dark: 'ai-studio.png', fit: 'glyph' } },
    { id: 'copilot', name: 'Microsoft Copilot', provider: 'Microsoft', surface: 'web', group: 'chat', mark: 'M', hue: 200, logo: { light: 'copilot.png', dark: 'copilot.png', fit: 'padded' } },
    { id: 'grok', name: 'Grok', provider: 'xAI', surface: 'web', group: 'chat', mark: 'X', hue: 250, logo: { light: 'grok-light.svg', dark: 'grok-dark.svg', fit: 'glyph' } },
    { id: 'codex', name: 'Codex CLI', provider: 'OpenAI', surface: 'cli', group: 'dev', mark: 'Cx', hue: 160, logo: { light: 'openai-light.svg', dark: 'openai-dark.svg', fit: 'padded' } },
    { id: 'claude_code', name: 'Claude Code', provider: 'Anthropic', surface: 'cli', group: 'dev', mark: 'CC', hue: 22, logo: { light: 'claude-code.png', dark: 'claude-code.png', fit: 'tile' } },
    { id: 'antigravity', name: 'Google Antigravity', provider: 'Google', surface: 'ide', group: 'dev', mark: 'Ag', hue: 220, logo: { light: 'antigravity-light.svg', dark: 'antigravity-dark.svg', fit: 'padded' } },
    { id: 'github_copilot', name: 'GitHub Copilot', provider: 'GitHub', surface: 'ide', group: 'dev', mark: 'GH', hue: 270, logo: { light: 'github-light.svg', dark: 'github-dark.svg', fit: 'glyph' } },
    { id: 'windsurf', name: 'Windsurf', provider: 'Cognition', surface: 'ide', group: 'dev', mark: 'W', hue: 185, logo: { light: 'windsurf-light.svg', dark: 'windsurf-dark.svg', fit: 'glyph' } },
    { id: 'cursor', name: 'Cursor', provider: 'Anysphere', surface: 'ide', group: 'dev', mark: 'Cu', hue: 0, logo: { light: 'cursor-light.svg', dark: 'cursor-dark.svg', fit: 'glyph' } },
    { id: 'netflix', name: 'Netflix', provider: 'Netflix', surface: 'stream', group: 'stream', mark: 'N', hue: 355, logo: { light: 'netflix.svg', dark: 'netflix.svg', fit: 'bare' } },
    { id: 'disney', name: 'Disney+', provider: 'Disney', surface: 'stream', group: 'stream', mark: 'D+', hue: 230, logo: { light: 'disney-plus.png', dark: 'disney-plus.png', fit: 'tile' } },
    { id: 'youtube_premium', name: 'YouTube Premium', provider: 'Google', surface: 'stream', group: 'stream', mark: 'YT', hue: 0, logo: { light: 'youtube.svg', dark: 'youtube.svg', fit: 'glyph' } },
    { id: 'prime_video', name: 'Prime Video', provider: 'Amazon', surface: 'stream', group: 'stream', mark: 'PV', hue: 200, logo: { light: 'prime-video.png', dark: 'prime-video.png', fit: 'tile' } },
    { id: 'tiktok', name: 'TikTok', provider: 'ByteDance', surface: 'stream', group: 'stream', mark: 'Tk', hue: 330, logo: { light: 'tiktok-light.svg', dark: 'tiktok-dark.svg', fit: 'glyph' } },
    { id: 'bbc_iplayer', name: 'BBC iPlayer', provider: 'BBC', surface: 'stream', group: 'stream', mark: 'BBC', hue: 320, logo: { light: 'bbc-iplayer.svg', dark: 'bbc-iplayer.svg', fit: 'glyph' } },
    { id: 'abema', name: 'Abema', provider: 'AbemaTV', surface: 'stream', group: 'stream', mark: 'Ab', hue: 140, logo: { light: 'abema-light.svg', dark: 'abema-dark.svg', fit: 'wide' } },
    { id: 'bilibili_hmt', name: 'Bilibili HK/MO/TW', nameKey: 'unlockSvcBilibiliHmt', provider: 'bilibili', surface: 'stream', group: 'stream', mark: 'B', hue: 195, logo: { light: 'bilibili.svg', dark: 'bilibili.svg', fit: 'glyph' } },
    { id: 'bilibili_tw', name: 'Bilibili Taiwan', nameKey: 'unlockSvcBilibiliTw', provider: 'bilibili', surface: 'stream', group: 'stream', mark: 'B', hue: 195, logo: { light: 'bilibili.svg', dark: 'bilibili.svg', fit: 'glyph' } },
    { id: 'bahamut', name: '巴哈姆特動畫瘋', provider: 'Gamer', surface: 'stream', group: 'stream', mark: '巴', hue: 205, logo: { light: 'bahamut.png', dark: 'bahamut.png', fit: 'tile' } },
    { id: 'viu', name: 'Viu', provider: 'PCCW', surface: 'stream', group: 'stream', mark: 'V', hue: 45, logo: { light: 'viu.png', dark: 'viu.png', fit: 'glyph' } },
]);

/** Display order of the groups and their i18n keys. */
export const GROUPS = /** @type {const} */ ([
    { id: 'chat', key: 'unlockGroupChat', hint: 'unlockGroupChatHint' },
    { id: 'dev', key: 'unlockGroupDev', hint: 'unlockGroupDevHint' },
    { id: 'stream', key: 'unlockGroupStream', hint: 'unlockGroupStreamHint' },
]);

/** Outcomes in the order the summary and filters show them. */
export const OUTCOMES = /** @type {const} */ (['ok', 'denied', 'originals', 'pending']);

/** How many checks run at once inside one node (matches the crate's MAX_IN_FLIGHT). */
export const MAX_IN_FLIGHT = 6;

const BY_ID = new Map(SERVICES.map((s) => [s.id, s]));

/** @param {string} id @returns {ServiceSpec | undefined} */
export function serviceSpec(id) {
    return BY_ID.get(id);
}

/** @param {GroupId} group */
export function servicesIn(group) {
    return SERVICES.filter((s) => s.group === group);
}

/**
 * Map one backend result to what the UI shows.
 *
 * `partial` has three meanings in the crate: Netflix originals only (its own
 * outcome), a network the edge classes as a data centre with the effect on the
 * app unverified (pending: nothing was refused), and a service that lets the
 * network in with a narrower offer (Cursor without some model vendors, Abema's
 * overseas catalogue, Gemini for Workspace only in CN): available, with the
 * limit shown next to it.
 *
 * @param {UnlockResult} r
 * @returns {{ outcome: Outcome, limited: boolean, pendingKind: PendingKind | null }}
 */
export function classify(r) {
    switch (r.verdict) {
        case 'available':
            return { outcome: 'ok', limited: false, pendingKind: null };
        case 'restricted':
            return { outcome: 'denied', limited: false, pendingKind: null };
        case 'partial':
            if (r.reason === 'originals_only') return { outcome: 'originals', limited: false, pendingKind: null };
            if (r.reason?.startsWith('ip_type:')) return { outcome: 'pending', limited: false, pendingKind: 'datacenter' };
            return { outcome: 'ok', limited: true, pendingKind: null };
        default:
            return { outcome: 'pending', limited: false, pendingKind: pendingKind(r.reason) };
    }
}

/**
 * Why no verdict was read, from the crate's reason text.
 * @param {string | null | undefined} reason
 * @returns {PendingKind}
 */
export function pendingKind(reason) {
    const s = (reason || '').toLowerCase();
    if (/challenge|captcha|google_sorry|\bwaf\b|驗證|验证|just a moment/.test(s)) return 'challenge';
    if (/timeout|timed out/.test(s)) return 'timeout';
    // A rate limit or a server error: the service answered, just not now.
    if (/\b429\b|rate limit|\b5\d\d server error/.test(s)) return 'busy';
    if (/connect|error sending|tls|reset|eof|dns|unreachable/.test(s)) return 'network';
    if (/no region|no google country/.test(s)) return 'no_region';
    return 'unrecognised';
}

/**
 * How firm a verdict is: the service's own answer from a rule confirmed on
 * both sides (verified) or on one side only (partial: a rule the crate marks
 * partial, or a list-only rule's direct refusal), its edge country against its
 * published list, or derived from another signal / a rule the crate marks
 * unverified.
 * @param {UnlockResult} r
 * @returns {Proof}
 */
export function proofOf(r) {
    if (r.basis === 'none') return 'none';
    if (r.basis === 'inferred' || r.verification === 'unverified') return 'unverified';
    // A rule seen on one side only stays partial whatever the verdict read
    // (the list basis still shows on its own line).
    if (r.verification === 'partial') return 'partial';
    if (r.basis === 'official_list') return 'list';
    // A list-only rule's direct refusal is the service's own answer, but its
    // allowed side was never captured: never "verified".
    if (r.verification === 'list_only') return 'partial';
    return 'verified';
}

/** The trace request the crate records (`GET <host>/cdn-cgi/trace`). */
const TRACE_REQUEST = /^GET \S+\/cdn-cgi\/trace$/;

/** Checks whose region is not where the caller's exit is. */
const NOT_EXIT_REGIONS = new Set(['tiktok', 'bbc_iplayer', 'bahamut']);

/**
 * Exit summary from the evidence: the country most services' edges reported
 * (Cloudflare trace `loc=`; only when no trace answered at all, the region
 * most services read by themselves, with no address), the address they saw there (read from the same
 * trace lines, so the two always belong together), the other regions some
 * services were routed to (`others`: a host that only ever answered from
 * another region, or a region a service read by itself, not one copied from
 * its own trace; providers that split traffic per domain), and the other exits seen on a host that also answered from
 * the main region (`varied`: an exit that changed or rotates, not a route
 * per domain). One
 * trace host counts once however many services read it (and whatever
 * addresses they were given there), so a host several services share cannot
 * outvote the others.
 * @param {UnlockResult[]} results
 * @returns {{ region: string | null, ip: string | null, others: string[], varied: string[] }}
 */
export function exitSummary(results) {
    /** Every country each trace host answered from. @type {Map<string, Set<string>>} */
    const hostLocs = new Map();
    /** @type {Map<string, number>} */
    const locs = new Map();
    /** Addresses per trace country: `loc` → ip → count. @type {Map<string, Map<string, number>>} */
    const ipsAt = new Map();
    /** @type {Map<string, number>} */
    const regions = new Map();
    /**
     * Trace hosts already counted (by the request that read them) and the
     * country each voted for: one vote per host, its first answer standing
     * for it, even when separate services' reads of it came back from
     * different addresses.
     * @type {Map<string, string>}
     */
    const voted = new Map();
    /** Trace hosts whose address was counted. @type {Set<string>} */
    const addressed = new Set();
    /** Every trace country seen, voting or not, for the other regions. @type {Set<string>} */
    const seenLocs = new Set();
    for (const r of results) {
        // TikTok's store_region is a store field, not where the exit is; BBC
        // iPlayer (GB) and Bahamut (TW) name the only region they serve, not
        // one they read from the caller.
        const exitRegion = !NOT_EXIT_REGIONS.has(r.id);
        /** Countries this result's own traces read: a region copied from one is not the service's own reading. */
        const ownLocs = new Set();
        for (const e of r.evidence || []) {
            // Only a trace request reports the exit: a response body quoted
            // in other evidence may hold the same words.
            if (!TRACE_REQUEST.test(e.request || '')) continue;
            const loc = /(?:^|\s)loc=([A-Z]{2})\b/.exec(e.observed)?.[1];
            if (!loc) continue;
            ownLocs.add(loc);
            const ip = /(?:^|\s)ip=([0-9a-fA-F:.]+)/.exec(e.observed)?.[1];
            seenLocs.add(loc);
            const at = hostLocs.get(e.request) ?? new Set();
            at.add(loc);
            hostLocs.set(e.request, at);
            if (!voted.has(e.request)) {
                voted.set(e.request, loc);
                locs.set(loc, (locs.get(loc) || 0) + 1);
            }
            // One address per host, from its first trace that has one in the
            // country the host voted for (a later trace may carry the address
            // the first lacked), without a second vote.
            if (ip && !addressed.has(e.request) && voted.get(e.request) === loc) {
                addressed.add(e.request);
                const ips = ipsAt.get(loc) ?? new Map();
                ips.set(ip, (ips.get(ip) || 0) + 1);
                ipsAt.set(loc, ips);
            }
        }
        if (exitRegion && r.region && !ownLocs.has(r.region) && classify(r).outcome !== 'pending') regions.set(r.region, (regions.get(r.region) || 0) + 1);
    }
    const top = (/** @type {Map<string, number>} */ m) => [...m.entries()].sort((a, b) => b[1] - a[1])[0]?.[0] ?? null;
    const region = top(locs) || top(regions);
    // A region a service reported by itself that differs from the edge's, or
    // a host that never answered from the main region, is a per-domain route
    // (e.g. Google traffic sent to SG). A country seen only on hosts that
    // also answered from the main region is the exit changing, not a route.
    const routed = (/** @type {string} */ c) =>
        regions.has(c) || [...hostLocs.values()].some((at) => at.has(c) && !(region && at.has(region)));
    const candidates = [...new Set([...seenLocs, ...regions.keys()])].filter((c) => c !== region);
    const others = candidates.filter(routed);
    const varied = candidates.filter((c) => !routed(c));
    const ip = region ? top(ipsAt.get(region) ?? new Map()) : null;
    return { region, ip, others, varied };
}

/**
 * Counts per outcome.
 * @param {Iterable<UnlockResult>} results
 * @returns {Record<Outcome, number>}
 */
export function countOutcomes(results) {
    /** @type {Record<Outcome, number>} */
    const c = { ok: 0, denied: 0, originals: 0, pending: 0 };
    for (const r of results) c[classify(r).outcome]++;
    return c;
}

/**
 * Regional-indicator pair for an ISO 3166-1 alpha-2 code: Zephyr's flag font
 * draws it as the country's round flag (same as node names).
 * @param {string | null | undefined} code
 */
export function flagOf(code) {
    if (!code || !/^[A-Za-z]{2}$/.test(code)) return '';
    return String.fromCodePoint(...[...code.toUpperCase()].map((c) => 0x1F1E6 + (c.codePointAt(0) ?? 65) - 65));
}

/**
 * A region code as the interface language names it.
 * @param {string | null | undefined} code
 * @param {string} lang
 */
export function regionName(code, lang) {
    if (!code) return '';
    try {
        return new Intl.DisplayNames([lang || 'en'], { type: 'region' }).of(code.toUpperCase()) || code;
    } catch {
        return code;
    }
}
