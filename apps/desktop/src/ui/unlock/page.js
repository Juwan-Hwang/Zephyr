// @ts-check
/**
 * Unlock check page ([data-page="unlock"]): one node's results by group, or a
 * matrix comparing several nodes. Not in the sidebar: it opens from the node
 * card on Home, the node cards on the Proxies page and the Proxies header,
 * and its back button returns to where it was opened from (like Advanced).
 *
 * Everything shown comes from ui/unlock/runner.js; this module only draws it
 * and turns clicks into runner calls.
 *
 * @module ui/unlock/page
 */

import { t, currentLang } from '../../i18n.js';
import { escapeHtml, escapeAttr } from '../../utils/sanitize.js';
import { morphChildren } from '../../utils/dom-morph.js';
import { observeEdgeFade } from '../../utils/edge-fade.js';
import { navigateTo } from '../navigation.js';
import { stopSmoothScrollAround } from '../smooth-scroll.js';
import { copyToClipboard } from '../tray.js';
import { showNotification } from '../notifications.js';
import {
    SERVICES, GROUPS, OUTCOMES, MAX_IN_FLIGHT, classify, proofOf, exitSummary, countOutcomes, flagOf, regionName, servicesIn, serviceSpec,
} from './model.js';
import { ICONS, outcomeIcon, basisIcon } from './icons.js';
import { serviceMark, onLogoError } from './mark.js';
import {
    onUnlockChange, unlockRunOf, startUnlockCheck, cancelUnlockCheck, retryService, isUnlockBusy, activeUnlockLeaf, progressOf, queuedUnlockLeaves,
    revalidateUnlockNodes,
} from './runner.js';

/**
 * @typedef {import('./model.js').UnlockResult} UnlockResult
 * @typedef {import('./model.js').Outcome} Outcome
 * @typedef {import('./runner.js').NodeRun} NodeRun
 * @typedef {import('./runner.js').Item} Item
 * @typedef {{ name: string, type?: string }} NodeRef
 */

const OUTCOME_KEYS = /** @type {const} */ ({ ok: 'unlockOutcomeOk', denied: 'unlockOutcomeDenied', originals: 'unlockOutcomeOriginals', pending: 'unlockOutcomePending' });
const OUTCOME_DESC = /** @type {const} */ ({ ok: 'unlockOutcomeOkDesc', denied: 'unlockOutcomeDeniedDesc', originals: 'unlockOutcomeOriginalsDesc', pending: 'unlockOutcomePendingDesc' });
const PENDING_KEYS = /** @type {const} */ ({ challenge: 'unlockPendingChallenge', timeout: 'unlockPendingTimeout', network: 'unlockPendingNetwork', busy: 'unlockPendingBusy', unrecognised: 'unlockPendingUnrecognised', no_region: 'unlockPendingNoRegion', datacenter: 'unlockPendingDatacenter' });
const PROOF_KEYS = /** @type {const} */ ({ verified: 'unlockProofVerified', partial: 'unlockProofPartial', list: 'unlockProofList', unverified: 'unlockProofUnverified', none: 'unlockProofNone' });
/** Icon per proof level (static markup). */
const PROOF_ICONS = /** @type {const} */ ({ verified: ICONS.check, partial: ICONS.check, list: ICONS.list, unverified: ICONS.pending, none: ICONS.cancelled });
const ERROR_KEYS = /** @type {const} */ ({ no_listener: 'unlockErrorNoListener', busy: 'unlockErrorBusy', special: 'unlockErrorSpecial', selection: 'unlockErrorSelection', identity: 'unlockErrorIdentity', generic: 'unlockErrorGeneric' });

/** Page state (not results: those are the runner's). */
const view = {
    /** @type {'single' | 'compare'} */
    mode: 'single',
    leaf: '',
    /** @type {NodeRef[]} */
    nodes: [],
    /** @type {Set<string>} */
    picked: new Set(),
    /** @type {Outcome | 'all'} */
    filter: 'all',
    /** @type {Set<string>} */
    open: new Set(),
    back: 'console',
    pickerOpen: false,
    /** The control that opened the page, focused again by Back. @type {HTMLElement | null} */
    opener: null,
    /** The opener was the Home card's unlock row, which repaints itself. */
    openerHome: false,
    /**
     * The node names belong to a runtime that has since been replaced
     * (restart, reload): nothing starts from them until the page is opened
     * with the current candidates.
     */
    stale: false,
};

let mounted = false;
/** @type {HTMLElement | null} */
let root = null;
let frame = 0;

/** @param {string} key @param {Record<string, unknown>} [vars] */
const tr = (key, vars) => (vars ? t(key, vars) : t(key));

/** A service's name in the interface language (most are brand names). @param {import('./model.js').ServiceSpec} s */
const svcName = (s) => (s.nameKey ? tr(s.nameKey) : s.name);

/** The date a result's rule was last verified; none for an unverified rule,
 *  whose date only ages it. */
const verifiedDate = (/** @type {{ verification?: string, verified_at?: string } | undefined} */ r) =>
    (r?.verification === 'unverified' ? '' : r?.verified_at || '');
/** Why a stale rule's verdict needs care: dated when the rule was verified,
 *  undated for one never verified against the service's answers. */
const staleDesc = (/** @type {{ verification?: string, verified_at?: string } | undefined} */ r) => {
    const date = verifiedDate(r);
    return date ? tr('unlockRuleStaleDesc', { date }) : tr('unlockRuleStaleUnverified');
};

/** The check's note in the interface language, by its key; the crate's English text otherwise. @param {UnlockResult} r */
function noteText(r) {
    if (r.note_key) {
        const key = `unlockNote_${r.note_key}`;
        const text = tr(key);
        if (text && text !== key) return text;
    }
    return r.note || '';
}

/** Flag + country name for a region code, e.g. "🇯🇵 日本". */
function regionLabel(/** @type {string | null | undefined} */ code) {
    if (!code) return '';
    return `<span class="ul-flag" aria-hidden="true">${flagOf(code)}</span><span class="ul-region-name">${escapeHtml(regionName(code, currentLang))}</span><span class="ul-region-code">${escapeHtml(code.toUpperCase())}</span>`;
}

/** @param {number | undefined} ms */
function clock(ms) {
    if (!ms) return '';
    try {
        return new Intl.DateTimeFormat(currentLang || 'en', { hour: '2-digit', minute: '2-digit' }).format(ms);
    } catch {
        return new Date(ms).toLocaleTimeString();
    }
}

/** Results that arrived for a run. @param {NodeRun | undefined} run @returns {UnlockResult[]} */
function resultsOf(run) {
    return run ? [...run.items.values()].map((i) => i.result).filter((r) => !!r).map((r) => /** @type {UnlockResult} */ (r)) : [];
}

/**
 * Open the page.
 * @param {{ leaf?: string, nodes?: NodeRef[], mode?: 'single' | 'compare', start?: boolean, from?: string, picked?: string[] }} opts
 */
export function openUnlockPage(opts = {}) {
    mount();
    // Back returns focus to the control that opened the page (when it is
    // still there: the destination may redraw it).
    const active = document.activeElement;
    if (active instanceof HTMLElement && active !== document.body && !root?.contains(active)) {
        view.opener = active;
        view.openerHome = !!active.closest('#dz-node-unlock');
    }
    // The caller names nodes of the current runtime.
    if (opts.nodes || opts.leaf) view.stale = false;
    if (opts.nodes) {
        // Another group's candidates replace these, even when there are none,
        // and a selection carried over from the previous group is dropped.
        view.nodes = dedupe(opts.nodes);
        const names = new Set(view.nodes.map((n) => n.name));
        view.picked = new Set([...view.picked].filter((name) => names.has(name)));
        if (view.leaf && !names.has(view.leaf) && !opts.leaf) view.leaf = '';
    }
    if (opts.leaf) {
        view.leaf = opts.leaf;
        if (!view.nodes.some((n) => n.name === opts.leaf)) view.nodes.unshift({ name: opts.leaf });
    }
    if (!view.leaf && view.nodes[0]) view.leaf = view.nodes[0].name;
    if (opts.mode) view.mode = opts.mode;
    if (opts.picked) {
        // Only nodes the page lists can be picked: a name it does not show
        // would count without ever running.
        const names = new Set(view.nodes.map((n) => n.name));
        view.picked = new Set(opts.picked.filter((name) => names.has(name)));
    }
    if (view.mode === 'compare' && !view.picked.size && view.leaf) view.picked.add(view.leaf);
    if (opts.from) view.back = opts.from;
    view.filter = 'all';
    // Possibly another node: no row stays expanded, no picker stays open.
    view.open.clear();
    view.pickerOpen = false;
    navigateTo('unlock');
    render();
    if (opts.start && view.leaf && !view.stale) startUnlockCheck([view.leaf]);
    revalidateShownNode();
    // The page may be left before the frame runs: a hidden page takes no focus.
    requestAnimationFrame(() => {
        if (root && !root.classList.contains('hidden')) root.querySelector('h2')?.focus({ preventScroll: true });
    });
}

/** @param {NodeRef[]} list */
function dedupe(list) {
    const seen = new Set();
    return list.filter((n) => n?.name && !seen.has(n.name) && seen.add(n.name));
}

function mount() {
    if (mounted) return;
    root = /** @type {HTMLElement | null} */ (document.querySelector('[data-page="unlock"]'));
    if (!root) return;
    mounted = true;
    liveRegion();
    onUnlockChange(() => schedule());
    // While the page is shown, its node's adapter is re-read now and then:
    // a replacement under the same name must not leave a stale verdict.
    setInterval(revalidateShownNode, 15_000);
    root.addEventListener('click', onClick);
    root.addEventListener('keydown', onKey);
    root.addEventListener('error', onLogoError, true);
    document.addEventListener('keydown', (e) => {
        // Esc stops a running check while this page is shown (as the speed test
        // does), unless it already closed something (the node picker).
        if (e.key !== 'Escape' || e.defaultPrevented || root?.classList.contains('hidden') || view.pickerOpen) return;
        if (isUnlockBusy()) { e.preventDefault(); void cancelUnlockCheck(); }
    });
    document.addEventListener('click', (e) => {
        if (view.pickerOpen && !(e.target instanceof Element && e.target.closest('.ul-picker'))) { view.pickerOpen = false; render(); }
    });
}

/** Reads of the shown nodes' records are out; a newer request waits. */
let revalidating = false;
/** Nodes became visible while a read was out: read again when it ends. */
let revalidateAgain = false;

/**
 * Re-read the records of every node whose results the page shows (the
 * node, or each column of a comparison) while it is open: a same-name
 * provider replacement withdraws the verdicts on screen (the other pages'
 * polls stop while this page is shown). Each read is bound to the run it
 * started under, so one that a newer check overtook is dropped. A failed
 * read changes nothing.
 */
function revalidateShownNode() {
    if (!root || root.classList.contains('hidden')) return;
    if (revalidating) { revalidateAgain = true; return; }
    const leaves = view.mode === 'compare' ? pickedNodes().map((n) => n.name) : (view.leaf ? [view.leaf] : []);
    if (!leaves.length) return;
    revalidating = true;
    void revalidateUnlockNodes(leaves).finally(() => {
        revalidating = false;
        if (revalidateAgain) { revalidateAgain = false; revalidateShownNode(); }
    });
}

function schedule() {
    if (frame || !root || root.classList.contains('hidden')) return;
    // The page may be left before the frame runs: nothing is drawn (or
    // announced) for a hidden page.
    frame = requestAnimationFrame(() => {
        frame = 0;
        if (root && !root.classList.contains('hidden')) render();
    });
}

/**
 * The runtime was replaced (core restart, reload): the page's node and
 * comparison selection named the old runtime's nodes. The comparison is
 * cleared and nothing starts until the page is opened again with the current
 * candidates.
 */
export function retireUnlockSelection() {
    view.stale = true;
    view.picked.clear();
    view.open.clear();
    view.pickerOpen = false;
    schedule();
}

/** Re-render on language change (called by the language bus listener in entry.js). */
export function rerenderUnlockPage() {
    if (root && !root.classList.contains('hidden')) render();
}

/**
 * Containers that scroll on their own. A repaint patches the page in place
 * (see render), so they normally survive it with their scroll, and any wheel
 * or touchpad momentum or scrollbar drag in progress, untouched; one that had
 * to be rebuilt gets its position back.
 */
const SCROLLERS = ['.ul-body', '.ul-matrix-wrap', '.ul-chips', '.ul-picker-list'];

/**
 * How the repaint recognises a node from one paint to the next: its
 * `data-key`, else its id, else its focus key with its action. Matched nodes
 * are patched in place rather than replaced. A control whose action changes
 * (Stop turning into Run when a check ends) is a new node: a press already
 * under way on Stop must not land on Run. Focus still follows by focus key.
 * @param {Element} el
 */
const nodeKey = (el) => {
    const own = el.getAttribute('data-key') || el.id;
    if (own) return own;
    const focus = el.getAttribute('data-focus-key');
    if (!focus) return null;
    const act = el.getAttribute('data-act');
    return act ? `${focus}|${act}` : focus;
};

/** How long a row's landing or a detail's reveal runs (--motion-slow is
 * 320ms), with some margin. */
const SETTLE_MS = 400;

/** What was already on screen (a row in a state, an open detail), with when
 * it first was: once its entry animation has had time to run, it is marked
 * so it does not animate again if its node is ever rebuilt. A repaint in the
 * meantime leaves the mark off, so a landing or reveal still under way on a
 * kept node is not cut short. Filled while rendering. */
/** @type {Map<string, number>} */
let shown = new Map();
/** @type {Map<string, number>} */
let shownNow = new Map();
/** @param {string} key */
function seen(key) {
    const now = performance.now();
    const since = shown.get(key) ?? now;
    shownNow.set(key, since);
    return now - since >= SETTLE_MS;
}

/** The markup last written: an unchanged repaint leaves the DOM alone. */
let lastMarkup = '';

/** Where focus goes when its control is gone after a repaint (a row's
 * Retry hides while the run is busy): the row, else the page's action, else
 * its title.
 * @param {string | undefined} key */
function focusFallbacks(key) {
    const row = key?.match(/^(?:retry|copy|evidence)-(.+)$/);
    return [...(row ? [`row-${row[1]}`] : []), 'act', 'title'];
}

/** @type {HTMLElement | null} */
let live = null;
/**
 * Progress and status wording goes to one live region that outlives every
 * repaint: a region rebuilt with the page is not announced reliably.
 * @param {string} text
 */
function announce(text) {
    const region = liveRegion();
    if (region.textContent !== text) region.textContent = text;
}

/**
 * The page's status region, created empty (at mount) so assistive
 * technology knows it before its first announcement.
 * @returns {HTMLElement}
 */
function liveRegion() {
    if (!live || !live.isConnected) {
        live = document.createElement('div');
        live.className = 'sr-only';
        live.setAttribute('aria-live', 'polite');
        live.setAttribute('role', 'status');
        live.dataset.unlockLive = '';
        document.body.appendChild(live);
    }
    return live;
}

function render() {
    if (!root) return;
    const hadFocus = document.activeElement instanceof HTMLElement && root.contains(document.activeElement);
    const focusKey = hadFocus ? /** @type {HTMLElement} */ (document.activeElement).dataset.focusKey : undefined;
    const scrolls = SCROLLERS.map((sel) => {
        const el = root?.querySelector(sel);
        return el ? { el, at: [el.scrollTop, el.scrollLeft] } : null;
    });
    // Each open evidence list scrolls on its own: kept by its service.
    const evScroll = new Map([...root.querySelectorAll('.ul-detail[id] .ul-ev-list')].map((el) => [el.closest('.ul-detail')?.id, { el, top: el.scrollTop }]));
    shownNow = new Map();
    const markup = `${header()}<div class="ul-body custom-scrollbar" data-smooth-scroll data-edge-fade>${view.mode === 'single' ? single() : compare()}</div>`;
    shown = shownNow;
    if (markup === lastMarkup && root.firstElementChild) return;
    lastMarkup = markup;
    // Patched in place, not rewritten: a check in progress repaints up to
    // every frame, and rebuilding the scroll containers each time would cut
    // off a scroll the user is in the middle of. Every dynamic value in the
    // markup goes through escapeHtml/escapeAttr.
    morphChildren(root, markup, { getKey: nodeKey });
    // navigateTo('unlock') refreshed the page's fades before this body
    // existed: register it now, so its first overflow shows without a scroll.
    const body = root.querySelector('.ul-body');
    if (body instanceof HTMLElement) observeEdgeFade(body);
    // Only a container that was rebuilt (it was not there to keep) has its
    // position put back: writing it on a kept one would stop a smooth scroll.
    SCROLLERS.forEach((sel, i) => {
        const el = root?.querySelector(sel);
        const was = scrolls[i];
        if (el && was && el !== was.el) [el.scrollTop, el.scrollLeft] = was.at;
    });
    for (const [id, was] of evScroll) {
        const el = id ? root.querySelector(`#${CSS.escape(id)} .ul-ev-list`) : null;
        if (el && el !== was.el) el.scrollTop = was.top;
    }
    announce([...root.querySelectorAll('[data-live]')].map((el) => el.textContent?.trim() ?? '').filter(Boolean).join(' '));
    if (!hadFocus) return;
    // The focused control was kept, still usable and still the same control
    // (a picker option matched by its position can now stand for another
    // node): nothing to restore.
    const now = document.activeElement;
    if (now instanceof HTMLElement && root.contains(now) && !now.hasAttribute('disabled') && now.dataset.focusKey === focusKey) return;
    const find = (/** @type {string} */ key) => /** @type {HTMLElement | null} */ (root?.querySelector(`[data-focus-key="${CSS.escape(key)}"]:not([disabled])`));
    const target = (focusKey ? find(focusKey) : null) ?? focusFallbacks(focusKey).map(find).find(Boolean);
    target?.focus({ preventScroll: true });
}

// ───────────────────────────────────────────────────────── header

function header() {
    const busy = isUnlockBusy();
    const run = unlockRunOf(view.leaf);
    const sub = view.mode === 'single'
        ? `<span class="ul-sub-node">${escapeHtml(view.leaf || '—')}</span>`
        : escapeHtml(tr('unlockCompareHint'));
    let action;
    if (busy) {
        action = `<button type="button" class="btn-ghost ul-action is-stop" data-act="stop" data-focus-key="act">${ICONS.stop}<span>${escapeHtml(tr('unlockStop'))}</span><kbd>Esc</kbd></button>`;
    } else if (view.mode === 'single') {
        const again = run && run.state !== 'queued';
        action = `<button type="button" class="btn-accent ul-action" data-act="start" data-focus-key="act" ${view.leaf && !view.stale ? '' : 'disabled'}>${again ? ICONS.retry : ICONS.play}<span>${escapeHtml(tr(again ? 'unlockRerun' : 'unlockStart'))}</span></button>`;
    } else {
        action = `<button type="button" class="btn-accent ul-action" data-act="compare-run" data-focus-key="act" ${view.picked.size && !view.stale ? '' : 'disabled'}>${ICONS.play}<span>${escapeHtml(tr('unlockCompareRun', { n: view.picked.size }))}</span></button>`;
    }
    const seg = (/** @type {'single'|'compare'} */ m, /** @type {string} */ key) =>
        `<button type="button" class="ul-seg-btn" aria-pressed="${view.mode === m}" data-act="mode" data-mode="${m}" data-focus-key="mode-${m}">${escapeHtml(tr(key))}</button>`;
    return `
    <header class="ul-head">
        <button type="button" class="btn-ghost ul-back" data-act="back" data-focus-key="back" aria-label="${escapeAttr(tr('unlockBack'))}" title="${escapeAttr(tr('unlockBack'))}">${ICONS.back}</button>
        <div class="ul-head-text">
            <h2 class="ul-title" id="unlock-page-title" tabindex="-1" data-focus-key="title">${escapeHtml(tr('unlockTitle'))}</h2>
            <p class="ul-sub">${sub}</p>
        </div>
        <div class="ul-head-actions">
            <div class="ul-seg" role="group" aria-label="${escapeAttr(tr('unlockViewSwitch'))}">${seg('single', 'unlockViewSingle')}${seg('compare', 'unlockViewCompare')}</div>
            ${action}
        </div>
    </header>`;
}

// ───────────────────────────────────────────────────────── single node

function single() {
    const own = unlockRunOf(view.leaf);
    // A new check accepted while the stopped run's results are being put
    // back waits for them: it is shown as waiting, as its comparison column
    // is, not as the stopped run it will replace.
    const waiting = !!own && own.state !== 'running' && own.state !== 'queued'
        && activeUnlockLeaf() !== view.leaf && queuedUnlockLeaves().includes(view.leaf);
    const run = waiting ? { ...own, state: /** @type {const} */ ('queued'), error: undefined } : own;
    const results = resultsOf(run);
    const counts = countOutcomes(results);
    const prog = progressOf(run);
    const running = run?.state === 'running' || run?.state === 'queued';
    // A run that could not start has nothing to list: explain it, keep the start action.
    const nothing = !run || (run.state === 'error' && results.length === 0);
    return `
    ${hero(run, results, counts, prog, running)}
    ${banner(run, prog)}
    ${nothing ? empty(run?.state === 'error') : groups(run)}`;
}

/**
 * @param {NodeRun | undefined} run @param {UnlockResult[]} results
 * @param {Record<Outcome, number>} counts @param {ReturnType<typeof progressOf>} prog @param {boolean} running
 */
function hero(run, results, counts, prog, running) {
    const exit = exitSummary(results);
    const exitLine = results.length
        ? `<span class="ul-exit-main">${ICONS.globe}<span class="ul-exit-k">${escapeHtml(tr('unlockExitLabel'))}</span>${exit.region ? regionLabel(exit.region) : escapeHtml(tr('unlockExitUnknown'))}${exit.ip ? `<span class="ul-dot" aria-hidden="true">·</span><span class="ul-mono">${escapeHtml(exit.ip)}</span>` : ''}</span>
           ${exit.others.length ? `<span class="ul-exit-routed" title="${escapeAttr(tr('unlockExitRoutedHint'))}">${ICONS.route}${escapeHtml(tr('unlockExitRouted'))}<span class="sr-only">: ${escapeHtml(tr('unlockExitRoutedHint'))}</span>${exit.others.map((c) => `<span class="ul-region-chip"><span aria-hidden="true">${flagOf(c)}</span> ${escapeHtml(c)}</span>`).join('')}</span>` : ''}
           ${exit.varied.length ? `<span class="ul-exit-routed" title="${escapeAttr(tr('unlockExitVariedHint'))}">${ICONS.globe}${escapeHtml(tr('unlockExitVaried'))}<span class="sr-only">: ${escapeHtml(tr('unlockExitVariedHint'))}</span>${exit.varied.map((c) => `<span class="ul-region-chip"><span aria-hidden="true">${flagOf(c)}</span> ${escapeHtml(c)}</span>`).join('')}</span>` : ''}`
        : '';
    // When the node as a whole was checked; a later single-service retry
    // does not move it, and a run stopped before it checked the node shows
    // no time (its stop time is not a check).
    // The live region hears the run's state and its outcome, not every
    // finished check: the count stays on the progress bar, to be read on
    // demand.
    // A queued node is "running" for its progress bar, but is announced as
    // waiting until its own check starts.
    const liveNote = run?.state === 'queued'
        ? tr('unlockEntryQueued')
        : running
            ? tr('unlockStateRunning')
            : run?.state === 'done' && results.length
                ? OUTCOMES.map((o) => `${tr(OUTCOME_KEYS[o])} ${counts[o]}`).join(', ')
                : '';
    const checked = run?.checkedAt;
    const when = checked && !running && run?.state !== 'error' ? `<span class="ul-when">${escapeHtml(tr('unlockCheckedAt', { time: clock(checked) }))}</span>` : '';
    // The summary counts are also the result filter (the only one: a second
    // row of filter pills would repeat them). "All" leads with the total,
    // and stays usable while a filter is on even when this run has no
    // results yet, so its unfinished rows can always be shown again.
    const total = results.length;
    const stat = (/** @type {Outcome | 'all'} */ o) => {
        const pressed = view.filter === o;
        const n = total ? (o === 'all' ? total : counts[o]) : null;
        const label = o === 'all' ? tr('unlockFilterAll') : tr(OUTCOME_KEYS[o]);
        const attrs = o === 'all' ? '' : ` data-outcome="${o}" title="${escapeAttr(tr(OUTCOME_DESC[o]))}"`;
        return `<button type="button" class="ul-stat"${attrs} data-act="filter" data-filter="${o}" data-focus-key="stat-${o}" aria-pressed="${pressed}"${n === 0 ? ' data-zero' : ''} ${total || (o === 'all' && view.filter !== 'all') ? '' : 'disabled'}>
            <span class="ul-stat-n">${n === null ? '–' : n}</span>
            <span class="ul-stat-label">${o === 'all' ? '' : outcomeIcon(o)}${escapeHtml(label)}</span>${o === 'all' ? '' : `<span class="sr-only">, ${escapeHtml(tr(OUTCOME_DESC[o]))}</span>`}
        </button>`;
    };
    return `
    <section class="glass-card ul-hero" data-key="hero" aria-label="${escapeAttr(tr('unlockSummaryLabel'))}">
        <div class="ul-hero-node">
            ${picker()}
            <div class="ul-exit">${exitLine}${when}</div>
        </div>
        <div class="ul-stats" role="group" aria-label="${escapeAttr(tr('unlockFilterLabel'))}">${stat('all')}<span class="ul-stats-sep" aria-hidden="true"></span>${OUTCOMES.map(stat).join('')}</div>
        ${running || run?.state === 'queued' ? `
        <div class="ul-progress" role="progressbar" aria-valuemin="0" aria-valuemax="${prog.total}" aria-valuenow="${prog.finished}" aria-label="${escapeAttr(tr(run?.state === 'queued' ? 'unlockEntryQueued' : 'unlockStateRunning'))}">
            <span class="ul-progress-bar" style="--p:${(prog.fraction * 100).toFixed(1)}%"></span>
        </div>
        <p class="ul-progress-text">${run?.state === 'queued' ? escapeHtml(tr('unlockEntryQueued')) : escapeHtml(tr('unlockProgress', { done: prog.finished, total: prog.total, n: MAX_IN_FLIGHT }))}</p>` : ''}
        ${liveNote ? `<span class="sr-only" data-live>${escapeHtml(liveNote)}</span>` : ''}
    </section>`;
}

function picker() {
    const name = view.leaf || '—';
    const items = view.nodes.map((n, i) => {
        const r = unlockRunOf(n.name);
        const c = countOutcomes(resultsOf(r));
        const meta = r && r.state === 'done' ? `<span class="ul-pick-meta">${ICONS.ok}<span class="sr-only">${escapeHtml(tr('unlockOutcomeOk'))}: </span>${c.ok}</span>` : '';
        return `<li role="option" id="ul-opt-${i}" class="ul-picker-opt" aria-selected="${n.name === view.leaf}" data-act="pick" data-node="${escapeAttr(n.name)}" data-focus-key="opt-${escapeAttr(n.name)}" title="${escapeAttr(n.name)}" tabindex="-1"><span class="ul-picker-name">${escapeHtml(n.name)}</span>${meta}${n.name === view.leaf ? ICONS.check : ''}</li>`;
    }).join('');
    return `
    <div class="ul-picker">
        <button type="button" class="ul-picker-btn" data-act="picker" data-focus-key="picker" title="${escapeAttr(name)}" ${view.nodes.length > 1 ? ` aria-haspopup="listbox" aria-expanded="${view.pickerOpen}"` : ' disabled'}${view.pickerOpen ? ' aria-controls="ul-picker-list"' : ''}>
            <span class="sr-only">${escapeHtml(tr('unlockNodeLabel'))}: </span><span class="ul-picker-name">${escapeHtml(name)}</span>${view.nodes.length > 1 ? ICONS.chevronDown : ''}
        </button>
        ${view.pickerOpen ? `<ul class="ul-picker-list custom-scrollbar" id="ul-picker-list" role="listbox" aria-label="${escapeAttr(tr('unlockNodeLabel'))}">${items}</ul>` : ''}
    </div>`;
}

/** Start and retry are off after a runtime change: say why, and where to go instead. */
function staleBanner() {
    return view.stale ? `<div class="ul-banner is-warn">${ICONS.cancelled}<p data-live>${escapeHtml(tr('unlockStaleNote'))}</p></div>` : '';
}

/** @param {NodeRun | undefined} run @param {ReturnType<typeof progressOf>} prog */
function banner(run, prog) {
    if (view.stale) return staleBanner();
    if (!run) return '';
    if (run.state === 'error') {
        const key = ERROR_KEYS[run.error || 'generic'];
        return `<div class="ul-banner is-error">${ICONS.failed}<p data-live>${escapeHtml(tr(key))}</p><button type="button" class="btn-ghost" data-act="start" data-focus-key="banner-retry">${escapeHtml(tr('unlockRerun'))}</button></div>`;
    }
    // Failed and stopped rows both did not finish: the count says so even
    // after the failures were retried, while stopped rows remain.
    const unfinished = prog.failed + (prog.cancelled ?? 0);
    if ((run.state === 'done' || run.state === 'cancelled') && prog.failed > 0) {
        // The button retries the failed checks only, as its label says.
        return `<div class="ul-banner is-warn">${ICONS.failed}<p data-live>${escapeHtml(tr('unlockPartialFail', { n: unfinished }))}</p><button type="button" class="btn-ghost" data-act="retry-failed" data-focus-key="banner-retry">${ICONS.retry}<span>${escapeHtml(tr('unlockRetryFailed', { n: prog.failed }))}</span></button></div>`;
    }
    if (run.state === 'done' && unfinished > 0) {
        return `<div class="ul-banner is-warn">${ICONS.cancelled}<p data-live>${escapeHtml(tr('unlockPartialFail', { n: unfinished }))}</p><button type="button" class="btn-ghost" data-act="start" data-focus-key="banner-retry">${escapeHtml(tr('unlockRerun'))}</button></div>`;
    }
    if (run.state === 'cancelled') {
        return `<div class="ul-banner">${ICONS.cancelled}<p data-live>${escapeHtml(tr('unlockCancelledNote'))}</p></div>`;
    }
    return '';
}

/** @param {boolean} [afterError] the banner above already says why; drop the second start button */
function empty(afterError = false) {
    const chips = GROUPS.map((g) => `<li><b>${escapeHtml(tr(g.key))}</b><span>${servicesIn(g.id).map((s) => escapeHtml(svcName(s))).join(' · ')}</span></li>`).join('');
    return `
    <section class="glass-card ul-empty">
        <span class="ul-empty-mark">${ICONS.lock}</span>
        ${afterError ? '' : `<h3>${escapeHtml(tr('unlockEmptyTitle'))}</h3>`}
        <p>${escapeHtml(tr('unlockEmptyBody'))}</p>
        <ul class="ul-empty-groups">${chips}</ul>
        <div class="ul-empty-cta">
            ${afterError ? '' : `<button type="button" class="btn-accent ul-action" data-act="start" data-focus-key="empty-start" ${view.leaf && !view.stale ? '' : 'disabled'}>${ICONS.play}<span>${escapeHtml(tr('unlockStart'))}</span></button>`}
            <span class="ul-empty-facts">${escapeHtml(tr('unlockEmptyFacts', { n: SERVICES.length }))}</span>
        </div>
    </section>`;
}

/** @param {NodeRun} run */
function groups(run) {
    const sections = GROUPS.map((g) => {
        const rows = servicesIn(g.id).map((s) => run.items.get(s.id) ? row(s.id, /** @type {Item} */ (run.items.get(s.id))) : '').filter(Boolean);
        const shown = rows.filter((r) => r !== null && !r.startsWith('<!--hidden-->'));
        if (!shown.length) return '';
        return `
        <section class="ul-group" data-key="group-${g.id}" aria-labelledby="ul-g-${g.id}">
            <div class="ul-group-head"><h3 id="ul-g-${g.id}">${escapeHtml(tr(g.key))}</h3><span>${escapeHtml(tr(g.hint))}</span></div>
            <ul class="glass-card ul-list">${shown.join('')}</ul>
        </section>`;
    }).join('');
    return (sections || `<p class="ul-nomatch">${escapeHtml(tr('unlockNoMatch'))}</p>`);
}

/** @param {string} id @param {Item} item */
function row(id, item) {
    const spec = /** @type {import('./model.js').ServiceSpec} */ (serviceSpec(id));
    const r = item.result;
    const cls = r ? classify(r) : null;
    if (view.filter !== 'all' && (!cls || cls.outcome !== view.filter)) return '<!--hidden-->';
    const surface = escapeHtml(tr(`unlockSurface${spec.surface[0].toUpperCase()}${spec.surface.slice(1)}`));
    let status;
    let region = '';
    let basis = '';
    if (r && cls) {
        const sub = cls.outcome === 'pending' && cls.pendingKind ? `<small>${escapeHtml(tr(PENDING_KEYS[cls.pendingKind]))}</small>` : cls.limited ? `<small>${escapeHtml(tr('unlockLimited'))}</small>` : '';
        status = `<span class="ul-status" data-outcome="${cls.outcome}">${outcomeIcon(cls.outcome)}<span class="ul-status-t">${escapeHtml(tr(OUTCOME_KEYS[cls.outcome]))}${sub}</span></span>`;
        region = r.region && cls.outcome !== 'pending' ? regionLabel(r.region) : '<span class="ul-faint">—</span>';
        const basisText = tr(`unlockBasis${r.basis[0].toUpperCase()}${r.basis.slice(1)}`);
        basis = `<span class="ul-basis" data-basis="${r.basis}" title="${escapeAttr(basisText)}">${basisIcon(r.basis)}<span class="ul-basis-t">${escapeHtml(basisText)}</span></span>`;
    } else {
        const state = item.state;
        const icon = state === 'running' ? ICONS.spin : state === 'failed' ? ICONS.failed : state === 'cancelled' ? ICONS.cancelled : ICONS.queued;
        const key = state === 'running' ? 'unlockStateRunning' : state === 'failed' ? 'unlockStateFailed' : state === 'cancelled' ? 'unlockStateCancelled' : 'unlockStateQueued';
        status = `<span class="ul-status" data-state="${state}">${icon}<span class="ul-status-t">${escapeHtml(tr(key))}</span></span>`;
        region = state === 'running' || state === 'queued' ? '<span class="ul-skel" aria-hidden="true"></span>' : '';
        basis = state === 'running' || state === 'queued' ? '<span class="ul-skel is-short" aria-hidden="true"></span>' : '';
    }
    const open = view.open.has(id) && (!!r || item.state === 'failed');
    const canOpen = !!r || item.state === 'failed';
    const retryable = !view.stale && !isUnlockBusy() && (item.state === 'done' || item.state === 'failed' || item.state === 'cancelled');
    // A row's key names its node too: another node's results are new rows,
    // so their landing starts afresh instead of running out the last one's.
    return `
    <li class="ul-row${open ? ' is-open' : ''}${seen(`row|${view.leaf}|${id}|${item.state}`) ? ' is-seen' : ''}" data-key="row-${escapeAttr(view.leaf)}|${id}" data-id="${id}" data-state="${item.state}"${cls ? ` data-outcome="${cls.outcome}"` : ''}>
        <div class="ul-row-main">
            <button type="button" class="ul-row-hit" data-act="toggle" data-id="${id}" data-focus-key="row-${id}" ${canOpen ? `aria-expanded="${open}"${open ? ` aria-controls="ul-d-${id}"` : ''}` : 'disabled'} aria-label="${escapeAttr(tr('unlockDetailToggle', { name: svcName(spec) }))}"></button>
            ${serviceMark(spec)}
            <span class="ul-name"><b>${escapeHtml(svcName(spec))}</b><small>${escapeHtml(spec.provider)} · ${surface}${r?.rule_stale ? `<span class="ul-stale" title="${escapeAttr(staleDesc(r))}">${ICONS.clock}${escapeHtml(tr('unlockRuleStale'))}</span>` : ''}</small></span>
            ${status}
            <span class="ul-region">${region}</span>
            <span class="ul-basis-cell">${basis}</span>
            <span class="ul-row-end">
                ${retryable ? `<button type="button" class="ul-icon-btn" data-act="retry" data-id="${id}" data-focus-key="retry-${id}" title="${escapeAttr(tr('unlockRetryOne'))}" aria-label="${escapeAttr(`${tr('unlockRetryOne')}: ${svcName(spec)}`)}">${ICONS.retry}</button>` : '<span class="ul-icon-gap"></span>'}
                ${canOpen ? ICONS.chevron : '<span class="ul-icon-gap"></span>'}
            </span>
        </div>
        ${open ? detail(id, item) : ''}
    </li>`;
}

/** @param {string} id @param {Item} item */
function detail(id, item) {
    const r = item.result;
    const still = seen(`detail|${view.leaf}|${id}|${item.state}`) ? ' is-seen' : '';
    const name = svcName(/** @type {import('./model.js').ServiceSpec} */ (serviceSpec(id)));
    if (!r) {
        return `<div class="ul-detail${still}" id="ul-d-${id}"><p class="ul-detail-fail">${ICONS.failed}${escapeHtml(tr('unlockDetailFailed', { error: item.error || '' }))}</p></div>`;
    }
    const cls = classify(r);
    const proof = proofOf(r);
    const verdict = `<span class="ul-status" data-outcome="${cls.outcome}">${outcomeIcon(cls.outcome)}<span class="ul-status-t">${escapeHtml(tr(OUTCOME_KEYS[cls.outcome]))}</span></span>${r.region && cls.outcome !== 'pending' ? `<span class="ul-detail-region">${regionLabel(r.region)} <span class="ul-mono ul-faint">${escapeHtml(r.region)}</span></span>` : ''}`;
    const basisKey = `unlockBasis${r.basis[0].toUpperCase()}${r.basis.slice(1)}`;
    // The service's own answer is captioned as a reason; one built from a
    // list comparison or an inference is captioned with that basis instead.
    // A neutral "reason" even then: the text can be Zephyr's summary of the
    // answer (a refusal's likely cause), not only words quoted from it.
    const caption = escapeHtml(tr(r.basis === 'service_response' ? 'unlockDetailReason' : basisKey));
    let quote = '';
    if (cls.outcome === 'denied') {
        const words = r.reason || r.evidence.at(-1)?.observed || '';
        if (words) quote = `<figure class="ul-quote" data-outcome="denied"><figcaption>${caption}</figcaption><blockquote class="ul-mono">${escapeHtml(words)}</blockquote></figure>`;
    } else if (cls.outcome === 'pending') {
        quote = `<figure class="ul-quote" data-outcome="pending"><figcaption>${escapeHtml(tr('unlockDetailWhyPending'))}</figcaption>${r.reason ? `<blockquote class="ul-mono">${escapeHtml(r.reason)}</blockquote>` : ''}<p>${escapeHtml(tr('unlockPendingExplain'))}</p></figure>`;
    } else if ((cls.limited || cls.outcome === 'originals' || r.basis === 'inferred') && r.reason) {
        // An inferred verdict shows why it was inferred (Grok's realtime
        // endpoint answering when its web page did not).
        quote = `<figure class="ul-quote" data-outcome="${cls.outcome}"><figcaption>${caption}</figcaption><blockquote class="ul-mono">${escapeHtml(r.reason)}</blockquote></figure>`;
    }
    const evidence = r.evidence.map((e) => `<li><code class="ul-ev-req">${escapeHtml(e.request)}</code><code class="ul-ev-obs">${escapeHtml(e.observed)}</code></li>`).join('');
    return `
    <div class="ul-detail${still}" id="ul-d-${id}">
        <dl class="ul-facts${r.basis === 'none' ? ' is-single' : ''}">
            <div><dt>${escapeHtml(tr('unlockDetailVerdict'))}</dt><dd class="ul-fact-verdict">${verdict}</dd></div>
            ${r.basis === 'none' ? '' : `<div><dt>${escapeHtml(tr('unlockDetailBasis'))}</dt><dd><span class="ul-basis" data-basis="${r.basis}">${basisIcon(r.basis)}${escapeHtml(tr(basisKey))}</span><p>${escapeHtml(tr(`${basisKey}Desc`))}</p></dd></div>
            <div><dt>${escapeHtml(tr('unlockDetailProof'))}</dt><dd><span class="ul-proof" data-proof="${proof}">${PROOF_ICONS[proof]}${escapeHtml(tr(PROOF_KEYS[proof]))}</span>${verifiedDate(r) ? `<p>${escapeHtml(tr('unlockDetailVerifiedAt', { date: verifiedDate(r) }))}</p>` : ''}</dd></div>`}
        </dl>
        ${quote}
        ${r.rule_stale ? `<p class="ul-stale-note">${ICONS.clock}<span><b>${escapeHtml(tr('unlockRuleStale'))}</b>${escapeHtml(staleDesc(r))}</span></p>` : ''}
        ${noteText(r) ? `<p class="ul-note"><b>${escapeHtml(tr('unlockDetailNote'))}</b>${escapeHtml(noteText(r))}</p>` : ''}
        ${evidence ? `
        <div class="ul-evidence">
            <div class="ul-ev-head"><span>${escapeHtml(tr('unlockDetailEvidence'))}</span><span class="ul-faint">${escapeHtml(tr('unlockDetailElapsed', { s: (r.elapsed_ms / 1000).toFixed(1) }))}</span>
                <button type="button" class="ul-icon-btn" data-act="copy" data-id="${id}" data-focus-key="copy-${id}" title="${escapeAttr(tr('unlockDetailCopy'))}" aria-label="${escapeAttr(`${tr('unlockDetailCopy')}: ${name}`)}">${ICONS.copy}</button></div>
            <ol class="ul-ev-list" tabindex="0" data-focus-key="evidence-${id}" aria-label="${escapeAttr(`${tr('unlockDetailEvidence')}: ${name}`)}">${evidence}</ol>
        </div>` : ''}
    </div>`;
}

// ───────────────────────────────────────────────────────── compare

function compare() {
    const queued = new Set(queuedUnlockLeaves());
    const activeLeaf = activeUnlockLeaf();
    const chips = view.nodes.map((n) => {
        const on = view.picked.has(n.name);
        const r = unlockRunOf(n.name);
        // A run that ended with no verdict because its checks failed is
        // shown as failed, as its column says, not as checked.
        const failed = r?.state === 'done' && noVerdictFailed(r);
        const state = activeLeaf === n.name ? ICONS.spin : queued.has(n.name) ? ICONS.queued : failed ? ICONS.failed : r?.state === 'done' ? ICONS.ok : '';
        // The icon is decorative: a running, waiting, failed or checked node says so in words.
        const said = activeLeaf === n.name ? tr('unlockStateRunning') : queued.has(n.name) ? tr('unlockStateQueued') : failed ? tr('unlockStateFailed') : r?.state === 'done' ? tr('unlockStateChecked') : '';
        return `<button type="button" class="ul-chip" role="checkbox" aria-checked="${on}" data-act="pick-toggle" data-node="${escapeAttr(n.name)}" data-focus-key="chip-${escapeAttr(n.name)}" title="${escapeAttr(n.name)}"><span class="ul-chip-box" aria-hidden="true">${on ? ICONS.check : ''}</span><span class="ul-chip-name">${escapeHtml(n.name)}</span>${said ? `<span class="sr-only">, ${escapeHtml(said)}</span>` : ''}${state ? `<span class="ul-chip-state">${state}</span>` : ''}</button>`;
    }).join('');
    const cols = pickedNodes();
    const liveNote = compareLive(cols);
    return `
    ${staleBanner()}
    <section class="glass-card ul-pick" data-key="pick">
        <div class="ul-pick-head">
            <h3 id="ul-pick-title">${escapeHtml(tr('unlockCompareSelect'))}</h3>
            <span class="ul-faint">${view.picked.size}/${view.nodes.length}</span>
            <span class="ul-grow"></span>
            <button type="button" class="ul-link" data-act="pick-all" data-focus-key="pick-all">${escapeHtml(tr('unlockCompareSelectAll'))}</button>
            <button type="button" class="ul-link" data-act="pick-none" data-focus-key="pick-none">${escapeHtml(tr('unlockCompareClear'))}</button>
        </div>
        <div class="ul-chips" role="group" aria-labelledby="ul-pick-title">${chips}</div>
    </section>
    ${cols.length ? matrix(cols) : `<p class="ul-nomatch">${escapeHtml(tr('unlockCompareEmpty'))}</p>`}
    ${legend()}
    ${liveNote ? `<span class="sr-only" data-live>${escapeHtml(liveNote)}</span>` : ''}`;
}

/**
 * What the status region hears in comparison mode: the comparison's state
 * as it changes (running, waiting, then each node's ending), not every cell.
 * @param {NodeRef[]} cols
 */
function compareLive(cols) {
    const active = activeUnlockLeaf();
    const queued = new Set(queuedUnlockLeaves());
    if (cols.some((n) => n.name === active)) return tr('unlockStateRunning');
    if (cols.some((n) => queued.has(n.name))) return tr('unlockEntryQueued');
    return cols.map((n) => {
        const run = unlockRunOf(n.name);
        const why = runError(run);
        let said = '';
        if (why) said = `${tr('unlockStateFailed')}: ${why}`;
        else if (run?.state === 'cancelled') said = tr('unlockStateCancelled');
        else if (run?.state === 'done') {
            said = noVerdictFailed(run) ? tr('unlockStateFailed') : tr('unlockStateChecked');
        }
        return said ? `${n.name}: ${said}` : '';
    }).filter(Boolean).join('; ');
}

/**
 * Whether a finished run produced no verdict at all because its checks
 * failed (the column's "check failed" case).
 * @param {ReturnType<typeof unlockRunOf>} run
 */
function noVerdictFailed(run) {
    const c = countOutcomes(resultsOf(run));
    return OUTCOMES.every((o) => !c[o]) && progressOf(run).failed > 0;
}

/**
 * The picked nodes in the order they were picked (the active node first
 * when the comparison opened on it): the columns and the run queue follow it.
 * @returns {NodeRef[]}
 */
function pickedNodes() {
    const byName = new Map(view.nodes.map((n) => [n.name, n]));
    return [...view.picked].map((name) => byName.get(name)).filter((n) => !!n).map((n) => /** @type {NodeRef} */ (n));
}

/** @param {NodeRef[]} cols */
function matrix(cols) {
    const activeLeaf = activeUnlockLeaf();
    const queued = new Set(queuedUnlockLeaves());
    const head = cols.map((n) => {
        // A new check waiting for this node (one queued behind the restore of
        // a stopped run included) is what its column shows, as its chip does.
        if (activeLeaf !== n.name && queued.has(n.name)) {
            return `<th scope="col" data-key="col-${escapeAttr(n.name)}"><button type="button" class="ul-col-btn" data-act="open-node" data-node="${escapeAttr(n.name)}" data-focus-key="col-${escapeAttr(n.name)}" title="${escapeAttr(n.name)}" aria-label="${escapeAttr(`${n.name}: ${tr('unlockQueuedNode')}`)}"><span class="ul-col-name">${escapeHtml(n.name)}</span><span class="ul-col-meta" data-state="queued">${escapeHtml(tr('unlockQueuedNode'))}</span></button></th>`;
        }
        const run = unlockRunOf(n.name);
        const c = countOutcomes(resultsOf(run));
        const p = progressOf(run);
        const why = runError(run);
        // Stopped before any answer: the column says so rather than showing
        // no counts at all.
        const stoppedEmpty = activeLeaf !== n.name && run?.state === 'cancelled' && OUTCOMES.every((o) => !c[o]);
        // Finished with no verdict at all because its checks failed: the
        // column names the failures rather than showing no counts.
        const failedEmpty = activeLeaf !== n.name && !stoppedEmpty && run?.state === 'done' && noVerdictFailed(run);
        const meta = activeLeaf === n.name
            ? `<span class="ul-col-meta" data-state="running">${ICONS.spin}${p.finished}/${p.total}</span>`
            : failedEmpty
                ? `<span class="ul-col-meta is-error" data-state="failed">${ICONS.failed}${escapeHtml(tr('unlockStateFailed'))} ${p.failed}</span>`
            : stoppedEmpty
                ? `<span class="ul-col-meta" data-state="cancelled">${ICONS.cancelled}${escapeHtml(tr('unlockStateCancelled'))}</span>`
            : run?.state === 'done' || run?.state === 'cancelled'
                ? `<span class="ul-col-meta" data-state="${run.state}">${run.state === 'cancelled' ? `${ICONS.cancelled}${escapeHtml(tr('unlockStateCancelled'))}` : ''}${OUTCOMES.filter((o) => c[o]).map((o) => `<span data-outcome="${o}">${outcomeIcon(o)}${c[o]}</span>`).join('')}</span>`
                : why ? `<span class="ul-col-meta is-error" data-state="error" title="${escapeAttr(why)}">${ICONS.failed}${escapeHtml(tr('unlockStateFailed'))}<span class="sr-only">: ${escapeHtml(why)}</span></span>`
                    : run?.state === 'queued' ? `<span class="ul-col-meta" data-state="queued">${escapeHtml(tr('unlockQueuedNode'))}</span>` : `<span class="ul-col-meta ul-faint" data-state="none">${escapeHtml(tr('unlockCompareNotRun'))}</span>`;
        // The counts sit beside icons hidden from assistive technology: the
        // button's name says what each number counts.
        const name = activeLeaf === n.name
            ? `${n.name}: ${tr('unlockEntryRunning', { done: p.finished, total: p.total })}`
            : stoppedEmpty ? `${n.name}: ${tr('unlockStateCancelled')}`
            : failedEmpty ? `${n.name}: ${tr('unlockStateFailed')} ${p.failed}`
            : run?.state === 'done' || run?.state === 'cancelled'
                ? `${n.name}: ${run.state === 'cancelled' ? `${tr('unlockStateCancelled')} ` : ''}${tr('unlockEntryDoneAria', { ok: c.ok, denied: c.denied, originals: c.originals, pending: c.pending })}`
                : '';
        return `<th scope="col" data-key="col-${escapeAttr(n.name)}"><button type="button" class="ul-col-btn" data-act="open-node" data-node="${escapeAttr(n.name)}" data-focus-key="col-${escapeAttr(n.name)}" title="${escapeAttr(n.name)}"${name ? ` aria-label="${escapeAttr(name)}"` : ''}><span class="ul-col-name">${escapeHtml(n.name)}</span>${meta}</button></th>`;
    }).join('');
    const body = GROUPS.map((g) => {
        const rows = servicesIn(g.id).map((s) => {
            const cells = cols.map((n) => {
                const run = unlockRunOf(n.name);
                const item = run?.items.get(s.id);
                const r = item?.result;
                if (!r) {
                    const icon = item?.state === 'running' ? ICONS.spin : item?.state === 'failed' ? ICONS.failed : item?.state === 'queued' ? ICONS.queued : item?.state === 'cancelled' ? ICONS.cancelled : '';
                    // A node that could not start says why in each of its cells.
                    const why = runError(run);
                    const label = why && item?.state === 'cancelled' ? why : item ? tr(item.state === 'running' ? 'unlockStateRunning' : item.state === 'failed' ? 'unlockStateFailed' : item.state === 'cancelled' ? 'unlockStateCancelled' : 'unlockStateQueued') : tr('unlockCompareNotRun');
                    return `<td data-key="cell-${escapeAttr(n.name)}"><span class="ul-cell" data-state="${item?.state || 'none'}" title="${escapeAttr(label)}"><span class="sr-only">${escapeHtml(label)}</span>${icon}</span></td>`;
                }
                const cls = classify(r);
                const label = tr('unlockCompareOpenCell', { service: svcName(s), node: n.name, outcome: `${tr(OUTCOME_KEYS[cls.outcome])}${cls.limited ? ` (${tr('unlockLimited')})` : ''}${r.region && cls.outcome !== 'pending' ? ` ${r.region}` : ''}` });
                return `<td data-key="cell-${escapeAttr(n.name)}"><button type="button" class="ul-cell" data-outcome="${cls.outcome}" data-act="open-cell" data-node="${escapeAttr(n.name)}" data-id="${s.id}" data-focus-key="cell-${s.id}-${escapeAttr(n.name)}" aria-label="${escapeAttr(label)}" title="${escapeAttr(label)}">${outcomeIcon(cls.outcome)}<span class="ul-cell-r">${cls.outcome === 'pending' ? '' : escapeHtml(r.region || '')}</span>${cls.limited ? '<i class="ul-cell-lim" aria-hidden="true"></i>' : ''}</button></td>`;
            }).join('');
            // A rule past its verification age is flagged on its row, as on
            // the single-node list (the verdicts themselves are unchanged).
            const stale = cols.map((n) => unlockRunOf(n.name)?.items.get(s.id)?.result).find((r) => r?.rule_stale);
            const staleMark = stale
                ? `<span class="ul-stale" title="${escapeAttr(staleDesc(stale))}">${ICONS.clock}<span class="sr-only">${escapeHtml(tr('unlockRuleStale'))}: ${escapeHtml(staleDesc(stale))}</span></span>`
                : '';
            return `<tr data-key="svc-${s.id}"><th scope="row" data-key="name">${serviceMark(s, { small: true })}<span class="ul-row-name">${escapeHtml(svcName(s))}</span>${staleMark}</th>${cells}</tr>`;
        }).join('');
        return `<tbody data-key="group-${g.id}"><tr class="ul-mx-group" data-key="group-head"><th scope="rowgroup" colspan="${cols.length + 1}">${escapeHtml(tr(g.key))}</th></tr>${rows}</tbody>`;
    }).join('');
    return `
    <div class="glass-card ul-matrix-wrap custom-scrollbar" data-key="matrix">
        <table class="ul-matrix">
            <thead><tr><th scope="col" class="ul-mx-corner" data-key="corner">${escapeHtml(tr('unlockCompareService'))}</th>${head}</tr></thead>
            ${body}
        </table>
    </div>`;
}

/** Why a node's run could not start, translated; '' when it did. @param {NodeRun | undefined} run */
function runError(run) {
    return run?.state === 'error' ? tr(ERROR_KEYS[run.error || 'generic']) : '';
}

function legend() {
    return `<div class="ul-legend" role="group" aria-label="${escapeAttr(tr('unlockLegend'))}">${OUTCOMES.map((o) => `<span data-outcome="${o}">${outcomeIcon(o)}<b>${escapeHtml(tr(OUTCOME_KEYS[o]))}</b><span>${escapeHtml(tr(OUTCOME_DESC[o]))}</span></span>`).join('')}</div>`;
}

// ───────────────────────────────────────────────────────── events

/** @param {MouseEvent} e */
function onClick(e) {
    const target = e.target instanceof Element ? e.target : null;
    // The compact basis glyph takes the pointer for its tooltip: a click on
    // it is a click on its row.
    const glyphRow = target && !target.closest('[data-act]') && target.closest('.ul-basis-cell')
        ? target.closest('.ul-row-main')?.querySelector('.ul-row-hit')
        : null;
    const el = /** @type {HTMLElement | null} */ (glyphRow ?? target?.closest('[data-act]') ?? null);
    if (!el || !root?.contains(el) || el.hasAttribute('disabled')) return;
    const act = el.dataset.act;
    const id = el.dataset.id || '';
    const node = el.dataset.node || '';
    switch (act) {
        case 'back': {
            const opener = view.opener;
            const dest = view.back || 'console';
            navigateTo(dest);
            // The control that opened the page, when the destination kept it;
            // otherwise the destination's heading, so keyboard focus does not
            // fall back to the document.
            // A target counts only once focus has actually moved to it: a
            // disabled one (a speed test disables the Proxies actions) falls
            // through to the next.
            const focused = (/** @type {HTMLElement | null} */ el) => {
                if (!el || !el.isConnected || el.closest('.hidden') || el.hasAttribute('disabled')) return false;
                el.focus({ preventScroll: true });
                return document.activeElement === el;
            };
            if (focused(opener)) return;
            // The Home row repaints its buttons (a check finishing replaces
            // them): its current action, else the card's node picker.
            if (view.openerHome) {
                const homeTarget = /** @type {HTMLElement | null} */ (document.querySelector('#dz-node-unlock:not([hidden]) [data-entry]'))
                    ?? document.getElementById('dz-node-picker-btn');
                if (focused(homeTarget)) return;
            }
            // Navigation may land elsewhere than `dest` (Home opens as
            // Console in console mode): use the page it showed.
            const shown = [...document.querySelectorAll('[data-page]')].find((p) => !p.classList.contains('hidden'));
            const landed = shown?.getAttribute('data-page') || dest;
            const heading = /** @type {HTMLElement | null} */ (document.querySelector(`[data-page="${landed}"] h1, [data-page="${landed}"] h2`));
            if (heading) {
                if (!heading.hasAttribute('tabindex')) heading.setAttribute('tabindex', '-1');
                heading.focus({ preventScroll: true });
            }
            return;
        }
        case 'mode': view.mode = el.dataset.mode === 'compare' ? 'compare' : 'single'; if (view.mode === 'compare' && !view.picked.size && view.leaf) view.picked.add(view.leaf); break;
        case 'start': if (view.leaf && !view.stale) startUnlockCheck([view.leaf]); break;
        case 'stop': void cancelUnlockCheck(); break;
        case 'compare-run': if (!view.stale) startUnlockCheck(pickedNodes().map((n) => n.name)); break;
        case 'filter': view.filter = /** @type {Outcome | 'all'} */ (view.filter === el.dataset.filter ? 'all' : el.dataset.filter); break;
        case 'toggle': if (el.hasAttribute('disabled')) return; if (view.open.has(id)) view.open.delete(id); else view.open.add(id); break;
        case 'retry': e.stopPropagation(); if (!view.stale) retryService(view.leaf, id); break;
        case 'retry-failed': {
            if (view.stale) break;
            const run = unlockRunOf(view.leaf);
            const failed = run ? [...run.items.values()].filter((i) => i.state === 'failed').map((i) => i.id) : [];
            if (failed.length) startUnlockCheck([view.leaf], { only: failed });
            break;
        }
        case 'copy': void copyEvidence(id); return;
        case 'picker': e.stopPropagation(); view.pickerOpen = !view.pickerOpen; render(); if (view.pickerOpen) focusOption(); return;
        case 'pick': view.leaf = node; view.pickerOpen = false; view.open.clear(); render(); revalidateShownNode(); /** @type {HTMLElement | null | undefined} */ (root?.querySelector('.ul-picker-btn'))?.focus(); return;
        case 'pick-toggle': if (view.picked.has(node)) view.picked.delete(node); else view.picked.add(node); break;
        // Already picked nodes keep their place; the rest follow in group order.
        case 'pick-all': view.picked = new Set([...view.picked, ...view.nodes.map((n) => n.name)]); break;
        case 'pick-none': view.picked.clear(); break;
        case 'open-node': view.leaf = node; view.mode = 'single'; view.open.clear(); break;
        case 'open-cell': view.leaf = node; view.mode = 'single'; view.filter = 'all'; view.open = new Set([id]); render(); revalidateShownNode(); scrollToRow(id); return;
        default: return;
    }
    render();
    // A node or column that just came into view has its record read now
    // rather than at the next poll: a same-name replacement withdraws its
    // cached verdicts at once.
    if (['mode', 'pick-toggle', 'pick-all', 'open-node'].includes(act)) revalidateShownNode();
}

/** @param {KeyboardEvent} e */
function onKey(e) {
    if (!view.pickerOpen) return;
    const opts = /** @type {HTMLElement[]} */ ([...(root?.querySelectorAll('.ul-picker-opt') || [])]);
    const i = opts.indexOf(/** @type {HTMLElement} */ (document.activeElement));
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        e.preventDefault();
        // With no option focused, Down starts at the first and Up at the last.
        const down = e.key === 'ArrowDown';
        const at = i < 0 ? (down ? 0 : opts.length - 1) : (i + (down ? 1 : -1) + opts.length) % opts.length;
        const next = opts[at];
        next?.focus();
    } else if (e.key === 'Home' || e.key === 'End') {
        e.preventDefault();
        opts[e.key === 'Home' ? 0 : opts.length - 1]?.focus();
    } else if (e.key === 'Enter' || e.key === ' ') {
        if (i >= 0) { e.preventDefault(); opts[i].click(); }
    } else if (e.key === 'Escape') {
        // Closing the picker is all this key does: it must not also stop a run.
        e.preventDefault();
        e.stopPropagation();
        view.pickerOpen = false;
        render();
        /** @type {HTMLElement | null | undefined} */ (root?.querySelector('.ul-picker-btn'))?.focus();
    } else if (e.key === 'Tab') {
        // Tab closes the picker and moves on as Tab does. Focus goes back
        // to the picker button first, so hiding the focused option does not
        // send the next Tab back to the start of the page. Shift+Tab stops
        // on the button itself, the control before the list.
        e.stopPropagation();
        if (e.shiftKey) e.preventDefault();
        view.pickerOpen = false;
        /** @type {HTMLElement | null | undefined} */ (root?.querySelector('.ul-picker-btn'))?.focus();
        const list = root?.querySelector('.ul-picker-list');
        if (list instanceof HTMLElement) list.hidden = true;
        schedule();
    }
}

function focusOption() {
    const sel = /** @type {HTMLElement | null} */ (root?.querySelector('.ul-picker-opt[aria-selected="true"]') || root?.querySelector('.ul-picker-opt'));
    sel?.focus();
}

/** @param {string} id */
function scrollToRow(id) {
    requestAnimationFrame(() => {
        const rowEl = /** @type {HTMLElement | null} */ (root?.querySelector(`.ul-row[data-id="${CSS.escape(id)}"]`));
        // A glide still running on the list would undo the jump on its next frame.
        stopSmoothScrollAround(rowEl);
        rowEl?.scrollIntoView({ block: 'center' });
        /** @type {HTMLElement | null} */ (rowEl?.querySelector('.ul-row-hit'))?.focus({ preventScroll: true });
    });
}

/** @param {string} id */
async function copyEvidence(id) {
    const r = unlockRunOf(view.leaf)?.items.get(id)?.result;
    if (!r) return;
    const text = [`${r.name} — ${r.verdict} (${r.basis})${r.region ? ` ${r.region}` : ''}${r.reason ? ` · ${r.reason}` : ''}`,
        ...r.evidence.map((e) => `${e.request}\n  ${e.observed}`)].join('\n');
    try {
        // false: a newer copy took the clipboard meanwhile, so this text is
        // not there to announce.
        if (await copyToClipboard(text)) showNotification(tr('unlockDetailCopied'), 'success');
    } catch {
        showNotification(tr('copyFailed'), 'error');
    }
}

/** Test hook. */
export function _viewState() {
    return view;
}
