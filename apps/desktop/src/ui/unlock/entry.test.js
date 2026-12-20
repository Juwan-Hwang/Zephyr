import { describe, it, expect, vi, beforeEach } from 'vitest';

/** Runs the mocked runner hands out, by leaf. */
const runs = new Map();
let busy = false;
/** @type {string | null} */
let active = null;

vi.mock('./runner.js', async () => ({
    onUnlockChange: vi.fn(),
    unlockRunOf: (/** @type {string} */ leaf) => runs.get(leaf),
    startUnlockCheck: vi.fn(),
    cancelUnlockCheck: vi.fn(),
    retryService: vi.fn(),
    isUnlockBusy: () => busy,
    activeUnlockLeaf: () => active,
    queuedUnlockLeaves: () => [],
    resetUnlockResults: vi.fn(),
    reconcileUnlockResults: vi.fn(),
    revalidateUnlockNodes: vi.fn(async () => {}),
    // The real counting, so these tests follow it.
    progressOf: (/** @type {typeof import('./runner.js')} */ (await vi.importActual('./runner.js'))).progressOf,
}));
vi.mock('../navigation.js', () => ({ navigateTo: vi.fn() }));
vi.mock('../tray.js', () => ({ copyToClipboard: vi.fn() }));
vi.mock('../notifications.js', () => ({ showNotification: vi.fn() }));

/** @param {string} id @param {string} verdict @param {string | null} [reason] */
const result = (id, verdict, reason = null) => ({
    id, name: id, category: 'ai', surface: 'web', verdict, basis: 'service_response',
    region: 'JP', reason, note: null, evidence: [], elapsed_ms: 1,
});

/** A finished run: 2 available, 1 refused, 1 undetermined, 0 originals only. */
function doneRun() {
    const list = [result('chatgpt', 'available'), result('claude', 'available'), result('netflix', 'restricted'), result('tiktok', 'undetermined', 'timeout')];
    return { state: 'done', finishedAt: Date.now(), items: new Map(list.map((r) => [r.id, { id: r.id, state: 'done', result: r }])) };
}

/** The node record the Home card passes with its leaf. @param {string} name */
const rec = (name) => ({ name, type: name === 'DIRECT' ? 'Direct' : 'Vless' });

beforeEach(() => {
    runs.clear();
    busy = false;
    active = null;
    document.body.innerHTML = '<div id="dz-node-ip"></div><div class="dz-node-unlock" id="dz-node-unlock" hidden></div><div data-page="unlock" class="hidden"></div>';
});

describe('Home card unlock line', () => {
    it('is a plain line that starts the check when the node was not checked', async () => {
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('JP 01', undefined, rec('JP 01'));
        const row = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock'));
        expect(row.hidden).toBe(false);
        expect(row.dataset.state).toBe('idle');
        const start = /** @type {HTMLElement} */ (row.querySelector('[data-entry="start"]'));
        expect(start?.tagName).toBe('BUTTON');
        // No separate box beside it in this state.
        expect(row.querySelectorAll('button')).toHaveLength(1);
        // The line itself starts the check for this node.
        const runner = await import('./runner.js');
        entry.initUnlockEntries();
        vi.mocked(runner.startUnlockCheck).mockClear();
        start.click();
        expect(runner.startUnlockCheck).toHaveBeenCalledWith(['JP 01']);
    });

    it('moves focus to the node picker when the row it was in goes away', async () => {
        document.body.insertAdjacentHTML('afterbegin', '<button id="dz-node-picker-btn">pick</button>');
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('JP 07', undefined, rec('JP 07'));
        const start = /** @type {HTMLElement} */ (document.querySelector('#dz-node-unlock [data-entry="start"]'));
        start.focus();
        expect(document.activeElement).toBe(start);
        // The card now shows DIRECT: no row, and focus does not fall to the page.
        entry.setHomeUnlockNode('DIRECT', undefined, rec('DIRECT'));
        expect(/** @type {HTMLElement} */ (document.getElementById('dz-node-unlock')).hidden).toBe(true);
        expect(document.activeElement?.id).toBe('dz-node-picker-btn');
    });

    it('marks a stopped run on the Home card instead of showing it as complete', async () => {
        const run = doneRun();
        run.state = 'cancelled';
        run.items.set('gemini', { id: 'gemini', state: 'cancelled' });
        runs.set('JP 03', run);
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('JP 03', undefined, rec('JP 03'));
        const main = /** @type {HTMLElement} */ (document.querySelector('#dz-node-unlock [data-entry="open"]'));
        expect(main.hasAttribute('data-partial')).toBe(true);
        expect(main.querySelector('.ul-entry-partial')?.textContent).toBe('1');
        // A finished run with every answer in stays unmarked.
        runs.set('JP 04', doneRun());
        entry.setHomeUnlockNode('JP 04', undefined, rec('JP 04'));
        expect(document.querySelector('#dz-node-unlock [data-entry="open"]')?.hasAttribute('data-partial')).toBe(false);
        // A finished run whose unanswered rows were only stopped says so.
        const retried = doneRun();
        retried.items.set('gemini', { id: 'gemini', state: 'cancelled' });
        runs.set('JP 05', retried);
        entry.setHomeUnlockNode('JP 05', undefined, rec('JP 05'));
        const label = document.querySelector('#dz-node-unlock [data-entry="open"]')?.getAttribute('aria-label') || '';
        expect(label).toContain('Stopped');
        expect(label).toContain('Checks stopped: 1');
        // Failed and stopped rows are counted apart.
        const mixed = doneRun();
        mixed.items.set('gemini', { id: 'gemini', state: 'failed' });
        mixed.items.set('claude', { id: 'claude', state: 'cancelled' });
        mixed.items.set('grok', { id: 'grok', state: 'cancelled' });
        runs.set('JP 06', mixed);
        entry.setHomeUnlockNode('JP 06', undefined, rec('JP 06'));
        const marks = [...document.querySelectorAll('#dz-node-unlock .ul-entry-partial')].map((m) => `${m.getAttribute('data-kind')}:${m.textContent}`);
        expect(marks).toEqual(['failed:1', 'stopped:2']);
        // The label a screen reader hears names both: all unfinished, and
        // how many of them failed.
        const mixedLabel = document.querySelector('#dz-node-unlock [data-entry="open"]')?.getAttribute('aria-label') || '';
        expect(mixedLabel).toContain('Unfinished checks: 3');
        expect(mixedLabel).toContain('Checks stopped: 2');
        expect(document.querySelector('#dz-node-unlock .ul-entry-partial[data-kind="stopped"]')?.getAttribute('title')).toBe('Checks stopped: 2');
        expect(mixedLabel).toContain('Checks that failed: 1');
    });

    it('offers no check for DIRECT and other special exits', async () => {
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('DIRECT', undefined, rec('DIRECT'));
        const row = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock'));
        expect(row.hidden).toBe(true);
        // A local outbound of such a type under its own name, or a group not resolved yet.
        entry.setHomeUnlockNode('Local', undefined, { name: 'Local', type: 'Direct' });
        expect(row.hidden).toBe(true);
        entry.setHomeUnlockNode('Auto', undefined, { name: 'Auto', type: 'URLTest', all: ['JP 01'] });
        expect(row.hidden).toBe(true);
        // PASS-RULE and REMATCH outbounds, as the page's picker leaves them out.
        entry.setHomeUnlockNode('my-pass', undefined, { name: 'my-pass', type: 'PassRule' });
        expect(row.hidden).toBe(true);
        entry.setHomeUnlockNode('again', undefined, { name: 'again', type: 'Rematch' });
        expect(row.hidden).toBe(true);
        // No record: a name that may still be an unresolved group.
        entry.setHomeUnlockNode('Pending');
        expect(row.hidden).toBe(true);
        entry.setHomeUnlockNode('JP 01', undefined, { name: 'JP 01', type: 'Vless' });
        expect(row.hidden).toBe(false);
        expect(entry.leafNodes([{ name: 'DIRECT', type: 'Direct' }, { name: 'drop', type: 'RejectDrop' }, { name: 'dns-out', type: 'Dns' }, { name: 'my-pass', type: 'PassRule' }, { name: 'again', type: 'Rematch' }, { name: 'JP 01', type: 'Vless' }]).map((n) => n.name)).toEqual(['JP 01']);
        // Config spellings of groups: `select`, underscores.
        expect(entry.leafNodes([{ name: 'Pick', type: 'Select' }, { name: 'Auto', type: 'url_test' }, { name: 'LB', type: 'load_balance' }, { name: 'US 02', type: 'Trojan' }]).map((n) => n.name)).toEqual(['US 02']);
        // A record with members is a group whatever its type says.
        expect(entry.leafNodes([{ name: 'Auto', all: ['JP 01'] }, { name: 'Odd', type: 'Custom', all: [] }, { name: 'JP 01', type: 'Vless' }]).map((n) => n.name)).toEqual(['JP 01']);
    });

    it('checks from Proxies only a node the page\'s picker offers', async () => {
        const entry = await import('./entry.js');
        expect(entry.isUnlockLeaf('again', { name: 'again', type: 'Rematch' })).toBe(false);
        expect(entry.isUnlockLeaf('my-pass', { name: 'my-pass', type: 'PassRule' })).toBe(false);
        expect(entry.isUnlockLeaf('JP 01', { name: 'JP 01', type: 'Vless' })).toBe(true);
        expect(entry.isUnlockLeaf('JP 01', undefined)).toBe(false);
        // A REMATCH outbound asked for by name opens nothing.
        const { navigateTo } = await import('../navigation.js');
        vi.mocked(navigateTo).mockClear();
        entry.openUnlockForNode('again', [{ name: 'again', type: 'Rematch' }, { name: 'JP 01', type: 'Vless' }]);
        expect(navigateTo).not.toHaveBeenCalled();
        entry.openUnlockForNode('JP 01', [{ name: 'again', type: 'Rematch' }, { name: 'JP 01', type: 'Vless' }]);
        expect(navigateTo).toHaveBeenCalledWith('unlock');
    });

    it('speaks progress, the result and a failure through a status region the repaints keep', async () => {
        const items = new Map([['a', { id: 'a', state: 'done' }], ['b', { id: 'b', state: 'running' }]]);
        runs.set('JP 03', { state: 'running', items });
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('JP 03', undefined, rec('JP 03'));
        const live = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock-status'));
        expect(live.getAttribute('role')).toBe('status');
        expect(live.getAttribute('aria-live')).toBe('polite');
        expect(live.textContent).not.toBe('');
        // The row's own markup holds no live region of its own.
        expect(document.querySelector('#dz-node-unlock [aria-live]')).toBeNull();
        runs.set('JP 03', doneRun());
        entry.paintHomeEntry();
        expect(document.getElementById('dz-node-unlock-status')).toBe(live);
        expect(live.textContent).toBe(document.querySelector('#dz-node-unlock [data-entry="open"]')?.getAttribute('aria-label'));
        runs.set('JP 03', { state: 'error', items: new Map() });
        entry.paintHomeEntry();
        expect(document.getElementById('dz-node-unlock-status')).toBe(live);
        expect(live.textContent).toBe('Check could not run');
    });

    it('keeps Stop reachable while another node is being checked', async () => {
        busy = true;
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('JP 09', undefined, rec('JP 09'));
        const row = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock'));
        expect(row.dataset.state).toBe('idle');
        expect(row.querySelector('[data-entry="start"]')?.getAttribute('aria-disabled')).toBe('true');
        expect(row.querySelector('[data-entry="stop"]')).not.toBeNull();
    });

    it('swaps rerun for Stop while another node is being checked, results kept', async () => {
        runs.set('JP 04', doneRun());
        runs.set('JP 05', { state: 'error', error: 'no_listener', items: new Map() });
        busy = true;
        active = 'US 01';
        const entry = await import('./entry.js');
        const row = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock'));
        for (const leaf of ['JP 04', 'JP 05']) {
            entry.setHomeUnlockNode(leaf, undefined, rec(leaf));
            expect(row.querySelector('[data-entry="stop"]'), leaf).not.toBeNull();
            expect(row.querySelector('[data-entry="rerun"]'), leaf).toBeNull();
            expect(row.querySelector('[data-entry="open"]'), leaf).not.toBeNull();
        }
    });

    it('shows the counts as one button, fades zeros, and keeps rerun as a small trailing icon button', async () => {
        runs.set('JP 02', doneRun());
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('JP 02', undefined, rec('JP 02'));
        const row = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock'));
        expect(row.dataset.state).toBe('done');
        const open = /** @type {HTMLElement} */ (row.querySelector('[data-entry="open"]'));
        expect(open.getAttribute('aria-label')).toContain('2 available, 1 refused, 0 originals only, 1 undetermined');
        const counts = [...row.querySelectorAll('.ul-entry-count')].map((c) => [c.getAttribute('data-outcome'), c.textContent, c.hasAttribute('data-zero')]);
        expect(counts).toEqual([['ok', '2', false], ['denied', '1', false], ['originals', '0', true], ['pending', '1', false]]);
        const rerun = /** @type {HTMLElement} */ (row.querySelector('[data-entry="rerun"]'));
        expect(rerun.classList.contains('ul-entry-side')).toBe(true);
        expect(rerun.getAttribute('aria-label')).toBeTruthy();
    });

    it('draws progress as a hairline inside the line while checking, with Stop at its end', async () => {
        const items = new Map([['a', { id: 'a', state: 'done' }], ['b', { id: 'b', state: 'running' }]]);
        runs.set('JP 03', { state: 'running', items });
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('JP 03', undefined, rec('JP 03'));
        const row = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock'));
        expect(row.dataset.state).toBe('running');
        const bar = /** @type {HTMLElement} */ (row.querySelector('[data-entry="open"] .ul-entry-bar i'));
        expect(bar.getAttribute('style')).toContain('--p:50.0%');
        expect(row.querySelector('[data-entry="stop"]')).not.toBeNull();
        expect(row.querySelector('[data-entry="rerun"]')).toBeNull();
    });
});

describe('Unlock page summary', () => {
    // page.js keeps its root and view per module: start each case on the
    // freshly written DOM with a new view.
    beforeEach(() => { vi.resetModules(); });

    it('uses the counts as the only filter, led by All with the total', async () => {
        runs.set('JP 02', doneRun());
        const page = await import('./page.js');
        page.openUnlockPage({ leaf: 'JP 02', mode: 'single' });
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        const group = /** @type {HTMLElement} */ (root.querySelector('.ul-stats'));
        expect(group.getAttribute('role')).toBe('group');
        const stats = [...group.querySelectorAll('button.ul-stat')];
        expect(stats.map((b) => b.getAttribute('data-filter'))).toEqual(['all', 'ok', 'denied', 'originals', 'pending']);
        expect(stats.map((b) => b.querySelector('.ul-stat-n')?.textContent)).toEqual(['4', '2', '1', '0', '1']);
        expect(stats[0].getAttribute('aria-pressed')).toBe('true');
        expect(stats[3].hasAttribute('data-zero')).toBe(true);
        // The old second row of filter pills is gone.
        expect(root.querySelector('.ul-filters')).toBeNull();

        const shownRows = () => [...root.querySelectorAll('.ul-row')].map((li) => li.getAttribute('data-id')).sort();
        expect(shownRows()).toEqual(['chatgpt', 'claude', 'netflix', 'tiktok']);
        /** @type {HTMLElement} */ (stats[2]).click();
        expect(page._viewState().filter).toBe('denied');
        const pressed = root.querySelector('.ul-stat[aria-pressed="true"]');
        expect(pressed?.getAttribute('data-filter')).toBe('denied');
        expect(shownRows()).toEqual(['netflix']);
        // Pressing it again returns to all.
        /** @type {HTMLElement} */ (root.querySelector('.ul-stat[data-filter="denied"]')).click();
        expect(page._viewState().filter).toBe('all');
        expect(shownRows()).toEqual(['chatgpt', 'claude', 'netflix', 'tiktok']);
    });

    it('compares real nodes only, six by default, led by the node in use', async () => {
        const entry = await import('./entry.js');
        const page = await import('./page.js');
        const nodes = Array.from({ length: 8 }, (_, i) => ({ name: `N${i}`, type: 'Vless' }));
        entry.openUnlockCompare([{ name: 'DIRECT', type: 'Direct' }, ...nodes], 'DIRECT');
        expect(page._viewState().leaf).toBe('N0');
        expect(page._viewState().nodes.map((/** @type {any} */ n) => n.name)).not.toContain('DIRECT');
        expect([...page._viewState().picked]).toEqual(['N0', 'N1', 'N2', 'N3', 'N4', 'N5']);
        entry.openUnlockCompare(nodes, 'N7');
        expect(page._viewState().leaf).toBe('N7');
        // The node in use leads the columns and the run queue, as it leads the pick.
        expect([...page._viewState().picked]).toEqual(['N7', 'N0', 'N1', 'N2', 'N3', 'N4']);
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        const cols = [...root.querySelectorAll('.ul-col-btn')].map((b) => /** @type {HTMLElement} */ (b).dataset.node);
        expect(cols).toEqual(['N7', 'N0', 'N1', 'N2', 'N3', 'N4']);
        const runner = await import('./runner.js');
        vi.mocked(runner.startUnlockCheck).mockClear();
        /** @type {HTMLElement} */ (root.querySelector('[data-act="compare-run"]')).click();
        expect(vi.mocked(runner.startUnlockCheck).mock.calls[0][0]).toEqual(['N7', 'N0', 'N1', 'N2', 'N3', 'N4']);
        // Already among the first six: moved to the front, the others in order.
        entry.openUnlockCompare(nodes, 'N4');
        expect([...page._viewState().picked]).toEqual(['N4', 'N0', 'N1', 'N2', 'N3', 'N5']);
    });

    it('keeps "All" usable while a filter hides a run with no results', async () => {
        const page = await import('./page.js');
        runs.set('A1', doneRun());
        runs.set('A2', { state: 'cancelled', items: new Map([['chatgpt', { id: 'chatgpt', state: 'cancelled' }]]) });
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'single' });
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        /** @type {HTMLElement} */ (root.querySelector('.ul-stat[data-filter="denied"]')).click();
        /** @type {HTMLElement} */ (root.querySelector('[data-act="picker"]')).click();
        /** @type {HTMLElement} */ (root.querySelector('[data-act="pick"][data-node="A2"]')).click();
        const all = /** @type {HTMLButtonElement} */ (root.querySelector('.ul-stat[data-filter="all"]'));
        expect(all.disabled).toBe(false);
        expect(/** @type {HTMLButtonElement} */ (root.querySelector('.ul-stat[data-filter="denied"]')).disabled).toBe(true);
        all.click();
        expect(page._viewState().filter).toBe('all');
    });

    it('says in the comparison why a node has no results', async () => {
        const cancelled = { id: 'chatgpt', state: 'cancelled' };
        runs.set('A1', { state: 'error', error: 'no_listener', items: new Map([['chatgpt', cancelled]]) });
        const page = await import('./page.js');
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'compare', picked: ['A1', 'A2'] });
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        const head = /** @type {HTMLElement} */ (root.querySelector('.ul-col-btn[data-node="A1"] .ul-col-meta'));
        expect(head.dataset.state).toBe('error');
        expect(head.textContent).not.toBe('');
        const cell = /** @type {HTMLElement} */ (root.querySelector('td .ul-cell[data-state="cancelled"]'));
        expect(cell.querySelector('svg')).not.toBeNull();
        // The never-run node stays distinguishable.
        expect(root.querySelector('.ul-col-btn[data-node="A2"] .ul-col-meta')?.getAttribute('data-state')).toBe('none');
    });

    it('names a running column by its progress, and announces a failed run through the live region', async () => {
        runs.set('A1', { state: 'running', items: new Map([['chatgpt', { id: 'chatgpt', state: 'done', result: result('chatgpt', 'available') }], ['claude', { id: 'claude', state: 'running' }]]) });
        runs.set('A2', { state: 'error', error: 'no_listener', items: new Map([['chatgpt', { id: 'chatgpt', state: 'cancelled' }]]) });
        active = 'A1';
        busy = true;
        const page = await import('./page.js');
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'compare', picked: ['A1', 'A2'] });
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        const label = root.querySelector('.ul-col-btn[data-node="A1"]')?.getAttribute('aria-label') ?? '';
        expect(label.startsWith('A1: ')).toBe(true);
        // One of two finished: the count after the name, not the name's own 1.
        expect(label.slice('A1: '.length)).toMatch(/(^|\D)1\/2(\D|$)/);
        page.openUnlockPage({ leaf: 'A2', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'single' });
        const bannerEl = /** @type {HTMLElement} */ (root.querySelector('.ul-banner.is-error'));
        expect(bannerEl.getAttribute('role')).toBeNull();
        expect(bannerEl.querySelector('[data-live]')).not.toBeNull();
        // The failure text itself reaches the persistent live region.
        const said = bannerEl.querySelector('[data-live]')?.textContent?.trim() ?? '';
        expect(said).not.toBe('');
        expect(document.querySelector('[data-unlock-live]')?.textContent).toContain(said);
    });

    it('says a comparison column was stopped before any answer', async () => {
        runs.set('A1', { state: 'cancelled', items: new Map([['chatgpt', { id: 'chatgpt', state: 'cancelled' }]]) });
        const page = await import('./page.js');
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'compare', picked: ['A1', 'A2'] });
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        const btn = /** @type {HTMLElement} */ (root.querySelector('.ul-col-btn[data-node="A1"]'));
        expect(btn.querySelector('.ul-col-meta')?.getAttribute('data-state')).toBe('cancelled');
        expect(btn.getAttribute('aria-label')).toBe('A1: Cancelled');
    });

    it('returns focus to the Home row after a finishing check repainted it', async () => {
        const running = doneRun();
        running.state = 'running';
        running.items.set('gemini', { id: 'gemini', state: 'running' });
        runs.set('JP 09', running);
        const entry = await import('./entry.js');
        entry.setHomeUnlockNode('JP 09', undefined, rec('JP 09'));
        const opener = /** @type {HTMLElement} */ (document.querySelector('#dz-node-unlock [data-entry="open"]'));
        opener.focus();
        const page = await import('./page.js');
        page.openUnlockPage({ leaf: 'JP 09', mode: 'single' });
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        root.classList.remove('hidden');
        page.rerenderUnlockPage();
        // The check finishes: the Home row draws a new button.
        runs.set('JP 09', doneRun());
        entry.paintHomeEntry();
        expect(opener.isConnected).toBe(false);
        /** @type {HTMLElement | null} */ (root.querySelector('[data-act="back"]'))?.click();
        expect(document.activeElement).toBe(document.querySelector('#dz-node-unlock [data-entry="open"]'));
    });

    it('returns focus to the landed page heading when the opener was disabled meanwhile', async () => {
        const proxies = document.createElement('div');
        proxies.setAttribute('data-page', 'proxies');
        proxies.innerHTML = '<h1>Proxies</h1><button type="button" id="opener">Check</button>';
        document.body.append(proxies);
        const opener = /** @type {HTMLButtonElement} */ (document.getElementById('opener'));
        opener.focus();
        const page = await import('./page.js');
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }], mode: 'single', from: 'proxies' });
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        root.classList.remove('hidden');
        page.rerenderUnlockPage();
        // A speed test disabled the action that opened the page.
        opener.disabled = true;
        root.classList.add('hidden');
        /** @type {HTMLElement | null} */ (root.querySelector('[data-act="back"]'))?.click();
        expect(document.activeElement).toBe(proxies.querySelector('h1'));
    });

    it('starts nothing from a selection of a replaced runtime until reopened', async () => {
        const page = await import('./page.js');
        const runner = await import('./runner.js');
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'compare', picked: ['A1', 'A2'] });
        page.retireUnlockSelection();
        expect([...page._viewState().picked]).toEqual([]);
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        // The page says why nothing can start, in a live region.
        root.classList.remove('hidden');
        page.rerenderUnlockPage();
        expect(root.querySelector('.ul-banner [data-live]')?.textContent).toContain('Reopen the check');
        vi.mocked(runner.startUnlockCheck).mockClear();
        /** @type {HTMLElement | null} */ (root.querySelector('[data-act="compare-run"]'))?.click();
        expect(runner.startUnlockCheck).not.toHaveBeenCalled();
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }], mode: 'single' });
        expect(root.querySelector('[data-act="start"]')?.hasAttribute('disabled')).toBe(false);
        expect(root.querySelector('.ul-banner')).toBeNull();
    });

    it('retires the Home row\'s node when the runtime is replaced', async () => {
        const entry = await import('./entry.js');
        const { Bus, Events } = await import('../events.js');
        entry.initUnlockEntries();
        entry.setHomeUnlockNode('JP 01', undefined, rec('JP 01'));
        const row = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock'));
        expect(row.hidden).toBe(false);
        Bus.emit(Events.CORE_RESTARTED);
        expect(row.hidden).toBe(true);
        // The card naming a node of the new runtime brings it back.
        entry.setHomeUnlockNode('JP 01', undefined, rec('JP 01'));
        expect(row.hidden).toBe(false);
    });

    it('an invalidation that does not keep the selections hides the Home row until the card reads the node', async () => {
        const entry = await import('./entry.js');
        const { Bus, Events } = await import('../events.js');
        entry.initUnlockEntries();
        entry.setHomeUnlockNode('JP 01', undefined, rec('JP 01'));
        const row = /** @type {HTMLElement} */ (document.getElementById('dz-node-unlock'));
        Bus.emit(Events.DIAGNOSTICS_INVALIDATED, { selectionsPreserved: true, rulesChanged: false });
        expect(row.hidden).toBe(false);
        Bus.emit(Events.DIAGNOSTICS_INVALIDATED);
        expect(row.hidden).toBe(true);
        entry.setHomeUnlockNode('JP 01', undefined, rec('JP 01'));
        expect(row.hidden).toBe(false);
    });

    it('retires the page selection when an invalidation does not confirm it survived', async () => {
        const entry = await import('./entry.js');
        const page = await import('./page.js');
        const { Bus, Events } = await import('../events.js');
        entry.initUnlockEntries();
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'compare', picked: ['A1', 'A2'] });
        Bus.emit(Events.DIAGNOSTICS_INVALIDATED, { selectionsPreserved: true, rulesChanged: false });
        expect([...page._viewState().picked]).toEqual(['A1', 'A2']);
        expect(page._viewState().stale).toBeFalsy();
        // A reload seen only as a generation change: the nodes may be new.
        Bus.emit(Events.DIAGNOSTICS_INVALIDATED);
        expect([...page._viewState().picked]).toEqual([]);
        expect(page._viewState().stale).toBe(true);
    });

    it('drops a comparison selection from another group when the nodes change', async () => {
        const page = await import('./page.js');
        page.openUnlockPage({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'compare', picked: ['A1', 'A2'] });
        page.openUnlockPage({ leaf: 'B1', nodes: [{ name: 'B1' }, { name: 'B2' }], mode: 'single' });
        expect([...page._viewState().picked]).toEqual([]);
        // A group with no checkable node replaces the list too, and the
        // previous group's node is no longer the one shown.
        page.openUnlockPage({ nodes: [] });
        expect(page._viewState().nodes).toEqual([]);
        expect(page._viewState().leaf).toBe('');
    });

    it('closes the node picker with Esc without stopping the run', async () => {
        busy = true;
        const runner = await import('./runner.js');
        const page = await import('./page.js');
        page.openUnlockPage({ leaf: 'JP 02', nodes: [{ name: 'JP 02' }, { name: 'JP 03' }], mode: 'single' });
        const root = /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));
        root.classList.remove('hidden');
        /** @type {HTMLElement} */ (root.querySelector('.ul-picker-btn')).click();
        expect(page._viewState().pickerOpen).toBe(true);
        vi.mocked(runner.cancelUnlockCheck).mockClear();
        const opt = /** @type {HTMLElement} */ (root.querySelector('.ul-picker-opt'));
        opt.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        expect(page._viewState().pickerOpen).toBe(false);
        expect(runner.cancelUnlockCheck).not.toHaveBeenCalled();
    });
});
