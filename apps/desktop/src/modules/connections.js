// @ts-check
/**
 * Connections Module
 *
 * Manages the active/closed connections view with real-time polling,
 * delta-based cumulative tracking, tab switching, search, and bulk actions.
 *
 * Dependencies (imported):
 *   - getConnections, closeConnection, closeAllConnections from ../kernel-client.js
 *   - showNotification from ../ui/notifications.js
 *   - translations, currentLang, applyTranslations from ../i18n.js
 *   - escapeHtml from ../utils/sanitize.js
 *   - formatBytes, formatSpeed from ../utils/format.js
 *   - connectionsLogger from ../utils/logger.js
 *
 * Exports:
 *   - initConnectionsPage()
 *   - destroyConnectionsPage()
 */

import { isCoreReachable } from '../api.js';
import { getConnections, closeConnection, closeAllConnections } from '../kernel-client.js';
import { showNotification } from '../ui/notifications.js';
import { translations, currentLang, applyTranslations, t as tFmt } from '../i18n.js';
import { escapeHtml } from '../utils/sanitize.js';
import { formatBytes, formatSpeed } from '../utils/format.js';
import { connectionsLogger } from '../utils/logger.js';
import { Bus, Events } from '../ui/events.js';
import { reconcileKeyedList, resetKeyedList } from '../utils/keyed-list.js';
import { toError } from '../types/guards.js';
import { dialogLeave } from '../ui/dialog-motion.js';
import { reserveLabelWidth, setReservedLabel } from '../ui/reserve-width.js';
import { setPauseGlyph, setSvgContent } from '../ui/icons.js';
import { observeEdgeFade } from '../utils/edge-fade.js';

// ============================================
// State
// ============================================

/** @type {number|null} */
let connectionsPollTimer = null;
let connectionsSearchQuery = '';
/** @type {any[]} */
let cachedConnections = [];
/** Whether a poll has answered yet: before it, an empty active list is unknown, not empty. */
let activeLoaded = false;
/** @type {any[]} */
let closedConnections = [];
let currentConnTab = 'active'; // 'active' | 'closed'
const MAX_CLOSED_CONNS = 200;

/**
 * Connections closed (and archived) by the user. A poll that was already in
 * flight still lists them; drop them from it so they are not shown as active
 * again and archived twice. An id leaves the set once the core stops listing it.
 * @type {Set<string>}
 */
const userClosedIds = new Set();

/** Sort state: { key: string, dir: 'asc'|'desc' } or null */
/** @type {{ key: string, dir: string } | null} */
let connSortState = null;

/** @type {Record<string, {dl: number, ul: number, prevDl: number, prevUl: number, seenAt: number, prevTs: number, dlSpeed: number, ulSpeed: number}>} */
let connAccumulators = {};

/** Currently viewed connection in detail panel (for live refresh) */
/** @type {string|null} */
let activeDetailConnId = null;
/** @type {string|null} */
let activeDetailMode = null;

/** Refresh paused by the user (Pause button). */
let _connPaused = false;
/** Bumped on each Pause, so a request already in flight does not move the frozen rows. */
let _pauseGen = 0;

/**
 * The fetch in flight and its page generation (null when none): a second
 * fetch of the same page joins it instead of starting another, while a fetch
 * left over from a destroyed page does not hold back the new page's first one.
 * @type {{ generation: number, done: Promise<void> }|null}
 */
let fetchInFlight = null;

/** Grand totals (kept for future use) */
let _totalDownloaded = 0;
let _totalUploaded = 0;

/** @type {Function|null} */
let _unsubI18n = null;
/** @type {Function|null} */
let _unsubTheme = null;
/**
 * Page lifecycle generation, bumped on every init and destroy: poll callbacks
 * and fetch responses from an earlier generation are dropped.
 */
let _pollGeneration = 0;
/** Whether the page is open (initialized and not destroyed since). */
let _pageOpen = false;
/** @type {(() => void) | null} Visibility change handler, cleaned up on destroy. */
let _visibilityHandler = null;

// HTML template for the connections page (injected into DOM on init)
const PAGE_HTML = `
<header class="flex items-center justify-between relative z-10 shrink-0">
    <div>
        <h2 class="text-2xl font-light text-[var(--text-primary)]" data-i18n="connectionsTitle">Connections</h2>
    </div>
    <!-- conn-actions: in a narrow window (or at a large UI scale) the group may shrink
         (styles.css), so the search field gives up width instead of pushing the buttons past the edge -->
    <div class="conn-actions flex items-center gap-3">
        <!-- Search -->
        <label class="search-field conn-search" for="connections-search-input">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/></svg>
            <input type="search" id="connections-search-input" autocomplete="off" spellcheck="false" placeholder="Search connections…" data-i18n-placeholder="searchConnections" aria-label="Search connections…" data-i18n-aria-label="searchConnections">
            <button id="connections-search-clear" type="button" class="search-field-clear hidden" data-i18n-title="clearSearch" data-i18n-aria-label="clearSearch" title="Clear search" aria-label="Clear search">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" aria-hidden="true"><path d="M18 6 6 18M6 6l12 12"/></svg>
            </button>
        </label>
        <!-- Close All / Clear All Button -->
        <button id="close-all-conns-btn" class="btn-danger">
            <svg id="action-btn-icon" class="w-3.5 h-3.5" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" aria-hidden="true"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
            <span id="action-btn-text" data-i18n="closeAll">Close All</span>
        </button>
        <!-- Pause / resume the 2 s refresh (rows stop moving so one can be clicked) -->
        <button id="pause-conns-btn" type="button" class="btn-ghost" aria-pressed="false">
            <svg class="w-3.5 h-3.5" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="6" y="5" width="4" height="14" rx="1"/><rect x="14" y="5" width="4" height="14" rx="1"/></svg>
            <span id="pause-conns-text" data-i18n="pause">Pause</span>
        </button>
    </div>
</header>

<!-- Connection List Container with Tabs -->
<div id="connections-list-container" data-conn-page="1" class="glass-card flex-1 overflow-hidden relative z-10 flex flex-col min-h-0">
    <!-- Tab Bar + Table Header -->
    <div class="shrink-0">
        <!-- Tabs -->
        <div class="flex items-center px-4 pt-4 pb-1 gap-2">
            <div class="seg-tabs" role="tablist">
                <button type="button" id="conn-tab-active" role="tab" aria-selected="true" class="conn-tab seg-tab active" data-i18n="activeTab">Active</button>
                <button type="button" id="conn-tab-closed" role="tab" aria-selected="false" class="conn-tab seg-tab"><span data-i18n="closedTab">Closed</span><span id="conn-tab-closed-count" class="tabular-nums"></span></button>
            </div>
            <div class="flex-1"></div>
            <!-- One quiet line instead of the old 4-card stats bar: count · ↓ total · ↑ total -->
            <span id="conn-load-error" class="conn-summary" hidden></span>
            <span id="conn-summary" class="conn-summary tabular-nums">
                <span id="stat-total">0</span>
                <span class="conn-summary-num text-download">↓ <span id="stat-dl-total">0 B</span></span>
                <span class="conn-summary-num text-upload">↑ <span id="stat-ul-total">0 B</span></span>
            </span>
        </div>
        <!-- Table Header (clickable for sort). Two lines per column mirror the two-line rows. -->
        <div class="conn-grid conn-head" id="conn-table-header">
            <div class="conn-head-cell">
                <span class="sortable" role="button" tabindex="0" aria-pressed="false" data-sort="host" data-i18n="hostCol">Host</span>
            </div>
            <div class="conn-head-cell">
                <span class="sortable" role="button" tabindex="0" aria-pressed="false" data-sort="rule" data-i18n="ruleCol">Rule</span>
                <span class="sortable conn-head-sub" role="button" tabindex="0" aria-pressed="false" data-sort="chains" data-i18n="chainsCol">Chains</span>
            </div>
            <div class="conn-head-cell conn-num">
                <span class="sortable" id="conn-head-dl" role="button" tabindex="0" aria-pressed="false" data-sort="dlSpeed" data-i18n="dlSpeedCol">↓ Speed</span>
                <span class="sortable conn-head-sub" role="button" tabindex="0" aria-pressed="false" data-sort="dlTotal" data-i18n="dlTotalCol">↓ Total</span>
            </div>
            <div class="conn-head-cell conn-num">
                <span class="sortable" id="conn-head-ul" role="button" tabindex="0" aria-pressed="false" data-sort="ulSpeed" data-i18n="ulSpeedCol">↑ Speed</span>
                <span class="sortable conn-head-sub" role="button" tabindex="0" aria-pressed="false" data-sort="ulTotal" data-i18n="ulTotalCol">↑ Total</span>
            </div>
        </div>
    </div>
    <!-- List Body -->
    <div id="connections-list" data-smooth-scroll data-edge-fade class="flex-1 overflow-y-auto custom-scrollbar py-1 pb-1 space-y-0.5 px-2">
        <!-- Empty State (Active): hidden until the first poll answers, so an
             unloaded list never flashes "No active connections". -->
        <div id="connections-empty" class="empty-state hidden">
            <div class="empty-state-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M4 17l6-6-6-6"/><path d="M12 19h8"/></svg></div>
            <p class="empty-state-title" data-i18n="noConnections">No active connections</p>
            <p class="empty-state-detail" data-i18n="noConnectionsHint">Connections will appear here as traffic flows through the proxy</p>
        </div>
        <!-- Empty State (Closed) -->
        <div id="connections-closed-empty" class="empty-state hidden">
            <div class="empty-state-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/><polyline points="22 4 12 14.01 9 11.01"/></svg></div>
            <p class="empty-state-title" data-i18n="noClosedConns">No closed connections yet</p>
            <p class="empty-state-detail" data-i18n="noClosedConnsHint">Closed connections will appear here after you close them</p>
        </div>
    </div>
</div>
`;

// ============================================
// Public API
// ============================================

/**
 * Initialize the Connections page.
 * Injects HTML template into container, binds events, starts polling.
 */
export function initConnectionsPage() {
    const container = document.querySelector('[data-page="connections"]');
    if (!container) return;

    // Inject template if not already present
    if (!document.querySelector('[data-conn-page]')) {
        // eslint-disable-next-line no-unsanitized/property -- static HTML template (PAGE_HTML is a hardcoded string)
        container.innerHTML = PAGE_HTML; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        // Apply i18n translations to newly injected DOM elements
        applyTranslations();
        // The page may already be on screen (entered again once the core is
        // up), so the page-switch refresh has passed: show the list's fades now.
        const list = document.getElementById('connections-list');
        if (list) observeEdgeFade(list);
        // The header unfolded (ui/header-fit.js): a bulk-action label that
        // was clipped while folded can be measured and its width reserved now,
        // even while the list is paused and no poll re-syncs it.
        container.querySelector(':scope > header')?.addEventListener('headerfit', () => {
            const slot = /** @type {HTMLElement | null} */ (document.getElementById('action-btn-text'));
            if (!slot?.dataset.reservedFor?.startsWith('folded\u0000')) return;
            delete slot.dataset.reservedFor;
            const list = currentConnTab === 'active' ? cachedConnections : closedConnections;
            syncCloseMatchingButton(filterConnsBySearch(list).length);
        });
    }

    // Clear any existing poll
    if (connectionsPollTimer != null) {
        clearTimeout(connectionsPollTimer);
        connectionsPollTimer = null;
    }
    _pollGeneration++;
    _pageOpen = true;
    // What the last visit polled is stale: until this visit's first answer,
    // an empty active list is unknown, not "no active connections".
    activeLoaded = false;

    bindConnectionsEvents();
    bindConnTabEvents();
    // The page keeps its DOM across visits: redraw what it shows for this
    // visit now, so a "no active connections" left by the last one does not
    // stay up until the first poll answers.
    renderConnectionList(
        currentConnTab === 'active' ? cachedConnections : closedConnections,
        currentConnTab,
    );
    void fetchAndRenderConnections();

    // Re-apply sort arrows when i18n/theme changes wipe header text.
    // initConnectionsPage() runs on every visit, so drop the previous
    // subscriptions first instead of stacking a new pair each time.
    if (_unsubI18n) { _unsubI18n(); _unsubI18n = null; }
    if (_unsubTheme) { _unsubTheme(); _unsubTheme = null; }
    _unsubI18n = Bus.on(Events.I18N_APPLIED, () => {
        updateSortIndicators();
        // The counted "Close N matching" label is not translated by the
        // i18n pass (no data-i18n); rebuild it now rather than at the next
        // poll, which never comes while the list is paused.
        const list = currentConnTab === 'active' ? cachedConnections : closedConnections;
        syncCloseMatchingButton(filterConnsBySearch(list).length);
    });
    _unsubTheme = Bus.on(Events.THEME_MODE_CHANGED, () => updateSortIndicators());

    // Auto-refresh: 2s when core is reachable, 15s when unreachable
    // Using recursive setTimeout to dynamically adjust interval
    const generation = _pollGeneration;
    function schedulePoll() {
        const interval = isCoreReachable() ? 2000 : 15000;
        connectionsPollTimer = setTimeout(async () => {
            // Skip if a new init invalidated this generation
            if (generation !== _pollGeneration) return;
            const pageEl = document.querySelector('[data-page="connections"]');
            if (pageEl && !pageEl.classList.contains('hidden') && !document.hidden) {
                if (!_connPaused) await fetchAndRenderConnections();
            } else {
                // Window or page is hidden — pause the poll loop entirely.
                // The visibilitychange handler will restart it when appropriate.
                connectionsPollTimer = null;
                return;
            }
            // Only schedule next poll if not destroyed during await
            if (connectionsPollTimer != null && generation === _pollGeneration) {
                schedulePoll();
            }
        }, interval);
    }
    schedulePoll();

    // Restart polling when the window becomes visible again
    if (_visibilityHandler) {
        document.removeEventListener('visibilitychange', _visibilityHandler);
    }
    _visibilityHandler = () => {
        const pageEl = document.querySelector('[data-page="connections"]');
        const isPageActive = pageEl && !pageEl.classList.contains('hidden');
        if (!document.hidden && isPageActive && connectionsPollTimer == null && generation === _pollGeneration) {
            if (!_connPaused) void fetchAndRenderConnections();
            schedulePoll();
        }
    };
    document.addEventListener('visibilitychange', _visibilityHandler);
}


/**
 * Clean up resources when navigating away.
 */
export function destroyConnectionsPage() {
    Bus.emit(Events.CONNECTIONS_PAGE_LEFT);
    // Invalidate poll callbacks and requests still in flight for this page.
    _pollGeneration++;
    _pageOpen = false;
    closeOpenConnDetail?.();
    if (connectionsPollTimer != null) {
        clearTimeout(connectionsPollTimer);
        connectionsPollTimer = null;
    }
    if (_visibilityHandler) {
        document.removeEventListener('visibilitychange', _visibilityHandler);
        _visibilityHandler = null;
    }
    if (_unsubI18n) { _unsubI18n(); _unsubI18n = null; }
    if (_unsubTheme) { _unsubTheme(); _unsubTheme = null; }
}

// ============================================
// Tab Switching
// ============================================

function bindConnTabEvents() {
    const activeClone = bindOnce(document.getElementById('conn-tab-active'));
    const closedClone = bindOnce(document.getElementById('conn-tab-closed'));

    if (activeClone) activeClone.addEventListener('click', () => switchConnTab('active'));
    if (closedClone) closedClone.addEventListener('click', () => switchConnTab('closed'));
}

/** @param {string} tab */
function switchConnTab(tab) {
    currentConnTab = tab;
    updateConnStats(cachedConnections);
    // Closed tab: the speed columns become "Duration" / "Closed at".
    const tt = /** @type {any} */ (translations)[currentLang] ?? {};
    const headDl = document.getElementById('conn-head-dl');
    const headUl = document.getElementById('conn-head-ul');
    if (headDl) { headDl.dataset.i18n = tab === 'closed' ? 'connDurationCol' : 'dlSpeedCol'; headDl.textContent = tab === 'closed' ? (tt.connDurationCol || 'Duration') : (tt.dlSpeedCol || '↓ Speed'); }
    if (headUl) { headUl.dataset.i18n = tab === 'closed' ? 'connClosedAtCol' : 'ulSpeedCol'; headUl.textContent = tab === 'closed' ? (tt.connClosedAtCol || 'Closed at') : (tt.ulSpeedCol || '↑ Speed'); }
    const activeTab = document.getElementById('conn-tab-active');
    const closedTab = document.getElementById('conn-tab-closed');
    const actionBtn = document.querySelector('button#close-all-conns-btn');
    const actionIcon = document.getElementById('action-btn-icon');
    const actionText = document.getElementById('action-btn-text');
    const t = /** @type {any} */ (translations)[currentLang] ?? {};

    // Control nav icon animation: play on active, pause on closed
    const navEl = document.querySelector('[data-nav="connections"]');
    if (navEl) {
        navEl.classList.toggle('conn-nav-paused', tab !== 'active');
    }

    if (tab === 'active') {
        activeTab?.classList.add('active');
        closedTab?.classList.remove('active');
        activeTab?.setAttribute('aria-selected', 'true');
        closedTab?.setAttribute('aria-selected', 'false');

        if (actionBtn instanceof HTMLButtonElement) {
            actionBtn.className = 'btn-danger';
            actionBtn.disabled = false;
            actionBtn.removeAttribute('aria-busy');
            if (actionIcon) { actionIcon.classList.remove('animate-spin'); actionIcon.innerHTML = '<line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/>'; }
            if (actionText) {
                actionText.textContent = t.closeAll || 'Close All';
                actionText.setAttribute('data-i18n', 'closeAll');
                delete actionText.dataset.idleI18n;
                reserveLabelWidth(actionText, [actionText.textContent, t.closing || 'Closing…']);
            }
            // Back on Active while its Close All still runs: keep it busy, as
            // clicks are ignored until that close ends.
            if (_bulkCloseInFlight) setButtonLoading(actionBtn, t, 'closing');
        }
    } else {
        closedTab?.classList.add('active');
        activeTab?.classList.remove('active');
        closedTab?.setAttribute('aria-selected', 'true');
        activeTab?.setAttribute('aria-selected', 'false');

        if (actionBtn instanceof HTMLButtonElement) {
            actionBtn.className = 'btn-warning';
            actionBtn.disabled = false;
            actionBtn.removeAttribute('aria-busy');
            if (actionIcon) { actionIcon.classList.remove('animate-spin'); actionIcon.innerHTML = '<polyline points="3 6 5 6 21 6"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/><line x1="10" y1="11" x2="10" y2="17"/><line x1="14" y1="11" x2="14" y2="17"/>'; }
            if (actionText) {
                actionText.textContent = t.clearAll || 'Clear All';
                actionText.setAttribute('data-i18n', 'clearAll');
                delete actionText.dataset.idleI18n;
                reserveLabelWidth(actionText, [actionText.textContent, t.clearing || 'Clearing…']);
            }
            // Close All still archiving into this history: clearing now would
            // race it, so the button stays busy until that close ends.
            if (_bulkCloseInFlight) setButtonLoading(actionBtn, t, 'closing');
        }
    }

    renderConnectionList(
        tab === 'active' ? cachedConnections : closedConnections,
        tab === 'active' ? 'active' : 'closed'
    );
}

// ============================================
// Event Bindings
// ============================================

function bindConnectionsEvents() {
    const searchClone = bindOnce(document.getElementById('connections-search-input'));
    const closeAllClone = bindOnce(document.getElementById('close-all-conns-btn'));

    if (searchClone) {
        searchClone.addEventListener('input', (e) => {
            const target = /** @type {HTMLInputElement} */ (e.target);
            connectionsSearchQuery = target.value.trim().toLowerCase();
            document.getElementById('connections-search-clear')?.classList.toggle('hidden', target.value === '');
            renderConnectionList(
                currentConnTab === 'active' ? cachedConnections : closedConnections,
                currentConnTab
            );
        });
    }

    const searchClearClone = bindOnce(document.getElementById('connections-search-clear'));
    if (searchClearClone) searchClearClone.addEventListener('click', clearConnectionsSearch);

    if (closeAllClone) {
        closeAllClone.addEventListener('click', () => {
            if (currentConnTab === 'closed') void handleClearClosedConnections();
            else void handleCloseAllConnections();
        });
    }

    const pauseBtn = bindOnce(document.getElementById('pause-conns-btn'));
    if (pauseBtn) {
        const syncPauseButton = () => {
            const t = /** @type {any} */ (translations)[currentLang] ?? {};
            pauseBtn.setAttribute('aria-pressed', String(_connPaused));
            const label = document.getElementById('pause-conns-text');
            if (label) {
                label.dataset.i18n = _connPaused ? 'resume' : 'pause';
                setReservedLabel(label, _connPaused ? (t.resume || 'Resume') : (t.pause || 'Pause'), [t.pause || 'Pause', t.resume || 'Resume']);
            }
            // The glyph says what a click does: play while paused, pause while live.
            setPauseGlyph(pauseBtn.querySelector(':scope > svg'), _connPaused);
        };
        // Re-entering the page starts live again; the kept button must say so too.
        _connPaused = false;
        syncPauseButton();
        pauseBtn.addEventListener('click', () => {
            _connPaused = !_connPaused;
            if (_connPaused) _pauseGen++;
            syncPauseButton();
            // A fetch already in flight began before the resume (its list
            // may be dropped as paused): a fresh one follows it, unless the
            // page was left (or left and opened again) meanwhile.
            if (!_connPaused) resumeFetch(_pollGeneration);
        });
    }

    // Bind sortable header clicks
    bindHeaderSortEvents();
}

// ============================================
// Core Data Pipeline
// ============================================

/**
 * Archive a closed connection unless the Closed list already holds it.
 * @param {any} conn
 * @param {number} at
 */
function archiveConnectionOnce(conn, at) {
    if (!closedConnections.some((/** @type {any} */ c) => c.id === conn.id)) {
        closedConnections.unshift(archiveConnection(conn, at));
    }
}

/**
 * Fetch and render the list, or wait for the fetch of this page already in
 * flight, so a caller that awaits it sees the list that fetch renders.
 * @returns {Promise<void>}
 */
function fetchAndRenderConnections() {
    const generation = _pollGeneration;
    if (fetchInFlight?.generation === generation) return fetchInFlight.done;
    const done = fetchAndRenderOnce(generation).finally(() => {
        // A newer page's fetch may have started meanwhile; leave its mark.
        if (fetchInFlight?.done === done) fetchInFlight = null;
    });
    fetchInFlight = { generation, done };
    return done;
}

/**
 * The list in a `/connections` reply. A body without a connection list is no
 * answer and throws; the core always sends the key, as `null` when no
 * connection is open.
 * @param {unknown} data
 * @returns {any[]}
 */
function listedConnections(data) {
    if (data == null || typeof data !== 'object' || !('connections' in data)) {
        throw new Error('Malformed connections response');
    }
    const listed = /** @type {any} */ (data).connections;
    if (listed == null) return [];
    if (!Array.isArray(listed)) throw new Error('Malformed connections response');
    return listed;
}

/**
 * The connections the core lists, minus the ones the user closed here (a
 * poll in flight during a close may still list them). A closed id the core
 * no longer lists is forgotten.
 * @param {any[]} rawConns
 * @returns {any[]}
 */
function withoutUserClosed(rawConns) {
    if (userClosedIds.size === 0) return rawConns;
    const listed = new Set(rawConns.map(/** @param {any} c */ (c) => c.id));
    for (const id of userClosedIds) if (!listed.has(id)) userClosedIds.delete(id);
    return userClosedIds.size > 0
        ? rawConns.filter(/** @param {any} c */ (c) => !userClosedIds.has(c.id))
        : rawConns;
}

/**
 * Archive every cached connection the core no longer lists.
 * @param {any[]} incomingConns
 * @param {number} now
 */
function archiveDeadConnections(incomingConns, now) {
    const aliveIds = new Set(incomingConns.map(/** @param {any} c */ (c) => c.id));
    for (const oldConn of cachedConnections) {
        if (!aliveIds.has(oldConn.id)) {
            closedConnections.unshift(archiveConnection(oldConn, now));
            // Bound shifts during large disconnect bursts: older entries would
            // be discarded by the final history limit anyway.
            if (closedConnections.length > MAX_CLOSED_CONNS) closedConnections.length = MAX_CLOSED_CONNS;
            delete connAccumulators[oldConn.id];
        }
    }
    if (closedConnections.length > MAX_CLOSED_CONNS) {
        closedConnections.length = MAX_CLOSED_CONNS;
    }
}

/**
 * Update a connection's totals and speed from the core's cumulative byte
 * counters. Speed = deltaBytes / deltaTime (bytes per second).
 * @param {any} conn
 * @param {number} now
 */
function updateAccumulator(conn, now) {
    const id = conn.id;
    const curDl = conn.download ?? 0;
    const curUl = conn.upload ?? 0;
    const acc = connAccumulators[id];
    if (!acc) {
        // First time seeing this connection — baseline, speed starts at 0
        // Totals start from the core's own cumulative counters (they used to start at 0
        // when the page opened); speed still comes from the delta between polls.
        connAccumulators[id] = { dl: curDl, ul: curUl, prevDl: curDl, prevUl: curUl, seenAt: now, prevTs: now, dlSpeed: 0, ulSpeed: 0 };
        return;
    }
    const dt = (now - acc.prevTs) / 1000; // seconds since last poll

    // Positive-only delta guards against counter resets or API quirks
    const dlDelta = Math.max(0, curDl - acc.prevDl);
    const ulDelta = Math.max(0, curUl - acc.prevUl);

    acc.dl += dlDelta;
    acc.ul += ulDelta;

    // Compute instantaneous speed (bytes/sec), with smoothing for dt < 100ms edge case
    if (dt > 0.05) {
        acc.dlSpeed = dlDelta / dt;
        acc.ulSpeed = ulDelta / dt;
    }
    // else: keep previous speed (poll too fast or duplicate)

    acc.prevDl = curDl;
    acc.prevUl = curUl;
    acc.prevTs = now;
}

/** @param {any} data the core's /connections answer */
function coreTotalsOf(data) {
    // A missing counter (null, '') is not zero: Number() would read it so.
    const total = (/** @type {any} */ v) => (v === null || v === undefined || v === '' ? Number.NaN : Number(v));
    const dl = total(data?.downloadTotal);
    const ul = total(data?.uploadTotal);
    return Number.isFinite(dl) && Number.isFinite(ul) ? { dl, ul } : null;
}

/**
 * Show `message` in place of the summary line, or the summary again (null).
 * @param {string|null} message
 */
function showLoadError(message) {
    const errorEl = document.getElementById('conn-load-error');
    const summaryEl = document.getElementById('conn-summary');
    if (errorEl) {
        errorEl.textContent = message ?? '';
        errorEl.hidden = message === null;
    }
    if (summaryEl) summaryEl.hidden = message !== null;
}

/** @param {unknown} err a failed fetch of the list */
function showFetchError(err) {
    // Shown in place of the summary line until the next fetch that works
    // (the summary keeps its count and totals spans for that fetch).
    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    showLoadError(t.loadFailed || 'Failed to load connections');
    const _err = toError(err);
    // A core that cannot be reached fails every poll: shown above, logged
    // at debug level so the log is not flooded.
    if (_err.message?.includes('Failed to fetch') || _err.message?.includes('NetworkError')
        || _err.message?.startsWith('Network request failed')) {
        connectionsLogger.debug('Fetch error', err);
    } else {
        connectionsLogger.warn('Fetch error', err);
    }
}

/** @param {number} generation `_pollGeneration` when the fetch started */
async function fetchAndRenderOnce(generation) {
    try {
        const pauseGen = _pauseGen;
        const data = await getConnections();
        // The page was destroyed or re-initialized while this request was in
        // flight: its response belongs to a page that no longer exists.
        if (generation !== _pollGeneration) return;
        // Paused while this request was in flight: leave the frozen list as it is.
        if (_connPaused && pauseGen !== _pauseGen) return;
        // A body without a connection list is no answer: the rows stay as
        // they are rather than all moving to Closed. The core always sends
        // the key, as `null` when no connection is open.
        const incomingConns = withoutUserClosed(listedConnections(data));
        const now = Date.now();

        // ── Phase 1: Detect dead connections & archive them ──
        archiveDeadConnections(incomingConns, now);

        // ── Phase 2: Update accumulators (delta-based total + speed tracking) ──
        for (const conn of incomingConns) updateAccumulator(conn, now);

        cachedConnections = incomingConns;
        activeLoaded = true;

        // ── Phase 3: Update UI ──
        _coreTotals = coreTotalsOf(data);
        showLoadError(null);
        updateConnStats(incomingConns);

        renderConnectionList(
            currentConnTab === 'active' ? incomingConns : closedConnections,
            currentConnTab
        );

        updateClosedBadge();

        // ── Phase 3.5: Live-refresh detail panel if open ──
        if (activeDetailConnId) {
            refreshDetailPanel(activeDetailConnId, /** @type {string} */ (activeDetailMode));
        }

    } catch (err) {
        if (generation !== _pollGeneration) return;
        showFetchError(err);
    }
}

// ============================================
// Stats Computation
// ============================================

/** Core-wide totals from /connections (downloadTotal/uploadTotal), when the core reports them. */
/** @type {{ dl: number, ul: number } | null} */
let _coreTotals = null;

/** @param {any[]} conns */
function updateConnStats(conns) {
    const totalEl = document.getElementById('stat-total');
    const dlTotalEl = document.getElementById('stat-dl-total');
    const ulTotalEl = document.getElementById('stat-ul-total');

    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    // The Closed tab counts its history, not the live connections.
    const total = currentConnTab === 'closed' ? closedConnections.length : conns.length;

    let grandDl = 0, grandUl = 0;
    for (const acc of Object.values(connAccumulators)) {
        grandDl += acc.dl;
        grandUl += acc.ul;
    }
    for (const c of closedConnections) {
        grandDl += c.dlTotal ?? 0;
        grandUl += c.ulTotal ?? 0;
    }

    // Same totals as the home page: the core's counters since it started.
    if (_coreTotals) {
        grandDl = _coreTotals.dl;
        grandUl = _coreTotals.ul;
    }

    _totalDownloaded = grandDl;
    _totalUploaded = grandUl;

    if (totalEl) {
        // The count is bold, the unit words are not: "**12** connections".
        const [pre = '', post = ''] = (t.connCountLabel || '@@count@@ connections').split('@@count@@');
        const num = document.createElement('strong');
        num.className = 'conn-summary-count';
        num.textContent = String(total);
        totalEl.replaceChildren(pre, num, post);
    }
    if (dlTotalEl) dlTotalEl.textContent = formatBytes(grandDl);
    if (ulTotalEl) ulTotalEl.textContent = formatBytes(grandUl);
}

// ============================================
// Sorting
// ============================================

/** Keys that sort as strings (lexicographic) rather than numerically */
const SORT_TEXT_KEYS = new Set(['host', 'rule', 'chains']);

/**
 * Cache for connection lowercased search strings and sort values.
 * Connection metadata, rule, and chains are immutable per connection instance.
 * @type {WeakMap<object, { host: string, destIP: string, destPort: string, rule: string, chainsFilter: string, chainsSort: string, process: string }>}
 */
const _connSearchCache = new WeakMap();

/**
 * Get or compute lowercased search strings and text-sort values for a connection object.
 *
 * Performance optimization: Connection metadata, rule, and chains are immutable.
 * Memoizing pre-lowercased strings in a WeakMap avoids repeated string
 * allocations (`.toLowerCase()`, `.join()`, `String()`) during real-time polling
 * (every 2s), filtering, and sorting comparisons across hundreds of items.
 * Fields stay separate (no joined search string) so a query can never match
 * across a field boundary.
 *
 * @param {any} conn
 * @returns {{ host: string, destIP: string, destPort: string, rule: string, chainsFilter: string, chainsSort: string, process: string }}
 */
function getConnSearchCache(conn) {
    if (typeof conn !== 'object' || conn === null) {
        return { host: '', destIP: '', destPort: '', rule: '', chainsFilter: '', chainsSort: '', process: '' };
    }
    let cached = _connSearchCache.get(conn);
    if (!cached) {
        const m = conn.metadata ?? {};
        // Guard against malformed API data: a non-string field must not throw
        // and break filtering/sorting. Text fields fall back to '' exactly
        // like the display (escapeHtml renders non-strings as empty); the
        // port keeps String() coercion because the row renders it coerced too.
        const lowerStr = (/** @type {any} */ v) => (typeof v === 'string' ? v.toLowerCase() : '');
        const chainsArr = Array.isArray(conn.chains) ? conn.chains : [];
        cached = {
            host: lowerStr(m.host),
            destIP: lowerStr(m.destinationIP),
            destPort: String(m.destinationPort ?? '').toLowerCase(),
            rule: lowerStr(conn.rule),
            chainsFilter: chainsArr.join(' ').toLowerCase(),
            chainsSort: chainsArr.join(' → ').toLowerCase(),
            process: lowerStr(m.process),
        };
        _connSearchCache.set(conn, cached);
    }
    return cached;
}

// ============================================
// Rendering
// ============================================

/** @type {{ active: HTMLElement | null, closed: HTMLElement | null }} */
const emptyTemplates = { active: null, closed: null };

/**
 * Connections matching the search box (host, IP, port, rule, chain, process).
 * @param {any[]} connections
 * @returns {any[]}
 */
function filterConnsBySearch(connections) {
    if (!connectionsSearchQuery) return connections;
    const q = connectionsSearchQuery;
    // Test each field on its own (same as before): a query must match inside
    // a single field, never across a field boundary.
    return connections.filter(/** @param {any} c */ (c) => {
        const s = getConnSearchCache(c);
        return s.host.includes(q)
            || s.destIP.includes(q)
            || s.destPort.includes(q)
            || s.rule.includes(q)
            || s.chainsFilter.includes(q)
            || s.process.includes(q);
    });
}

/** While searching, "Close all" only closes what the search shows — and says so. */
/** A bulk close is running: polls must not re-enable or relabel its button. */
let _bulkCloseInFlight = false;

function syncCloseMatchingButton(/** @type {number} */ count) {
    const btn = /** @type {HTMLButtonElement|null} */ (document.getElementById('close-all-conns-btn'));
    const text = document.getElementById('action-btn-text');
    if (!btn || !text) return;
    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    const closed = currentConnTab === 'closed';
    // A bulk close keeps the button busy on either tab until it ends.
    if (_bulkCloseInFlight || (!closed && currentConnTab !== 'active')) return;
    const allKey = closed ? 'clearAll' : 'closeAll';
    const all = t[allKey] || (closed ? 'Clear All' : 'Close All');
    const busy = closed ? (t.clearing || 'Clearing…') : (t.closing || 'Closing…');
    // While searching, the action only touches what the search shows: say so.
    const label = connectionsSearchQuery
        ? (closed ? (t.clearMatchingConns || 'Clear @@count@@ matching') : (t.closeMatchingConns || 'Close @@count@@ matching')).replace('@@count@@', String(count))
        : all;
    btn.disabled = connectionsSearchQuery ? count === 0 : false;
    // The counted label is rebuilt by the next poll, not by a translation pass.
    if (connectionsSearchQuery) text.removeAttribute('data-i18n');
    else text.setAttribute('data-i18n', allKey);
    // Re-measure only when the words change (polls repeat the same label):
    // the reservation covers the label and the busy label the action shows.
    // Keyed on both, so the template's first label and a language change
    // (which also changes the busy label) are measured too.
    // A folded header clips the label to 1px, so nothing is measured: that
    // is remembered as "folded" (not re-measured every poll) and retried when
    // the header unfolds (the headerfit listener in initConnectionsPage).
    const reserveKey = `${label}\u0000${busy}`;
    const folded = `folded\u0000${reserveKey}`;
    const reserved = text.dataset.reservedFor;
    if (text.textContent !== label || (reserved !== reserveKey && reserved !== folded)) {
        text.dataset.reservedFor = setReservedLabel(text, label, [label, busy]) ? reserveKey : folded;
    }
}

/** Empty the search box and show every connection again. */
function clearConnectionsSearch() {
    const input = /** @type {HTMLInputElement|null} */ (document.getElementById('connections-search-input'));
    if (input) { input.value = ''; input.dispatchEvent(new Event('input')); input.focus(); }
}

/**
 * Clock time a connection closed. A stored language that is not a valid locale
 * tag falls back to the system locale instead of throwing.
 * @param {number|string} ts
 * @returns {string}
 */
function formatClosedTime(ts) {
    const d = new Date(ts);
    try {
        return d.toLocaleTimeString(currentLang || undefined, { hour12: false });
    } catch {
        return d.toLocaleTimeString(undefined, { hour12: false });
    }
}

/** Empty state for a search with no matches, with a "clear search" action. */
function buildSearchEmptyState() {
    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    const wrap = document.createElement('div');
    wrap.className = 'empty-state conn-search-empty';
    wrap.dataset.query = connectionsSearchQuery;
    wrap.dataset.lang = currentLang;
    wrap.insertAdjacentHTML('beforeend', '<div class="empty-state-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="11" cy="11" r="7"/><path d="M20 20l-3.5-3.5"/></svg></div>');
    const title = document.createElement('p');
    title.className = 'empty-state-title conn-search-empty-title';
    title.textContent = (t.connSearchNoMatch || 'No connections match “@@query@@”').replace('@@query@@', connectionsSearchQuery);
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'btn-ghost empty-state-action';
    btn.textContent = t.clearSearch || 'Clear search';
    btn.addEventListener('click', clearConnectionsSearch);
    wrap.append(title, btn);
    return wrap;
}

/**
 * @param {any[]} connections
 * @param {string} mode
 */
function renderConnectionList(connections, mode) {
    const container = document.getElementById('connections-list');
    // The empty-state templates live inside the list and are wiped by the first
    // render that has rows; keep detached copies so either tab can show its
    // empty state later (the closed tab used to stay blank).
    const liveActive = document.getElementById('connections-empty');
    const liveClosed = document.getElementById('connections-closed-empty');
    if (liveActive) emptyTemplates.active = /** @type {HTMLElement} */ (liveActive.cloneNode(true));
    if (liveClosed) emptyTemplates.closed = /** @type {HTMLElement} */ (liveClosed.cloneNode(true));
    const emptyState = emptyTemplates.active;
    const closedEmptyState = emptyTemplates.closed;
    if (!container) return;
    // Which tab the list's current content was rendered for.
    const shownMode = container.dataset.mode;
    container.dataset.mode = mode;

    const filtered = filterConnsBySearch(connections);
    if (mode === 'active' || mode === 'closed') syncCloseMatchingButton(filtered.length);
    // A row of this list held keyboard focus: when the list empties (its
    // last row closed), the selected list tab takes it, not <body>.
    const rowHadFocus = Boolean(document.activeElement?.closest?.('.conn-row')
        && container.contains(document.activeElement));
    const focusTabIfLost = () => {
        if (rowHadFocus && !container.contains(document.activeElement)) {
            /** @type {HTMLElement | null} */ (document.querySelector('.conn-tab[aria-selected="true"]'))
                ?.focus({ preventScroll: true });
        }
    };

    if (filtered.length === 0 && connectionsSearchQuery && connections.length > 0) {
        // Nothing matches the search — say that, not "no active connections".
        // Keep the one already shown for this query: rebuilding it every poll
        // would take keyboard focus off its "Clear search" button.
        const shown = container.firstElementChild;
        if (container.childElementCount === 1 && shown instanceof HTMLElement && shown.classList.contains('conn-search-empty')
            && shown.dataset.query === connectionsSearchQuery && shown.dataset.lang === currentLang) return;
        container.replaceChildren();
        resetKeyedList(container);
        container.appendChild(buildSearchEmptyState());
        focusTabIfLost();
        return;
    }

    // Nothing fetched yet (a search, a sort or the Active tab before the
    // first answer): keep the list as it is instead of claiming it is empty.
    // The Closed tab's content (its rows or "no closed connections") must not
    // stay on screen under Active meanwhile, though.
    // Nor may rows of connections closed since (the list is empty now) or an
    // empty state of an earlier visit: only the hidden templates stay.
    if (mode === 'active' && !activeLoaded && connections.length === 0) {
        const stale = (shownMode && shownMode !== 'active')
            || Array.from(container.children).some((el) => !el.classList.contains('hidden'));
        if (stale) {
            container.replaceChildren();
            resetKeyedList(container);
            // A closed row may have held focus: hand it to the tab.
            focusTabIfLost();
        }
        return;
    }

    if (filtered.length === 0) {
        container.replaceChildren();
        resetKeyedList(container);
        const tpl = mode === 'active' ? emptyState : closedEmptyState;
        if (tpl) {
            const clone = /** @type {HTMLElement} */ (tpl.cloneNode(true));
            clone.classList.remove('hidden');
            // The template was copied before any later language switch: translate it now.
            const t = /** @type {any} */ (translations)[currentLang] ?? {};
            clone.querySelectorAll('[data-i18n]').forEach(el => {
                const key = /** @type {HTMLElement} */ (el).dataset.i18n;
                if (key && typeof t[key] === 'string') el.textContent = t[key];
            });
            container.appendChild(clone);
        }
        focusTabIfLost();
        return;
    }

    // Apply sort if active
    if (connSortState) {
        const { key, dir } = connSortState;
        const mul = dir === 'desc' ? -1 : 1;
        const isText = SORT_TEXT_KEYS.has(key);
        filtered.sort((/** @type {any} */ a, /** @type {any} */ b) => {
            const va = getConnSortValue(a, key, mode);
            const vb = getConnSortValue(b, key, mode);
            if (isText) {
                // Lexicographic comparison for text columns
                return va.localeCompare(vb) * mul;
            }
            // Numeric comparison for speed/total columns
            let cmp;
            if (va < vb) cmp = -1;
            else if (va > vb) cmp = 1;
            else cmp = 0;
            return cmp * mul;
        });
    }

    // Keyed by connection id: rows that are still present keep their DOM
    // node and only get their speed/total text patched; rows are inserted,
    // removed or moved only when the visible list itself changed. The
    // resulting markup is identical to a full innerHTML rebuild.
    // Moving or re-creating the focused row drops keyboard focus to <body>;
    // put it back on the same connection's row.
    const focusedRow = /** @type {HTMLElement | null} */ (document.activeElement?.closest?.('.conn-row') ?? null);
    const focusedId = focusedRow && container.contains(focusedRow) ? focusedRow.dataset.connId : undefined;
    // Its place in the list: when its connection is gone (closed from its
    // own row), focus moves to the row now in that place, not to <body>.
    const focusedIndex = focusedId === undefined ? -1
        : Array.from(container.querySelectorAll('.conn-row')).indexOf(/** @type {Element} */ (focusedRow));

    reconcileKeyedList(container, filtered, {
        getKey: (/** @type {any} */ conn) => String(conn.id ?? ''),
        getSignature: (/** @type {any} */ conn) => buildConnectionRow(conn, mode, EMPTY_ROW_STATS, false),
        create: (/** @type {any} */ conn) => createConnectionRowElement(conn, mode),
        update: (el, /** @type {any} */ conn) => patchConnectionRowStats(el, resolveConnStats(conn, mode), isConnIdle(conn, mode)),
    });

    // One delegated listener per list element instead of one per row per render
    // (click and keyboard activation of the role=button rows).
    bindRowClickDelegate(container);

    if (focusedId !== undefined && !document.activeElement?.closest?.('.conn-row')) {
        const rows = Array.from(container.querySelectorAll('.conn-row'));
        const row = rows.find(el => /** @type {HTMLElement} */ (el).dataset.connId === focusedId)
            ?? rows[Math.min(focusedIndex, rows.length - 1)];
        /** @type {HTMLElement | undefined} */ (row)?.focus({ preventScroll: true });
    }

    // Re-apply sort arrows (in case i18n or other code reset header text)
    updateSortIndicators();
}

// ============================================
// Sorting
// ============================================

/**
 * Extract a numeric sort value from a connection for the given sort key.
 * Returns raw numbers for correct ordering.
 */
/**
 * @param {any} conn
 * @param {string} key
 * @param {string} mode
 */
function getConnSortValue(conn, key, mode) {
    // Build the text cache lazily: numeric sorts never touch it.
    switch (key) {
        case 'host': return getConnSearchCache(conn).host;
        case 'rule': return getConnSearchCache(conn).rule;
        case 'chains': return getConnSearchCache(conn).chainsSort;
        case 'dlSpeed': return mode === 'closed' ? Math.max(0, (conn.closedAt ?? 0) - connStartMs(conn)) : (connAccumulators[conn.id]?.dlSpeed ?? 0);
        case 'dlTotal': return mode === 'closed' ? (conn.dlTotal ?? 0) : (connAccumulators[conn.id]?.dl ?? 0);
        case 'ulSpeed': return mode === 'closed' ? (conn.closedAt ?? 0) : (connAccumulators[conn.id]?.ulSpeed ?? 0);
        case 'ulTotal': return mode === 'closed' ? (conn.ulTotal ?? 0) : (connAccumulators[conn.id]?.ul ?? 0);
        default: return 0;
    }
}

/**
 * Assign textContent only when it differs, so the per-poll header refresh
 * does not replace identical text nodes.
 * @param {Element} el
 * @param {string} text
 */
function setTextIfChanged(el, text) {
    if (el.textContent !== text) el.textContent = text;
}

/**
 * Update sort arrow indicators in the table header.
 * Shows ▲/▼ next to the active sort column.
 */
function updateSortIndicators() {
    const header = document.getElementById('conn-table-header');
    if (!header) return;
    for (const cell of header.querySelectorAll('.sortable')) {
        const sortKey = /** @type {HTMLElement} */ (cell).dataset.sort;

        if (connSortState && sortKey === connSortState.key) {
            // Active column: show text + arrow
            // CRITICAL: always derive base from i18n dict, NEVER from cell.textContent
            // (which may contain a stale arrow from previous render)
            const isAsc = connSortState.dir === 'asc';
            const i18nKey = /** @type {HTMLElement} */ (cell).getAttribute('data-i18n');
            const t = /** @type {any} */ (translations)[currentLang] ?? {};
            let base = '';
            if (i18nKey && t[i18nKey]) {
                base = t[i18nKey];
            } else {
                // Fallback: strip any existing arrow from current text
                base = (/** @type {HTMLElement} */ (cell)).textContent.replace(/\s*[\u25B2\u25BC]\s*$/, '').trim();
            }
            setTextIfChanged(cell, `${base} ${isAsc ? '\u25B2' : '\u25BC'}`);
            // aria-sort only applies to column headers; these are buttons, so expose
            // the active sort as pressed (the ▲/▼ in the label gives the direction).
            if (cell.getAttribute('aria-pressed') !== 'true') cell.setAttribute('aria-pressed', 'true');
            // Active color: BRIGHT highlight, unmistakable in both modes
            if (SORT_TEXT_KEYS.has(sortKey)) {
                (/** @type {HTMLElement} */ (cell)).style.color = 'var(--text-primary)';
            } else if (sortKey.startsWith('dl')) {
                (/** @type {HTMLElement} */ (cell)).style.color = 'var(--zephyr-color-download)';  /* fixed blue download colour */
            } else {
                (/** @type {HTMLElement} */ (cell)).style.color = 'var(--zephyr-color-upload)';  /* fixed coral upload colour */
            }
        } else {
            // Inactive: colour comes from CSS (.conn-head); drop the inline active colour and clean text
            (/** @type {HTMLElement} */ (cell)).style.color = '';
            if (cell.getAttribute('aria-pressed') !== 'false') cell.setAttribute('aria-pressed', 'false');
            const i18nKey = /** @type {HTMLElement} */ (cell).getAttribute('data-i18n');
            if (i18nKey) {
                const t = /** @type {any} */ (translations)[currentLang] ?? {};
                if (t[i18nKey]) setTextIfChanged(cell, t[i18nKey]);
            }
        }
    }
}

/**
 * Bind click handlers to sortable table header cells.
 * Click same column → toggle asc/desc; click different → set new column desc.
 */
/** Guard flag: prevent duplicate header sort event bindings */
let _headerSortBound = false;

function bindHeaderSortEvents() {
    // Prevent duplicate listeners — bindOnce on the entire header
    if (_headerSortBound) return;
    _headerSortBound = true;

    const header = document.getElementById('conn-table-header');
    if (!header) return;

    // Clone the entire header to wipe any stale listeners, then rebind fresh
    const freshHeader = bindOnce(header);
    if (!freshHeader) return;
    for (const cell of freshHeader.querySelectorAll('.sortable')) {
        cell.addEventListener('keydown', (/** @type {Event} */ e) => {
            const key = /** @type {KeyboardEvent} */ (e).key;
            if (key === 'Enter' || key === ' ') {
                e.preventDefault();
                /** @type {HTMLElement} */ (cell).click();
            }
        });
        cell.addEventListener('click', () => {
            const key = /** @type {HTMLElement} */ (cell).dataset.sort;
            // Text columns start A→Z, number columns start largest first; a second click flips,
            // a third turns sorting off.
            const first = SORT_TEXT_KEYS.has(/** @type {string} */ (key)) ? 'asc' : 'desc';
            const second = first === 'asc' ? 'desc' : 'asc';
            if (!connSortState || connSortState.key !== key) {
                connSortState = { key: /** @type {string} */ (key), dir: first };
            } else if (connSortState.dir === first) {
                connSortState.dir = second;
            } else {
                connSortState = null; // turn off sorting
            }
            updateSortIndicators();
            // Re-render current tab with new sort
            renderConnectionList(
                currentConnTab === 'active' ? cachedConnections : closedConnections,
                currentConnTab
            );
        });
    }
}

// ============================================
// Row Builder
// ============================================

/** Use escapeHtml from ../utils/sanitize.js */
const _esc = /** @param {string} str */ (str) => escapeHtml(str);

/** Class that dims an active row with no traffic right now. */
const IDLE_ROW_CLASS = 'conn-row--idle';

/**
 * An active connection is idle when it moved no bytes since the last poll.
 * @param {any} conn
 * @param {string} mode
 */
function isConnIdle(conn, mode) {
    if (mode === 'closed') return false;
    const acc = connAccumulators[conn.id];
    return !acc || (!(acc.dlSpeed > 0) && !(acc.ulSpeed > 0));
}

/** Stats placeholder used to compute a row's structural signature. */
const EMPTY_ROW_STATS = Object.freeze({ dlSpeed: '', ulSpeed: '', dlTotal: '', ulTotal: '' });

/**
 * @param {any} conn
 * @param {string} mode
 * @param {{ dlSpeed: string, ulSpeed: string, dlTotal: string, ulTotal: string }} [stats]
 *   Display values for the four traffic cells; resolved from the connection when omitted.
 * @param {boolean} [idle] Dim an active row with no traffic right now; resolved when omitted.
 */
function buildConnectionRow(conn, mode, stats = resolveConnStats(conn, mode), idle = isConnIdle(conn, mode)) {
    const id = _esc(conn.id ?? '');
    const meta = conn.metadata ?? {};
    const host = _esc(meta.host ?? '-');
    const process = _esc(meta.process ?? '');
    const destIP = _esc(meta.destinationIP ?? '-');
    const destPort = _esc(String(meta.destinationPort ?? '-'));
    const rule = _esc(conn.rule || 'Match');
    const chains = (conn.chains ?? []).map(_esc).join(' → ');

    const ruleColorClass = getRuleColorClass(rule);
    const ruleShort = _esc(shortRuleName(conn.rule || 'Match'));
    const rulePayload = _esc(conn.rulePayload || '');
    const ruleTitle = rulePayload ? `${rule}: ${rulePayload}` : rule;

    const { dlSpeed, ulSpeed, dlTotal, ulTotal } = stats;

    // Closed rows and active rows with no traffic right now are dimmed so busy rows stand out.
    // The idle class is patched in place on existing rows (see patchConnectionRowStats).
    const rowClass = ['conn-row', 'conn-grid', 'group'];
    if (mode === 'closed') rowClass.push('conn-row--closed');
    else if (idle) rowClass.push(IDLE_ROW_CLASS);

    const subParts = [];
    if (process) subParts.push(`<span class="conn-proc">${process}</span>`);
    if (destIP && destIP !== '-') subParts.push(`<span class="conn-dest">${destIP}:${destPort}</span>`);
    const subtitleHtml = subParts.length ? `<span class="conn-sub">${subParts.join('<span class="conn-sep" aria-hidden="true"> · </span>')}</span>` : '';

    return `
    <div class="${rowClass.join(' ')}" role="button" tabindex="0" data-conn-id="${id}" data-mode="${mode}">
        <div class="conn-cell">
            <span class="conn-main conn-host">${host}</span>
            ${subtitleHtml}
        </div>
        <div class="conn-cell">
            <span class="conn-rule ${ruleColorClass}" title="${ruleTitle}">${ruleShort}</span>
            <span class="conn-sub" title="${chains || '-'}">→ ${chains || '-'}</span>
        </div>
        <div class="conn-cell conn-num">
            <span class="conn-main conn-rate conn-rate--down">${dlSpeed}</span>
            <span class="conn-sub">${dlTotal}</span>
        </div>
        <div class="conn-cell conn-num">
            <span class="conn-main conn-rate conn-rate--up">${ulSpeed}</span>
            <span class="conn-sub">${ulTotal}</span>
        </div>
        ${mode === 'active' ? `<button type="button" class="conn-row-close" data-close-conn="${id}" title="${_esc(closeOneLabel())}" aria-label="${_esc(closeOneLabel())}: ${host}"><svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" aria-hidden="true"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg></button>` : ''}
    </div>`;
}

/** Short display names for long mihomo rule types; the full name stays in the badge title. */
const RULE_SHORT_NAMES = Object.freeze(/** @type {Record<string, string>} */ ({
    domainsuffix: 'Suffix',
    domainkeyword: 'Keyword',
    domainregex: 'Regex',
    domainwildcard: 'Wildcard',
    ipcidr: 'CIDR',
    ipcidr6: 'CIDR6',
    'ip-cidr': 'CIDR',
    'ip-cidr6': 'CIDR6',
    ipsuffix: 'IP Suffix',
    srcipcidr: 'Src CIDR',
    processname: 'Process',
    processpath: 'Path',
    processnameregex: 'Process',
    processpathregex: 'Path',
    dstport: 'Port',
    srcport: 'Src Port',
    ruleset: 'RuleSet',
}));

/** @param {string} rule */
export function shortRuleName(rule) {
    const key = String(rule ?? '').toLowerCase().replace(/[-_]/g, '');
    return RULE_SHORT_NAMES[key] || String(rule ?? '');
}

/** Selectors for the ↓speed, ↓total, ↑speed, ↑total cells of a row. */
const STAT_SELECTORS = Object.freeze([
    '.conn-rate--down',
    '.conn-rate--down + .conn-sub',
    '.conn-rate--up',
    '.conn-rate--up + .conn-sub',
]);

/** @type {WeakMap<Element, Element[]>} Cached stat <span>s per row element. */
const _rowStatCells = new WeakMap();

/**
 * Parse one row's markup into an element (same markup as the former
 * innerHTML rebuild, so the DOM is identical).
 * @param {any} conn
 * @param {string} mode
 * @returns {Element}
 */
function createConnectionRowElement(conn, mode) {
    const tpl = document.createElement('template');
    // eslint-disable-next-line no-unsanitized/property -- values escaped via _esc() in buildConnectionRow
    tpl.innerHTML = buildConnectionRow(conn, mode).trim(); // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    return /** @type {Element} */ (tpl.content.firstElementChild);
}

/**
 * @param {Element} row
 * @returns {Element[]}
 */
function getRowStatCells(row) {
    let cells = _rowStatCells.get(row);
    if (!cells) {
        cells = [];
        for (const sel of STAT_SELECTORS) {
            const span = row.querySelector(sel);
            if (span) cells.push(span);
        }
        _rowStatCells.set(row, cells);
    }
    return cells;
}

/**
 * Patch the four traffic cells and the idle dimming of an existing row in place.
 * @param {Element} row
 * @param {{ dlSpeed: string, ulSpeed: string, dlTotal: string, ulTotal: string }} stats
 * @param {boolean} [idle]
 */
function patchConnectionRowStats(row, stats, idle) {
    const cells = getRowStatCells(row);
    const values = [stats.dlSpeed, stats.dlTotal, stats.ulSpeed, stats.ulTotal];
    for (let i = 0; i < cells.length; i++) setTextIfChanged(cells[i], values[i]);
    if (idle !== undefined && row.classList.contains(IDLE_ROW_CLASS) !== idle) {
        row.classList.toggle(IDLE_ROW_CLASS, idle);
    }
}

/** @type {WeakSet<Element>} List elements that already carry the delegated row click listener. */
const _rowClickBound = new WeakSet();

/**
 * @param {Element} container
 * @param {EventTarget|null} target
 * @returns {HTMLElement|null}
 */
function rowFromEvent(container, target) {
    const el = target instanceof Element ? target : null;
    const row = /** @type {HTMLElement|null} */ (el?.closest('.conn-row') ?? null);
    return row && container.contains(row) ? row : null;
}

/** Label for the per-row close button. */
function closeOneLabel() {
    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    return t.closeThisConn || 'Close this connection';
}

/**
 * Close one connection from its row.
 * @param {string} id
 * @param {HTMLElement} btn
 */
async function closeSingleConnection(id, btn) {
    if (!id) return;
    const generation = _pollGeneration;
    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    // Blocked with aria-disabled, not `disabled`: a disabled button drops
    // keyboard focus to <body> while the close runs, and the list could
    // then not hand focus to the next row or the tab when the row goes.
    if (btn.getAttribute('aria-disabled') === 'true') return;
    btn.setAttribute('aria-disabled', 'true');
    try {
        await closeConnection(id);
        // A poll already in flight may still list it: keep it out of the active list.
        userClosedIds.add(id);
        dropClosedRow(id);
        showNotification(t.connClosedOne || 'Connection closed', 'success');
        await refreshAfterClose(generation);
    } catch {
        btn.removeAttribute('aria-disabled');
        showNotification(t.closeConnFailed || 'Failed to close connection', 'error');
    }
}

/**
 * Move a connection the user closed from the kept list to the Closed list
 * (a later poll no longer lists it, so it would never get there otherwise),
 * drop its counters, and redraw the tab shown: the row goes even when the
 * refresh that follows fails, or none follows because the page was left.
 * @param {string} id
 */
function dropClosedRow(id) {
    const conn = cachedConnections.find((/** @type {any} */ c) => c.id === id);
    if (conn) {
        archiveConnectionOnce(conn, Date.now());
        if (closedConnections.length > MAX_CLOSED_CONNS) closedConnections.length = MAX_CLOSED_CONNS;
    }
    delete connAccumulators[id];
    cachedConnections = cachedConnections.filter((/** @type {any} */ c) => c.id !== id);
    updateClosedBadge();
    // The count drops with the row, also when the next fetch fails.
    updateConnStats(cachedConnections);
    renderConnectionList(
        currentConnTab === 'active' ? cachedConnections : closedConnections,
        currentConnTab,
    );
}

/**
 * Fetch the list with a request that starts now: a fetch already in flight
 * may have read the core before a close resolved, so it is waited for and
 * followed by a new one rather than joined.
 * @returns {Promise<void>}
 */
async function fetchFreshConnections() {
    const generation = _pollGeneration;
    if (fetchInFlight?.generation === generation) await fetchInFlight.done;
    if (generation !== _pollGeneration) return;
    await fetchAndRenderConnections();
}

/**
 * Refresh the list after a close with a fresh fetch. When the page the
 * close started on was left meanwhile, its refresh is gone with it; when the
 * page was opened again, that page's own first fetch may predate the close,
 * so it gets a fresh one (its other rows stay).
 * @param {number} generation `_pollGeneration` when the close started
 * @returns {Promise<boolean>} whether it refreshed and the page is still the same
 */
async function refreshAfterClose(generation) {
    if (generation !== _pollGeneration) {
        if (_pageOpen) await fetchFreshConnections();
        return false;
    }
    await fetchFreshConnections();
    // Left or opened again while the refresh ran: what follows it (moving
    // focus) belongs to the page that is gone.
    return generation === _pollGeneration;
}

/** @param {HTMLElement} row */
function openRowDetail(row) {
    const connId = row.dataset.connId;
    const connMode = row.dataset.mode;
    const sourceList = connMode === 'closed' ? closedConnections : cachedConnections;
    const conn = sourceList.find(c => c.id === connId);
    if (conn) showConnDetail(conn, /** @type {string} */ (connMode), row);
}

/**
 * Open the detail panel for a clicked row (or a focused row on Enter/Space)
 * via single listeners on the list.
 * @param {Element} container
 */
function bindRowClickDelegate(container) {
    if (_rowClickBound.has(container)) return;
    _rowClickBound.add(container);
    container.addEventListener('click', (e) => {
        // Hover ✕ on a row closes that one connection directly (no detour through the details).
        const closeBtn = e.target instanceof Element ? e.target.closest('[data-close-conn]') : null;
        if (closeBtn instanceof HTMLElement) {
            e.stopPropagation();
            void closeSingleConnection(closeBtn.dataset.closeConn || '', closeBtn);
            return;
        }
        const row = rowFromEvent(container, e.target);
        if (row) openRowDetail(row);
    });
    container.addEventListener('keydown', (e) => {
        const key = /** @type {KeyboardEvent} */ (e).key;
        if (key !== 'Enter' && key !== ' ') return;
        // Only the row itself, not a focusable control inside it.
        const row = rowFromEvent(container, e.target);
        if (!row || row !== e.target) return;
        e.preventDefault();
        openRowDetail(row);
    });
}

/** @param {string} rule */
function getRuleColorClass(rule) {
    const r = (rule ?? '').toLowerCase();
    if (r.includes('direct') || r === 'direct') return 'bg-emerald-500/15 text-emerald-400';
    if (r.includes('reject') || r === 'reject') return 'bg-rose-500/15 text-rose-400';
    if (r.includes('match')) return 'bg-[var(--zephyr-bg-muted)] text-[var(--text-secondary)]';
    return 'bg-accent/15 text-accent';
}

// ============================================
// Connection Detail Panel
// ============================================

/**
 * Return focus to the row (or control) that opened the detail dialog. Rows can be
 * re-rendered while it is open, so fall back to the row with the same id.
 * @param {HTMLElement|null} opener @param {string} connId
 */
function restoreDetailFocus(opener, connId) {
    let target = opener && opener.isConnected ? opener : null;
    if (!target && connId) {
        target = /** @type {HTMLElement|null} */ (Array.from(document.querySelectorAll('.conn-row'))
            .find((r) => /** @type {HTMLElement} */ (r).dataset.connId === connId) ?? null);
    }
    // The row may be gone (connection closed while the dialog was open): land on the
    // selected list tab so focus never stays inside the closing dialog.
    if (!target) {
        target = /** @type {HTMLElement|null} */ (document.querySelector('.conn-tab[aria-selected="true"]'));
    }
    target?.focus({ preventScroll: true });
}

/** Pending hide of the detail backdrop after its close animation. */
/** @type {ReturnType<typeof setTimeout>|undefined} */
let connDetailHideTimer;
/** Bumped each time a detail dialog opens. */
let connDetailToken = 0;
/** Document-level key handler of the open detail dialog (catches keys even when focus slipped out). */
/**
 * Fetch after Resume: right away, or once a fetch begun before it is done,
 * while the page visit `generation` is still the current one.
 * @param {number} generation
 */
function resumeFetch(generation) {
    const inFlight = fetchInFlight?.generation === generation ? fetchInFlight : null;
    if (inFlight === null) {
        void fetchAndRenderConnections();
        return;
    }
    void inFlight.done.catch(() => {}).then(() => {
        if (generation === _pollGeneration && _pageOpen && !_connPaused) void fetchAndRenderConnections();
    });
}

/** @type {((e: KeyboardEvent) => void)|null} */
let connDetailKeyHandler = null;
/** Closes the open detail dialog without moving focus (null when none is open). */
/** @type {(() => void)|null} */
let closeOpenConnDetail = null;

/**
 * Show a detail overlay panel for a single connection.
 * Reuses glass-card styling from the app's design system.
 * For active connections, includes a Close button.
 * @param {any} conn
 * @param {string} mode
 * @param {HTMLElement|null} [openerRow] row that opened it (a mouse click may not focus it)
 */
function showConnDetail(conn, mode, openerRow = null) {
    // Invalidate an older rule dialog before the lazy card import can settle.
    Bus.emit(Events.CONNECTION_DETAIL_OPENED);
    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    const meta = conn.metadata ?? {};
    const id = _esc(conn.id ?? '');
    const host = _esc(meta.host ?? '-');
    const process = _esc(meta.process ?? '-');
    const destIP = _esc(meta.destinationIP ?? '-');
    const destPort = _esc(String(meta.destinationPort ?? '-'));
    const rule = _esc(conn.rule || 'Match');
    const chains = (conn.chains ?? []).map(_esc).join(' → ') || '-';
    const ruleColorClass = getRuleColorClass(rule);

    // Resolve stats (speed + total) via shared resolver
    const { dlSpeed, ulSpeed, dlTotal, ulTotal } = resolveConnStats(conn, mode);
    // The connection's real start is `conn.start` (ISO string), not when this page first saw it.
    const startMs = connStartMs(conn);
    let duration = '-';
    if (mode === 'closed' && conn.closedAt) {
        duration = startMs ? fmtDuration(Math.max(0, conn.closedAt - startMs)) : '-';
    } else if (mode === 'active') {
        const acc = connAccumulators[conn.id];
        const from = startMs || acc?.seenAt;
        duration = from ? fmtDuration(Date.now() - from) : '-';
    }

    // Network info
    // NOTE: These values use String() coercion (NOT _esc()) because they are
    // only ever rendered through renderDetailRow(), which already calls _esc()
    // on both label and value.  Pre-escaping here would cause double-escaping
    // (e.g., "&" → "&amp;" → "&amp;amp;").  String() only ensures type safety
    // so that undefined/null become '-' instead of "undefined".
    const networkVal = String(meta.network || meta.interface || '-');
    const typeVal = String(meta.type || conn.type || '-');
    const srcIp = String(meta.sourceIP || '-');
    const srcPort = String(meta.sourcePort || '-');

    // Build close button HTML (only for active connections)
    const closeBtnHtml = mode === 'active'
        ? `<button id="detail-close-btn" type="button" class="btn-danger mt-5 w-full justify-center">
             <svg class="w-4 h-4" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
             <span data-i18n="closeConn">${t.closeConn || 'Close Connection'}</span>
           </button>`
        : '';

    const panelHtml = `
    <div class="glass-card dialog-card w-full max-w-lg p-6 relative" id="conn-detail-panel" role="dialog" aria-modal="true" aria-labelledby="conn-detail-title">
        <!-- Header -->
        <div class="flex items-start justify-between mb-5">
            <div class="min-w-0 flex-1 pe-4">
                <h3 class="dialog-title truncate" id="conn-detail-title">${host}</h3>
            </div>
            <button id="detail-dismiss-btn" type="button" aria-label="${escapeHtml(t.dismiss || 'Close')}" data-i18n-aria-label="dismiss" class="dialog-close">
                <svg aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>
            </button>
        </div>

        <!-- Rule & Chains (replaced by the rule card once the rule's source is known) -->
        <div id="conn-rule-slot" class="mb-5"><div class="flex items-center gap-3">
            <span class="inline-flex px-2.5 py-1 rounded-full text-xs font-semibold ${ruleColorClass}">${rule}</span>
            ${conn.rulePayload ? `<span class="text-xs font-mono text-[var(--text-primary)] truncate">${_esc(conn.rulePayload)}</span>` : ''}
            <span class="text-xs text-[var(--text-secondary)] truncate">→ ${chains}</span>
        </div></div>

        <!-- Stats Grid -->
        <div class="grid grid-cols-2 gap-3 mb-5">
            <div class="bg-[var(--zephyr-bg-muted)] rounded-[var(--radius-md)] p-3 border border-[var(--zephyr-border-subtle)]">
                <div class="flex items-center justify-between mb-1">
                    <span class="text-xs text-[var(--text-muted)] font-medium">${t.dlSpeedLabel || 'Download Speed'}</span>
                </div>
                <span class="text-sm font-semibold text-download tabular-nums block" id="detail-dl-speed">${dlSpeed}</span>
                <div class="flex items-center justify-between mt-1.5 pt-1.5 border-t border-[var(--zephyr-border-subtle)]">
                    <span class="text-xs text-[var(--text-muted)]">${t.totalLabel || 'Total'}</span>
                    <span class="text-xs text-[var(--text-secondary)] tabular-nums" id="detail-dl-total">${dlTotal}</span>
                </div>
            </div>
            <div class="bg-[var(--zephyr-bg-muted)] rounded-[var(--radius-md)] p-3 border border-[var(--zephyr-border-subtle)]">
                <div class="flex items-center justify-between mb-1">
                    <span class="text-xs text-[var(--text-muted)] font-medium">${t.ulSpeedLabel || 'Upload Speed'}</span>
                </div>
                <span class="text-sm font-semibold text-upload tabular-nums block" id="detail-ul-speed">${ulSpeed}</span>
                <div class="flex items-center justify-between mt-1.5 pt-1.5 border-t border-[var(--zephyr-border-subtle)]">
                    <span class="text-xs text-[var(--text-muted)]">${t.totalLabel || 'Total'}</span>
                    <span class="text-xs text-[var(--text-secondary)] tabular-nums" id="detail-ul-total">${ulTotal}</span>
                </div>
            </div>
        </div>

        <!-- Details List -->
        <div class="space-y-2.5 text-xs">
            ${renderDetailRow(t.destCol || 'Destination', `${destIP}:${destPort}`)}
            ${process !== '-' ? renderDetailRow(t.processLabel || 'Process', process) : ''}
            ${renderDetailRow(t.typeLabel || 'Type', typeVal)}
            ${renderDetailRow(t.sourceLabel || 'Source', `${srcIp}:${srcPort}`)}
            ${renderDetailRow(t.networkLabel || 'Network', networkVal)}
            ${renderDetailRow(t.durationLabel || 'Duration', duration, 'detail-duration')}
            ${mode === 'closed' && conn.closedAt ? renderDetailRow(t.closedAtLabel || 'Closed at', new Date(conn.closedAt).toLocaleTimeString()) : ''}
        </div>

        ${closeBtnHtml}
    </div>`;

    // Create backdrop overlay (reuse modal z-index pattern)
    let bg = document.getElementById('conn-detail-bg');
    if (!bg) {
        bg = document.createElement('div');
        bg.id = 'conn-detail-bg';
        bg.className = 'fixed inset-0 z-[var(--z-modal)] hidden items-center justify-center bg-[var(--zephyr-bg-overlay)] backdrop-blur-md transition-all duration-[var(--zephyr-time-micro)] opacity-0';
        document.body.appendChild(bg);
    }

    // Remember who opened the dialog so focus can return there on close.
    const opener = openerRow ?? (document.activeElement instanceof HTMLElement && !bg.contains(document.activeElement)
        ? document.activeElement : null);

    // A reopen inside the close animation must not be hidden by the old timer.
    clearTimeout(connDetailHideTimer);
    connDetailHideTimer = undefined;
    if (connDetailKeyHandler) document.removeEventListener('keydown', connDetailKeyHandler);
    connDetailKeyHandler = null;
    // eslint-disable-next-line no-unsanitized/property -- values escaped via _esc() in showConnDetail
    bg.innerHTML = panelHtml; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    bg.classList.remove('hidden');
    bg.classList.add('flex');
    bg.style.pointerEvents = '';

    // This dialog, told apart from a later one for the same connection.
    const detailToken = ++connDetailToken;
    // Register active detail view for live refresh
    activeDetailConnId = conn.id;
    activeDetailMode = mode;

    // Animate in: the overlay fades, the card plays the shared dialog entrance.
    // Closed before this frame (Escape at once): leave its fade-out alone.
    requestAnimationFrame(() => {
        if (detailToken === connDetailToken && activeDetailConnId === conn.id) bg.classList.remove('opacity-0');
    });

    // Dismiss handler
    const dismiss = (restoreFocus = true) => {
        activeDetailConnId = null;
        activeDetailMode = null;
        bg.classList.add('opacity-0');
        // Fading out over whatever opens next (the rule prompt shares its
        // layer): stop taking clicks now, not when the fade ends.
        bg.style.pointerEvents = 'none';
        const panel = document.getElementById('conn-detail-panel');
        dialogLeave(panel);
        clearTimeout(connDetailHideTimer);
        connDetailHideTimer = setTimeout(() => {
            connDetailHideTimer = undefined;
            bg.classList.add('hidden');
            bg.classList.remove('flex');
        }, 150);
        if (connDetailKeyHandler) document.removeEventListener('keydown', connDetailKeyHandler);
        connDetailKeyHandler = null;
        if (closeOpenConnDetail === closeWithoutFocus) closeOpenConnDetail = null;
        bg.onclick = null;
        if (restoreFocus) restoreDetailFocus(opener, conn.id);
    };
    // Leaving the page closes the dialog too: it sits on the body, over
    // whichever page comes next, and its key handler would trap that
    // page's keyboard focus.
    const closeWithoutFocus = () => dismiss(false);
    closeOpenConnDetail = closeWithoutFocus;

    // Keyboard: Escape closes, Tab stays inside the dialog. Listen on the document so a Tab
    // pressed after focus slipped out (e.g. a click on the panel's text) is still caught.
    const panelBg = bg;
    connDetailKeyHandler = (e) => {
        if (e.key === 'Escape') {
            e.preventDefault();
            dismiss();
            return;
        }
        if (e.key !== 'Tab') return;
        const items = /** @type {HTMLElement[]} */ (Array.from(panelBg.querySelectorAll('button:not([disabled]), [href], [tabindex]:not([tabindex="-1"])')));
        if (items.length === 0) return;
        const first = items[0];
        const last = items[items.length - 1] ?? first;
        if (!panelBg.contains(document.activeElement)) {
            e.preventDefault();
            (e.shiftKey ? last : first).focus();
        } else if (e.shiftKey && document.activeElement === first) {
            e.preventDefault();
            last.focus();
        } else if (!e.shiftKey && document.activeElement === last) {
            e.preventDefault();
            first.focus();
        }
    };
    document.addEventListener('keydown', connDetailKeyHandler);
    document.getElementById('detail-dismiss-btn')?.focus({ preventScroll: true });

    document.getElementById('detail-dismiss-btn')?.addEventListener('click', () => dismiss());
    // The rule card (where the matched rule comes from, Edit / Add) needs the
    // rule library's list; the plain rule line stays until it arrives.
    const ruleSlot = document.getElementById('conn-rule-slot');
    if (ruleSlot) {
        import('../ui/conn-rule.js')
            // Focus goes back to the row first: the rule dialog returns it
            // there, not to this panel's hidden button.
            .then((m) => {
                if (connDetailToken !== detailToken || closeOpenConnDetail !== closeWithoutFocus) return;
                return m.mountRuleCard(ruleSlot, conn, () => dismiss(), mode === 'closed',
                    () => !userClosedIds.has(conn.id) && cachedConnections.some((current) => current.id === conn.id));
            })
            .catch((e) => connectionsLogger.debug('rule card failed', e));
    }
    bg.onclick = (e) => { if (e.target === bg) dismiss(); };

    // Close connection button (only active)
    const closeBtn = document.getElementById('detail-close-btn');
    if (closeBtn && mode === 'active') {
        closeBtn.addEventListener('click', async () => {
            const generation = _pollGeneration;
            setButtonLoading(closeBtn, t, 'closing');

            try {
                await closeConnection(id);
                // A poll during the close may have archived it already.
                archiveConnectionOnce(conn, Date.now());
                delete connAccumulators[conn.id];
                // Already archived: the refresh below must not archive it a second time.
                userClosedIds.add(conn.id);
                dropClosedRow(conn.id);
                showNotification(t.connClosed || 'Connection closed', 'success');
                // The page may have been left and opened again meanwhile, with
                // another dialog open now: close only the one this was for.
                // Left meanwhile (and maybe opened again): focus is the newer
                // page's, so the dialog closes without moving it.
                if (connDetailToken === detailToken && activeDetailConnId === conn.id) dismiss(generation === _pollGeneration);
                if (!await refreshAfterClose(generation)) return;
                // A newer dialog is open: focus stays in it.
                if (connDetailToken !== detailToken && activeDetailConnId !== null) return;
                // The refresh removes the closed row that just took focus back; land on the tab instead.
                const active = document.activeElement;
                if (!active || active === document.body || !active.isConnected) restoreDetailFocus(null, conn.id);
            } catch {
                // The language may have changed while the close was pending: read it now.
                const tNow = /** @type {any} */ (translations)[currentLang] ?? t;
                showNotification(tNow.closeConnFailed || 'Failed to close connection', 'error');
                resetButton(closeBtn, '<line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/>', tNow.closeConn || 'Close Connection');
            }
        });
    }
}

/**
 * Live-refresh the detail panel's speed & total values on each poll cycle.
 * Only updates the numeric spans — does not re-render the entire panel.
 */
/**
 * @param {string} connId
 * @param {string} mode
 */
function refreshDetailPanel(connId, mode) {
    const dlSpeedEl = document.getElementById('detail-dl-speed');
    const dlTotalEl = document.getElementById('detail-dl-total');
    const ulSpeedEl = document.getElementById('detail-ul-speed');
    const ulTotalEl = document.getElementById('detail-ul-total');

    // Panel was closed or DOM cleaned up
    if (!dlSpeedEl || !dlTotalEl || !ulSpeedEl || !ulTotalEl) {
        activeDetailConnId = null;
        activeDetailMode = null;
        return;
    }

    if (mode === 'active') {
        const acc = connAccumulators[connId];
        if (!acc) {
            // The connection ended while its details were open: freeze the numbers, mark it
            // closed and drop the "close connection" button.
            markDetailDisconnected();
            activeDetailMode = 'closed';
            return;
        }
        dlSpeedEl.textContent = formatSpeed(acc.dlSpeed ?? 0);
        dlTotalEl.textContent = formatBytes(acc.dl);
        ulSpeedEl.textContent = formatSpeed(acc.ulSpeed ?? 0);
        ulTotalEl.textContent = formatBytes(acc.ul);
        const durEl = document.getElementById('detail-duration');
        const live = cachedConnections.find((/** @type {any} */ c) => c.id === connId);
        const from = (live && connStartMs(live)) || acc.seenAt;
        if (durEl) durEl.textContent = fmtDuration(Date.now() - from);
    }
    // Closed connections: values are static, no update needed
}

/**
 * Start time of a connection in ms, from mihomo's `start` (ISO string); 0 if unknown.
 * @param {any} conn
 */
function connStartMs(conn) {
    const raw = conn?.start ?? conn?.metadata?.start;
    if (typeof raw === 'number') return raw;
    const ms = typeof raw === 'string' ? Date.parse(raw) : Number.NaN;
    return Number.isFinite(ms) ? ms : 0;
}

/** Detail panel: the connection is gone. */
function markDetailDisconnected() {
    document.getElementById('detail-close-btn')?.remove();
    const ruleSlot = document.getElementById('conn-rule-slot');
    if (ruleSlot) {
        ruleSlot.dataset.historical = 'true';
        const edit = ruleSlot.querySelector('[data-conn-rule="edit"]');
        if (edit?.contains(document.activeElement)) {
            const replacement = ruleSlot.querySelector('[data-conn-rule="add"]') || document.getElementById('detail-dismiss-btn');
            if (replacement instanceof HTMLElement) replacement.focus({ preventScroll: true });
        }
        edit?.remove();
    }
    const title = document.getElementById('conn-detail-title');
    if (title && !document.getElementById('detail-disconnected')) {
        const t = /** @type {any} */ (translations)[currentLang] ?? {};
        const tag = document.createElement('span');
        tag.id = 'detail-disconnected';
        tag.className = 'conn-detail-closed-tag';
        tag.textContent = t.connDisconnected || 'Closed';
        title.after(tag);
    }
    for (const id of ['detail-dl-speed', 'detail-ul-speed']) {
        const el = document.getElementById(id);
        if (el) el.textContent = '—';
    }
}

/** Helper: render a key-value detail row */
/**
 * @param {string} label
 * @param {string} value
 * @param {string} [rowId]
 */
function renderDetailRow(label, value, rowId) {
    const idAttr = rowId ? ` id="${rowId}"` : '';
    return `
  <div class="flex items-center justify-between py-1.5 border-b border-[var(--zephyr-border-subtle)] last:border-0">
    <span class="text-[var(--text-muted)] shrink-0 me-4">${_esc(label)}</span>
    <span${idAttr} class="text-[var(--text-secondary)] font-mono text-end truncate min-w-0 tabular-nums">${_esc(value)}</span>
  </div>`;
}

/** Format milliseconds to human-readable duration */
/** @param {number} ms */
function fmtDuration(ms) {
    if (!ms || ms <= 0) return '< 1s';
    if (ms < 1000) return `${ms}ms`;
    if (ms < 60000) return `${Math.floor(ms / 1000)}s`;
    const m = Math.floor(ms / 60000);
    const s = Math.floor((ms % 60000) / 1000);
    return s > 0 ? `${m}m ${s}s` : `${m}m`;
}

// ============================================
// Bulk Actions
// ============================================

async function handleCloseAllConnections() {
    const btn = document.getElementById('close-all-conns-btn');
    if (!btn) return;

    if (_bulkCloseInFlight) return;
    const generation = _pollGeneration;
    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    _bulkCloseInFlight = true;
    setButtonLoading(btn, t, 'closing');

    try {
        const now = Date.now();
        let failed = 0;
        let closedMatching = 0;
        // A poll running during the close may have archived some of them already.
        /** @param {any} conn */
        const archiveOnce = (conn) => archiveConnectionOnce(conn, now);
        if (connectionsSearchQuery) {
            // Searching: close only the connections the list is showing, and archive
            // only those the core actually closed.
            const matching = filterConnsBySearch(cachedConnections);
            const results = await Promise.allSettled(matching.map((/** @type {any} */ c) => closeConnection(c.id)));
            /** @type {Set<string>} */
            const closedIds = new Set();
            results.forEach((r, i) => {
                if (r.status !== 'fulfilled') { failed += 1; return; }
                const conn = matching[i];
                closedIds.add(conn.id);
                userClosedIds.add(conn.id);
                archiveOnce(conn);
                delete connAccumulators[conn.id];
            });
            closedMatching = closedIds.size;
            // Already archived: the refresh below must not archive them a second time.
            cachedConnections = cachedConnections.filter((/** @type {any} */ c) => !closedIds.has(c.id));
        } else {
            // Archive what the core holds right now, not the last poll's snapshot
            // (connections opened since, or already gone, would be wrong).
            let live = cachedConnections;
            try {
                const data = /** @type {any} */ (await getConnections());
                live = listedConnections(data).filter((/** @type {any} */ c) => !userClosedIds.has(c.id));
            } catch { /* fall back to the last poll */ }
            // Connections from the last poll that the core already dropped would never
            // reach the Closed tab once the cache is emptied: archive them too.
            const liveIds = new Set(live.map((/** @type {any} */ c) => c.id));
            const ended = cachedConnections.filter((/** @type {any} */ c) => !liveIds.has(c.id) && !userClosedIds.has(c.id));
            await closeAllConnections();
            // A poll of this same visit that ran during the close may have
            // listed connections opened meanwhile: the core closed those too.
            // A newer visit's list is its own and is left alone.
            // The core does not promise to close one opened while the close
            // ran, so only those it no longer lists are taken as closed; when
            // it cannot be read, none of them are.
            let addedMeanwhile = generation === _pollGeneration
                ? cachedConnections.filter((/** @type {any} */ c) => !liveIds.has(c.id) && !userClosedIds.has(c.id)
                    && !ended.some((/** @type {any} */ e) => e.id === c.id))
                : [];
            if (addedMeanwhile.length > 0) {
                try {
                    const after = /** @type {any} */ (await getConnections());
                    // A body without a list confirms nothing: none count as gone.
                    // `connections: null` is the core's empty list.
                    const stillListed = new Set(listedConnections(after).map((/** @type {any} */ c) => c.id));
                    addedMeanwhile = addedMeanwhile.filter((/** @type {any} */ c) => !stillListed.has(c.id));
                } catch {
                    addedMeanwhile = [];
                }
            }
            /** @type {Set<string>} */
            const handled = new Set();
            // Opened while the close ran: closed once it was confirmed, not
            // at the time the close began (before they started).
            const confirmedAt = Date.now();
            const meanwhileIds = new Set(addedMeanwhile.map((/** @type {any} */ c) => c.id));
            for (const conn of [...ended, ...live, ...addedMeanwhile]) {
                handled.add(conn.id);
                userClosedIds.add(conn.id);
                if (meanwhileIds.has(conn.id)) archiveConnectionOnce(conn, confirmedAt);
                else archiveOnce(conn);
                delete connAccumulators[conn.id];
            }
            // Only what this close handled: when the page was opened again
            // meanwhile, its own fetch has filled the list with newer ones.
            cachedConnections = cachedConnections.filter((/** @type {any} */ c) => !handled.has(c.id));
        }
        if (closedConnections.length > MAX_CLOSED_CONNS) closedConnections.length = MAX_CLOSED_CONNS;
        if (failed > 0) showNotification(t.closeConnsFailed || 'Failed to close connections', 'error');
        else if (connectionsSearchQuery) showNotification(tFmt('matchingConnsClosed', { count: closedMatching }), 'success');
        else showNotification(t.connsClosed || 'All connections closed', 'success');
        // Counted and drawn here: the refresh waits for a poll in flight
        // first, and can fail or be skipped (page left). The badge counts
        // the archive wherever the user is; the list and stats only while
        // the visit that started the close is still on screen.
        updateClosedBadge();
        if (generation === _pollGeneration && _pageOpen) {
            updateConnStats(cachedConnections);
            renderConnectionList(
                currentConnTab === 'active' ? cachedConnections : closedConnections,
                currentConnTab,
            );
        }
        await refreshAfterClose(generation);
    } catch {
        showNotification(t.closeConnsFailed || 'Failed to close connections', 'error');
    } finally {
        _bulkCloseInFlight = false;
        // Also resets the Close All button, which the page keeps across visits.
        switchConnTab(currentConnTab);
    }
}

async function handleClearClosedConnections() {
    const btn = document.getElementById('close-all-conns-btn');
    if (!btn) return;
    if (_bulkCloseInFlight) return;

    const t = /** @type {any} */ (translations)[currentLang] ?? {};
    setButtonLoading(btn, t, 'clearing');

    try {
        // While searching, clear only what the search shows (as "Close N matching" does).
        if (connectionsSearchQuery) {
            const shown = new Set(filterConnsBySearch(closedConnections));
            closedConnections = closedConnections.filter((/** @type {any} */ c) => !shown.has(c));
            showNotification((t.matchingHistoryCleared || 'Cleared @@count@@ matching entries').replace('@@count@@', String(shown.size)), 'success');
        } else {
            closedConnections = [];
            showNotification(t.connsCleared || 'Closed history cleared', 'success');
        }
        renderConnectionList(connectionsSearchQuery ? filterConnsBySearch(closedConnections) : [], 'closed');

        updateClosedBadge();
    } catch {
        showNotification(t.clearConnsFailed || 'Failed to clear history', 'error');
    } finally {
        switchConnTab(currentConnTab);
    }
}

// ============================================
// UI Helpers
// ============================================

function updateClosedBadge() {
    // The count rides on the tab itself: "Closed · 3". It has its own span, so a
    // language change (which rewrites [data-i18n] text) keeps it.
    const count = document.getElementById('conn-tab-closed-count');
    if (!count) return;
    // Only on a change: each write is a mutation the tab thumb re-measures for.
    const text = ` · ${closedConnections.length}`;
    if (count.textContent !== text) count.textContent = text;
}

// Removed: updateMetaLine — connections-meta line deleted from UI

// ============================================
// Shared Utilities
// ============================================

/**
 * Clone a DOM node and replace the original — prevents duplicate event listeners.
 * Returns the new clone for binding.
 */
/**
 * @param {Element|null} el
 * @returns {Element|null}
 */
function bindOnce(el) {
    if (!el) return null;
    const clone = /** @type {Element} */ (el.cloneNode(true));
    el.parentNode?.replaceChild(clone, el);
    return clone;
}

/** The spinner arc (icons.js loading) drawn inside a button's own <svg>. */
const SPINNER_ARC = '<path d="M21 12a9 9 0 1 1-6.219-8.56"/>';

/**
 * Put a button (Close All / Clear All, the detail dialog's Close Connection)
 * into its working state: disabled and busy, its icon turned into the spinner,
 * its label saying what is happening, at an unchanged width.
 * @param {HTMLElement} btn
 * @param {any} t
 * @param {string} loadingText - translation key or fallback text
 */
function setButtonLoading(btn, t, loadingText) {
    if (!btn) return;
    /** @type {HTMLButtonElement} */ (btn).disabled = true;
    btn.setAttribute('aria-busy', 'true');
    const icon = btn.querySelector(':scope > svg');
    const text = /** @type {HTMLElement | null} */ (btn.querySelector(':scope > span'));
    if (icon) {
        icon.classList.add('animate-spin');
        setSvgContent(icon, SPINNER_ARC);
    }
    if (text) {
        setReservedLabel(text, t[loadingText] || loadingText, [text.textContent || '']);
        // A language switch mid-action must translate the busy label, not
        // put the idle one back (resetButton / switchConnTab restore it).
        if (t[loadingText]) {
            // Remember the idle key, or that there was none ('' = remove it
            // again on reset), unless an earlier busy state already did.
            const idleKey = text.getAttribute('data-i18n');
            if (!('idleI18n' in text.dataset)) text.dataset.idleI18n = idleKey && idleKey !== loadingText ? idleKey : '';
            text.setAttribute('data-i18n', loadingText);
        }
    }
}

/**
 * Give a button back its idle icon and label. Its own <svg> and <span> (and
 * their ids) stay in place; only their content changes.
 * @param {HTMLElement} btn
 * @param {string} iconSvg - inner markup of the idle icon
 * @param {string} text - button label text
 */
function resetButton(btn, iconSvg, text) {
    if (!btn) return;
    /** @type {HTMLButtonElement} */ (btn).disabled = false;
    btn.removeAttribute('aria-busy');
    const icon = btn.querySelector(':scope > svg');
    const label = btn.querySelector(':scope > span');
    if (icon) {
        icon.classList.remove('animate-spin');
        setSvgContent(icon, iconSvg);
    }
    if (label instanceof HTMLElement) {
        label.textContent = text;
        if ('idleI18n' in label.dataset) {
            if (label.dataset.idleI18n) label.setAttribute('data-i18n', label.dataset.idleI18n);
            else label.removeAttribute('data-i18n');
            delete label.dataset.idleI18n;
        }
    }
}

/**
 * Create an archived (closed) snapshot of a connection for history.
 * Centralizes the shape so all callers produce identical objects.
 * @param {object} conn - raw connection object
 * @param {number} closedAt - timestamp
 * @returns {object} archived connection with dlTotal/ulTotal/dlSpeed/ulSpeed/isClosed
 */
/**
 * @param {any} conn
 * @param {number} closedAt
 */
function archiveConnection(conn, closedAt) {
    // Opened since the last poll (no accumulator yet): the core's own counters are its totals.
    const acc = connAccumulators[conn.id]
        ?? { dl: conn.download ?? 0, ul: conn.upload ?? 0, dlSpeed: 0, ulSpeed: 0 };
    return {
        ...conn,
        closedAt,
        dlTotal: acc.dl,
        ulTotal: acc.ul,
        dlSpeed: acc.dlSpeed ?? 0,
        ulSpeed: acc.ulSpeed ?? 0,
        download: conn.download ?? 0,
        upload: conn.upload ?? 0,
        isClosed: true,
    };
}

/**
 * Resolve speed + total display values for a connection.
 * Used by buildConnectionRow, showConnDetail, and refreshDetailPanel.
 * @param {object} conn - connection object
 * @param {string} mode - 'active' | 'closed'
 * @returns {{ dlSpeed: string, ulSpeed: string, dlTotal: string, ulTotal: string }}
 */
/**
 * @param {any} conn
 * @param {string} mode
 */
function resolveConnStats(conn, mode) {
    if (mode === 'closed') {
        // A closed connection has no speed: show how long it lasted and when it closed.
        const start = connStartMs(conn);
        return {
            dlSpeed: start && conn.closedAt ? fmtDuration(Math.max(0, conn.closedAt - start)) : '—',
            ulSpeed: conn.closedAt ? formatClosedTime(conn.closedAt) : '—',
            dlTotal: formatBytes(conn.dlTotal ?? 0),
            ulTotal: formatBytes(conn.ulTotal ?? 0),
        };
    }
    // Opened since the last poll (no accumulator yet): the core's own counters are its totals.
    const acc = connAccumulators[conn.id]
        ?? { dl: conn.download ?? 0, ul: conn.upload ?? 0, dlSpeed: 0, ulSpeed: 0 };
    const speed = (/** @type {number} */ v) => formatSpeed(Math.max(0, v));
    return {
        dlSpeed: speed(acc.dlSpeed ?? 0),
        ulSpeed: speed(acc.ulSpeed ?? 0),
        dlTotal: formatBytes(acc.dl),
        ulTotal: formatBytes(acc.ul),
    };
}
