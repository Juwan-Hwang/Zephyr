// @ts-check
/**
 * Ways into the unlock check.
 *
 * Main entry: the Home (console) "Current Node" card, in the line under the
 * exit IP (where the server's host:port used to be). It is a plain text line
 * like the IP line above it, not a box: the line itself is the button, and a
 * small ghost icon button at its end acts on the check. It follows the node
 * shown on the card:
 *   - not checked: "Check AI & streaming · N services", ending in an accent
 *     "Check" link; the line starts the check right there (no page change);
 *   - checking: live progress with a hairline bar under the line, Stop at
 *     its end; the line opens the page;
 *   - done: the four outcome counts (icon + number, zeros faded) and a
 *     chevron; the line opens the page, the end button checks again.
 * The Proxies page adds a node-card action and a header button (compare).
 *
 * @module ui/unlock/entry
 */

import { isRealOutboundNode } from '../proxy-groups.js';
import { t } from '../../i18n.js';
import { SPECIAL_PROXY_NAMES } from '../../api.js';
import { escapeHtml, escapeAttr } from '../../utils/sanitize.js';
import { Bus, Events } from '../events.js';
import { SERVICES, OUTCOMES, countOutcomes } from './model.js';
import { ICONS, outcomeIcon } from './icons.js';
import { onUnlockChange, unlockRunOf, startUnlockCheck, cancelUnlockCheck, progressOf, isUnlockBusy, activeUnlockLeaf, resetUnlockResults, reconcileUnlockResults } from './runner.js';
import { openUnlockPage, rerenderUnlockPage, retireUnlockSelection } from './page.js';

/** @typedef {import('./page.js').NodeRef} NodeRef */

/** Outbound types with no exit of their own, written as `leafNodes` normalises a type (lower case, no spaces, dashes or underscores). `select` is the config spelling of a selector, as `isWritableGroupType` accepts it. */
const GROUP_TYPES = new Set(['selector', 'select', 'urltest', 'fallback', 'loadbalance', 'relay', 'smart', 'direct', 'reject', 'rejectdrop', 'dns', 'compatible', 'pass', 'passrule', 'rematch']);

/** Keep only leaf nodes a check can run through (a record with members is a group, whatever its type says). @param {NodeRef[]} nodes */
export function leafNodes(nodes) {
    return nodes.filter((n) => n?.name && !Array.isArray(/** @type {any} */ (n).all) && !GROUP_TYPES.has(String(n.type || '').toLowerCase().replace(/[\s_-]/g, '')) && !SPECIAL_PROXY_NAMES.has(n.name.toUpperCase()));
}

/**
 * Whether a check can run through this outbound: a real outbound node (not a
 * group, DIRECT or a built-in name) that the page's node picker
 * (`leafNodes`) keeps too, so no PASS-RULE or REMATCH outbound.
 * @param {string} name @param {any} node
 */
export function isUnlockLeaf(name, node) {
    return !!name && !!node?.type && isRealOutboundNode(name, node) && leafNodes([{ ...node, name }]).length === 1;
}

/** The Stop button at the row's end (stops whichever node is being checked). */
const stopButton = () => `<button type="button" class="ul-entry-side" data-entry="stop" title="${escapeAttr(t('unlockStop'))}" aria-label="${escapeAttr(t('unlockStop'))}">${ICONS.stop}</button>`;

/**
 * The row's end button once this node has a result: check again, or, while
 * another node is being checked, Stop for that run (so Home keeps its way to
 * cancel a comparison).
 * @param {string} leaf
 */
function endButton(leaf) {
    if (isUnlockBusy() && activeUnlockLeaf() !== leaf) return stopButton();
    return `<button type="button" class="ul-entry-side" data-entry="rerun" title="${escapeAttr(t('unlockRerun'))}" aria-label="${escapeAttr(t('unlockRerun'))}" ${isUnlockBusy() ? 'disabled' : ''}>${ICONS.retry}</button>`;
}

/** Last markup drawn in the Home row, so unchanged repaints are skipped. */
let lastPaint = '';

const home = {
    leaf: '',
    /** @type {() => NodeRef[]} */
    nodes: () => [],
};

/**
 * Called by the console page whenever the card shows a node.
 * @param {string} leaf
 * @param {() => NodeRef[]} [nodes] the switchable nodes, for the page's node picker
 * @param {any} [node] the shown node's record (without it the row is not offered)
 */
export function setHomeUnlockNode(leaf, nodes, node) {
    // DIRECT, REJECT and the like have no exit to check: no row for them,
    // under their built-in names or as local outbounds of those types (or a
    // group whose node has not resolved yet). Without the node's record
    // there is no telling a leaf from such a name: no row either.
    // The same test as the page's node picker (`leafNodes`): a PASS-RULE or
    // REMATCH outbound is not a node either.
    const real = !!node && isUnlockLeaf(leaf, node);
    home.leaf = leaf && real && !SPECIAL_PROXY_NAMES.has(leaf.toUpperCase()) ? leaf : '';
    // The record may have been read before the card's other awaits, so it
    // can predate a run's own confirmation: a node it shows with another
    // adapter is read again, and only that fresh read drops results.
    if (home.leaf && node) reconcileUnlockResults({ [home.leaf]: node }, { cached: true });
    if (nodes) home.nodes = nodes;
    paintHomeEntry();
}

/** Open the page for the Home card's node. @param {boolean} [start] */
function openFromHome(start = false) {
    openUnlockPage({ leaf: home.leaf, nodes: leafNodes(home.nodes()), mode: 'single', from: 'home', start });
}

/**
 * The Home row's progress, result or failure, spoken through a status region
 * kept beside the row: the row's own markup is replaced on every repaint,
 * and a region replaced with it announces nothing.
 * @param {string} text
 * @param {HTMLElement} host
 */
function announceHome(text, host) {
    let live = document.getElementById('dz-node-unlock-status');
    if (!live) {
        if (!text || !host.parentElement) return;
        live = document.createElement('span');
        live.id = 'dz-node-unlock-status';
        live.className = 'sr-only';
        live.setAttribute('role', 'status');
        live.setAttribute('aria-live', 'polite');
        host.after(live);
    }
    if (live.textContent !== text) live.textContent = text;
}

/**
 * The row's words for checks left without an answer: how many, and, when
 * some failed and others were only stopped, how many of each, so a screen
 * reader hears both marks the row draws with their counts.
 * @param {ReturnType<typeof progressOf>} prog
 * @param {number} unfinished
 */
function partialText(prog, unfinished) {
    if (unfinished <= 0) return '';
    if (prog.failed <= 0) return `${t('unlockCancelledNote')} ${t('unlockStoppedMark', { n: unfinished })}`;
    const all = t('unlockPartialFail', { n: unfinished });
    if (unfinished <= prog.failed) return all;
    return `${all} ${t('unlockFailedMark', { n: prog.failed })} ${t('unlockStoppedMark', { n: unfinished - prog.failed })}`;
}

/**
 * What the finished row says, as its button's label does.
 * @param {import('./runner.js').NodeRun | undefined} run
 * @param {ReturnType<typeof progressOf>} prog
 */
function homeDoneText(run, prog) {
    const results = run ? [...run.items.values()].map((i) => i.result).filter(Boolean) : [];
    const c = countOutcomes(/** @type {any[]} */ (results));
    const unfinished = prog.total - results.length;
    const partial = partialText(prog, unfinished);
    const done = t('unlockEntryDoneAria', { ok: c.ok, denied: c.denied, originals: c.originals, pending: c.pending });
    return partial ? `${partial} ${done}` : done;
}

/** Draw the Home card row. Safe to call often: it rewrites only its own row. */
export function paintHomeEntry() {
    const host = document.getElementById('dz-node-unlock');
    if (!host) return;
    const leaf = home.leaf;
    const run = leaf ? unlockRunOf(leaf) : undefined;
    const prog = progressOf(run);
    let html;
    let state;
    if (!leaf) {
        state = 'none';
        html = '';
    } else if (run && (run.state === 'running' || run.state === 'queued')) {
        state = 'running';
        const label = run.state === 'queued' ? t('unlockEntryQueued') : t('unlockEntryRunning', { done: prog.finished, total: prog.total });
        html = `
        <button type="button" class="ul-entry-main" data-entry="open" aria-label="${escapeAttr(`${label}. ${t('unlockEntryOpen')}`)}">
            <span class="ul-entry-icon">${ICONS.spin}</span>
            <span class="ul-entry-text"><b>${escapeHtml(label)}</b></span>
            <span class="ul-entry-go" aria-hidden="true"><span>${escapeHtml(t('unlockEntryView'))}</span>${ICONS.chevron}</span>
            <span class="ul-entry-bar" aria-hidden="true"><i style="--p:${(prog.fraction * 100).toFixed(1)}%"></i></span>
        </button>
        ${stopButton()}`;
    } else if (run && run.state === 'error') {
        state = 'error';
        html = `
        <button type="button" class="ul-entry-main" data-entry="open">
            <span class="ul-entry-icon is-failed">${ICONS.failed}</span>
            <span class="ul-entry-text"><b>${escapeHtml(t('unlockEntryError'))}</b></span>
            <span class="ul-entry-go"><span>${escapeHtml(t('unlockEntryView'))}</span>${ICONS.chevron}</span>
        </button>
        ${endButton(leaf)}`;
    } else if (run && (run.state === 'done' || run.state === 'cancelled')) {
        state = 'done';
        const results = [...run.items.values()].map((i) => i.result).filter(Boolean);
        const c = countOutcomes(/** @type {any[]} */ (results));
        const counts = OUTCOMES.map((o) => `<span class="ul-entry-count" data-outcome="${o}"${c[o] ? '' : ' data-zero'} title="${escapeAttr(t(`unlockOutcome${o[0].toUpperCase()}${o.slice(1)}`))}">${outcomeIcon(o)}<b>${c[o]}</b></span>`).join('');
        // A stopped or partly failed run is not a complete result: the
        // checks without an answer are shown as such.
        const unfinished = prog.total - results.length;
        // A failure left among them is shown as one; rows only stopped (also
        // those left after their failed neighbours were retried) as stopped.
        const anyFailed = prog.failed > 0;
        const partial = partialText(prog, unfinished);
        // Each kind keeps its own count: failed rows under the failure mark,
        // stopped ones under the stop mark.
        const stopped = Math.max(0, unfinished - prog.failed);
        // Each mark's tooltip names its own kind's count.
        const failedNote = anyFailed ? t('unlockFailedMark', { n: prog.failed }) : '';
        const stoppedNote = stopped > 0 ? t('unlockStoppedMark', { n: stopped }) : '';
        const marks = [
            anyFailed ? `<span class="ul-entry-partial" data-kind="failed" aria-hidden="true" title="${escapeAttr(failedNote)}">${ICONS.failed}${prog.failed}</span>` : '',
            stopped > 0 ? `<span class="ul-entry-partial" data-kind="stopped" aria-hidden="true" title="${escapeAttr(stoppedNote)}">${ICONS.cancelled}${stopped}</span>` : '',
        ].join('');
        const doneAria = t('unlockEntryDoneAria', { ok: c.ok, denied: c.denied, originals: c.originals, pending: c.pending });
        html = `
        <button type="button" class="ul-entry-main" data-entry="open"${partial ? ' data-partial' : ''} title="${escapeAttr(t('unlockEntryOpen'))}" aria-label="${escapeAttr(partial ? `${partial} ${doneAria}` : doneAria)}">
            <span class="ul-entry-icon">${ICONS.lock}</span>
            <span class="ul-entry-counts" aria-hidden="true">${counts}</span>
            ${partial ? marks : ''}
            <span class="ul-entry-go" aria-hidden="true"><span>${escapeHtml(t('unlockEntryView'))}</span>${ICONS.chevron}</span>
        </button>
        ${endButton(leaf)}`;
    } else {
        state = 'idle';
        const busyElsewhere = isUnlockBusy() && activeUnlockLeaf() !== leaf;
        // Another node is being checked: its Stop stays reachable from here.
        const stop = busyElsewhere ? stopButton() : '';
        html = `
        <button type="button" class="ul-entry-main" data-entry="start" ${busyElsewhere ? 'aria-disabled="true"' : ''}>
            <span class="ul-entry-icon">${ICONS.lock}</span>
            <span class="ul-entry-text"><b>${escapeHtml(t('unlockEntryIdle'))}</b><small><span class="ul-dot" aria-hidden="true">·</span>${escapeHtml(t('unlockEntryIdleHint', { n: SERVICES.length }))}</small></span>
            <span class="ul-entry-go is-cta"><span>${escapeHtml(t('unlockEntryStart'))}</span>${ICONS.chevron}</span>
        </button>${stop}`;
    }
    announceHome(state === 'running' ? (run?.state === 'queued' ? t('unlockEntryQueued') : t('unlockEntryRunning', { done: prog.finished, total: prog.total }))
        : state === 'done' ? homeDoneText(run, prog)
            : state === 'error' ? t('unlockEntryError') : '', host);
    const key = `${state}|${html}`;
    if (lastPaint === key && host.isConnected && host.dataset.state === state) return;
    const hadFocus = host.contains(document.activeElement) ? /** @type {HTMLElement} */ (document.activeElement).dataset.entry : null;
    lastPaint = key;
    host.dataset.state = state;
    host.hidden = state === 'none';
    // eslint-disable-next-line no-unsanitized/property -- dynamic values escaped above
    host.innerHTML = html; // nosemgrep: js-innerhtml-assignment
    if (hadFocus) {
        // The same action, else another in the row; when the row itself is
        // gone (the card now shows DIRECT or a group), the card's node
        // picker, so focus does not fall to the page.
        const next = /** @type {HTMLElement | null} */ (host.querySelector(`[data-entry="${hadFocus}"]`) || host.querySelector('[data-entry]'))
            ?? (host.hidden ? document.getElementById('dz-node-picker-btn') : null);
        next?.focus();
    }
}

/** Wire the Home row (delegated, so repaints keep working). */
export function initUnlockEntries() {
    document.addEventListener('click', (e) => {
        const el = e.target instanceof Element ? /** @type {HTMLElement | null} */ (e.target.closest('#dz-node-unlock [data-entry]')) : null;
        if (!el || el.hasAttribute('disabled') || el.getAttribute('aria-disabled') === 'true') return;
        switch (el.dataset.entry) {
            case 'start': startUnlockCheck([home.leaf]); break;
            case 'stop': void cancelUnlockCheck(); break;
            case 'rerun': startUnlockCheck([home.leaf]); break;
            case 'open': openFromHome(); break;
            default: break;
        }
    });
    onUnlockChange(() => paintHomeEntry());
    Bus.on(Events.LANGUAGE_CHANGED, () => {
        lastPaint = '';
        paintHomeEntry();
        rerenderUnlockPage();
    });
    // A new core, a reload or invalidated diagnostics may route the same node
    // names elsewhere: results no longer hold (as for the speed and exit results).
    // After a restart or a reload the open page's node and comparison
    // selection named the old runtime's nodes: nothing starts from it until
    // it gets the current candidates. (An invalidation that confirms the
    // selections were kept keeps them; see below.)
    // The Home row's node is retired too: Start and Open come back once
    // the card names a node of the current runtime.
    const reset = () => {
        resetUnlockResults();
        retireUnlockSelection();
        home.leaf = '';
        paintHomeEntry();
    };
    Bus.on(Events.CORE_RESTARTED, reset);
    Bus.on(Events.DIAGNOSTICS_INVALIDATED, (/** @type {any} */ data) => {
        resetUnlockResults();
        // Unless the event says the selections were kept, the Home card reads
        // its node again: the row offers no Start until that read names it.
        if (data?.selectionsPreserved === true && data?.rulesChanged === false) return;
        // Without that confirmation (a reload seen only as a generation
        // change) the page's node and comparison may name nodes that are gone
        // or reused: nothing starts from them until the page is reopened.
        retireUnlockSelection();
        home.leaf = '';
        paintHomeEntry();
    });
    Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => {
        if (data?.reloaded || data?.restoreRuntime) reset();
    });
}

/**
 * Proxies page: check one node from its card.
 * @param {string} name
 * @param {NodeRef[]} nodes
 */
export function openUnlockForNode(name, nodes) {
    const leaves = leafNodes(nodes);
    // Only a node the page's picker offers: an outbound with no exit of its
    // own is not checked, whichever button asked.
    if (!leaves.some((n) => n.name === name)) return;
    openUnlockPage({ leaf: name, nodes: leaves, mode: 'single', from: 'proxies', start: !unlockRunOf(name) });
}

/** Nodes a comparison starts with. */
const COMPARE_DEFAULT = 6;

/**
 * Proxies header: compare the group's nodes.
 * @param {NodeRef[]} nodes
 * @param {string} current
 */
export function openUnlockCompare(nodes, current) {
    const leaves = leafNodes(nodes);
    // The group may route to DIRECT, REJECT or another outbound with no exit
    // of its own: it is neither a column nor the page's node.
    const own = leaves.some((n) => n.name === current) ? current : '';
    const picked = leaves.slice(0, COMPARE_DEFAULT).map((n) => n.name);
    if (own) {
        // Lead with the node in use, wherever it was, keeping the default
        // at six and the others in their order.
        const index = picked.indexOf(own);
        if (index >= 0) picked.splice(index, 1);
        else if (picked.length >= COMPARE_DEFAULT) picked.pop();
        picked.unshift(own);
    }
    openUnlockPage({ leaf: own || leaves[0]?.name, nodes: leaves, mode: 'compare', from: 'proxies', picked });
}

/** Lock glyph for a node card action (static markup). */
export const UNLOCK_ACTION_ICON = ICONS.lock;
