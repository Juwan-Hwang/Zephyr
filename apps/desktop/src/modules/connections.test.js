// @ts-check
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

vi.mock('../api.js', () => ({
    getConnections: vi.fn(),
    closeConnection: vi.fn().mockResolvedValue(undefined),
    closeAllConnections: vi.fn().mockResolvedValue(undefined),
    isCoreReachable: vi.fn(() => true),
}));
vi.mock('../ui/notifications.js', () => ({ showNotification: vi.fn() }));
vi.mock('../i18n.js', () => ({
    translations: { en: {} },
    currentLang: 'en',
    applyTranslations: vi.fn(),
}));
vi.mock('../utils/logger.js', () => ({
    connectionsLogger: { debug: vi.fn(), info: vi.fn(), warn: vi.fn(), error: vi.fn() },
}));

import { getConnections, closeConnection, closeAllConnections } from '../api.js';

const mockedGetConnections = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (getConnections));

// The module keeps page state (and a one-time header binding) at module
// level, so each test loads a fresh copy against a fresh DOM.
/** @type {typeof import('./connections.js')} */
let mod;
const initConnectionsPage = () => mod.initConnectionsPage();
const destroyConnectionsPage = () => mod.destroyConnectionsPage();

/**
 * @param {string} id
 * @param {string} host
 * @param {number} download
 * @param {number} [upload]
 */
function conn(id, host, download, upload = 0) {
    return {
        id,
        metadata: { host, destinationIP: '1.1.1.1', destinationPort: '443', process: 'curl' },
        rule: 'Match',
        chains: ['DIRECT'],
        download,
        upload,
    };
}

/** Resolve pending promises. */
const flush = async () => { for (let i = 0; i < 5; i++) await Promise.resolve(); };

function list() {
    return /** @type {HTMLElement} */ (document.getElementById('connections-list'));
}
function rows() {
    return /** @type {HTMLElement[]} */ (Array.from(list().querySelectorAll('.conn-row')));
}
/** @param {HTMLElement} row */
function hostOf(row) {
    return row.querySelector('span')?.textContent;
}

/** Opens the detail dialog of the first row from the keyboard. */
function openFirstRow() {
    const row = rows()[0];
    row.focus();
    row.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
    return row;
}

/**
 * Clicks `buttonId` with `close` held open; returns what finishes that close.
 * @param {any} close
 * @param {string} buttonId
 */
async function holdClose(close, buttonId) {
    /** @type {(value?: any) => void} */
    let finishClose = () => {};
    vi.mocked(close).mockImplementationOnce(() => new Promise((resolve) => { finishClose = resolve; }));
    /** @type {HTMLElement} */ (document.getElementById(buttonId)).click();
    await flush();
    return (/** @type {any} */ value) => finishClose(value);
}
/** @param {HTMLElement} row */
function dlTotalOf(row) {
    return row.querySelector('.conn-rate--down + .conn-sub')?.textContent;
}

async function refresh() {
    // No refresh button any more: pause + resume fetches immediately.
    const pause = /** @type {HTMLElement} */ (document.getElementById('pause-conns-btn'));
    pause.click();
    pause.click();
    await flush();
}

describe('connections page list rendering', () => {
    beforeEach(async () => {
        vi.resetModules();
        mod = await import('./connections.js');
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="connections"></div>';
        mockedGetConnections.mockReset();
    });
    afterEach(() => {
        destroyConnectionsPage();
        vi.useRealTimers();
    });

    it('lets the header search give up width rather than push its buttons off the page', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [] });
        initConnectionsPage();
        await flush();
        const group = /** @type {HTMLElement} */ (document.querySelector('.conn-search')?.parentElement);
        expect(group.classList.contains('conn-actions')).toBe(true);
        expect(group.parentElement?.tagName).toBe('HEADER');
    });

    it('reuses row nodes across polls and patches only the traffic cells', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 100), conn('2', 'b.example', 100)] });
        initConnectionsPage();
        await flush();
        const first = rows();
        expect(first.map(hostOf)).toEqual(['a.example', 'b.example']);
        // Totals start from the core's cumulative counters, not from 0.
        expect(first.map(dlTotalOf)).toEqual(['100.00 B', '100.00 B']);

        vi.setSystemTime(Date.now() + 2000);
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 1100), conn('2', 'b.example', 100)] });
        await refresh();

        const second = rows();
        expect(second[0]).toBe(first[0]);
        expect(second[1]).toBe(first[1]);
        expect(dlTotalOf(second[0])).toBe('1.10 KB');
        expect(dlTotalOf(second[1])).toBe('100.00 B');
    });

    it('adds and removes rows as connections come and go', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        const [rowA] = rows();

        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('3', 'c.example', 0)] });
        await refresh();

        const now = rows();
        expect(now.map(hostOf)).toEqual(['a.example', 'c.example']);
        expect(now[0]).toBe(rowA);
    });

    it('retains the newest 200 archived connections after a disconnect burst', async () => {
        const burst = Array.from({ length: 205 }, (_, i) => conn(`burst-${i}`, `burst-${i}.example`, i));
        const survivor = conn('survivor', 'survivor.example', 10);
        mockedGetConnections.mockResolvedValue({ connections: [conn('old', 'old.example', 1)] });
        initConnectionsPage();
        await flush();
        mockedGetConnections.mockResolvedValue({ connections: [...burst, survivor] });
        await refresh();
        mockedGetConnections.mockResolvedValue({ connections: [survivor] });
        await refresh();

        expect(rows().map(hostOf)).toEqual(['survivor.example']);
        expect(document.getElementById('conn-tab-closed-count')?.textContent).toBe(' · 200');
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed')).click();
        const input = /** @type {HTMLInputElement} */ (document.getElementById('connections-search-input'));
        const search = (/** @type {string} */ value) => {
            input.value = value;
            input.dispatchEvent(new Event('input', { bubbles: true }));
        };
        search('burst-4.example');
        expect(rows()).toHaveLength(0);
        search('burst-5.example');
        expect(rows().map(hostOf)).toEqual(['burst-5.example']);
        expect(dlTotalOf(rows()[0])).toBe('5.00 B');
        search('burst-204.example');
        expect(rows().map(hostOf)).toEqual(['burst-204.example']);
        search('old.example');
        expect(rows()).toHaveLength(0);
    });

    it('produces the same markup as a fresh render', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        vi.setSystemTime(Date.now() + 2000);
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 5000)] });
        await refresh();
        const patched = rows()[0].outerHTML;

        // Fresh render of the same state: clear the list so the row is rebuilt.
        list().replaceChildren();
        await refresh();
        expect(rows()[0].outerHTML).toBe(patched);
    });

    it('shows the empty state and recovers from it', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [] });
        initConnectionsPage();
        await flush();
        expect(rows()).toHaveLength(0);
        expect(list().querySelector('#connections-empty')).not.toBeNull();

        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        await refresh();
        expect(rows()).toHaveLength(1);
        expect(list().querySelector('#connections-empty')).toBeNull();
    });

    it('does not leave the Closed tab\'s content under Active before the first answer', async () => {
        mockedGetConnections.mockReturnValue(new Promise(() => {}));
        initConnectionsPage();
        await flush();
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed')).click();
        expect(list().querySelector('#connections-closed-empty')).not.toBeNull();
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-active')).click();
        expect(list().querySelector('#connections-closed-empty')).toBeNull();
        // Nor does it claim there are no active connections yet.
        expect(list().querySelector('#connections-empty')).toBeNull();
    });

    it('a failed close from the detail dialog gives its button back its own label key', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        openFirstRow();
        vi.mocked(closeConnection).mockRejectedValueOnce(new Error('nope'));
        const btn = /** @type {HTMLElement} */ (document.getElementById('detail-close-btn'));
        btn.click();
        await flush();
        const label = /** @type {HTMLElement} */ (btn.querySelector(':scope > span'));
        expect(label.getAttribute('data-i18n')).toBe('closeConn');
        expect(label.textContent).toBe('Close Connection');
    });

    it('a translated busy label shows while closing and gives the idle key back when the close fails', async () => {
        const i18n = /** @type {any} */ (await import('../i18n.js'));
        const prev = { closing: i18n.translations.en.closing, closeConn: i18n.translations.en.closeConn };
        i18n.translations.en.closing = 'Closing…';
        i18n.translations.en.closeConn = 'Close Connection';
        try {
            mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
            initConnectionsPage();
            await flush();
            openFirstRow();
            /** @type {(reason?: any) => void} */
            let failClose = () => {};
            vi.mocked(closeConnection).mockImplementationOnce(() => new Promise((_, reject) => { failClose = reject; }));
            const btn = /** @type {HTMLElement} */ (document.getElementById('detail-close-btn'));
            btn.click();
            await flush();
            const label = /** @type {HTMLElement} */ (btn.querySelector(':scope > span'));
            expect(label.getAttribute('data-i18n')).toBe('closing');
            expect(label.textContent).toBe('Closing…');
            failClose(new Error('nope'));
            await flush();
            expect(label.getAttribute('data-i18n')).toBe('closeConn');
            expect(label.textContent).toBe('Close Connection');
        } finally {
            // Put back what was there (the real strings), not nothing.
            for (const [k, v] of Object.entries(prev)) {
                if (v === undefined) delete i18n.translations.en[k];
                else i18n.translations.en[k] = v;
            }
        }
    });

    it('a revisit does not claim there are no active connections before its first answer', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [] });
        initConnectionsPage();
        await flush();
        expect(list().querySelector('#connections-empty')).not.toBeNull();
        destroyConnectionsPage();

        mockedGetConnections.mockReturnValue(new Promise(() => {}));
        initConnectionsPage();
        await flush();
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed')).click();
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-active')).click();
        expect(list().querySelector('#connections-empty')).toBeNull();
    });

    it('a revisit hides the last visit\'s empty state before its first answer, without a tab change', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [] });
        initConnectionsPage();
        await flush();
        expect(list().querySelector('#connections-empty:not(.hidden)')).not.toBeNull();
        destroyConnectionsPage();

        mockedGetConnections.mockReturnValue(new Promise(() => {}));
        initConnectionsPage();
        await flush();
        expect(list().querySelector('#connections-empty:not(.hidden)')).toBeNull();
    });

    it('a row closed on a revisit before its first answer leaves the list, without an empty state', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        destroyConnectionsPage();

        mockedGetConnections.mockReturnValue(new Promise(() => {}));
        initConnectionsPage();
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example']);
        /** @type {HTMLElement} */ (rows()[0].querySelector('[data-close-conn]')).click();
        await flush();
        expect(rows()).toHaveLength(0);
        expect(list().querySelector('#connections-empty:not(.hidden)')).toBeNull();
    });

    it('Close All stays busy when the user leaves its tab and comes back while it runs', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const finishClose = await holdClose(closeAllConnections, 'close-all-conns-btn');
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed')).click();
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-active')).click();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('close-all-conns-btn'));
        expect(btn.disabled).toBe(true);
        expect(btn.getAttribute('aria-busy')).toBe('true');
        finishClose(undefined);
        await flush();
        await flush();
        expect(btn.getAttribute('aria-busy')).toBeNull();
    });

    it('Clear All stays busy on the Closed tab while Close All still archives', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const finishClose = await holdClose(closeAllConnections, 'close-all-conns-btn');
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed')).click();
        const btn = /** @type {HTMLButtonElement} */ (document.getElementById('close-all-conns-btn'));
        expect(btn.disabled).toBe(true);
        expect(btn.getAttribute('aria-busy')).toBe('true');
        finishClose(undefined);
        await flush();
        await flush();
        expect(btn.disabled).toBe(false);
        expect(btn.getAttribute('aria-busy')).toBeNull();
    });

    it('reserves the bulk-action width once a folded header unfolds', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        // jsdom lays nothing out: every label measures 0, as a folded one does.
        const text = /** @type {HTMLElement} */ (document.getElementById('action-btn-text'));
        expect(text.dataset.reservedFor?.startsWith('folded\u0000')).toBe(true);
        expect(text.style.minWidth).toBe('');

        const rect = vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect')
            .mockImplementation(function () { return /** @type {DOMRect} */ ({ width: 8 * (this.textContent || '').length }); });
        try {
            const header = /** @type {HTMLElement} */ (document.querySelector('[data-page="connections"] > header'));
            header.dispatchEvent(new CustomEvent('headerfit', { detail: { applied: 0 } }));
            expect(text.style.minWidth).not.toBe('');
            expect(text.dataset.reservedFor?.startsWith('folded\u0000')).toBe(false);
        } finally {
            rect.mockRestore();
        }
    });

    it('has proper aria-label and data-i18n-aria-label attributes on search input', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [] });
        initConnectionsPage();
        await flush();
        const input = /** @type {HTMLInputElement} */ (document.getElementById('connections-search-input'));
        expect(input.getAttribute('aria-label')).toBe('Search connections…');
        expect(input.getAttribute('data-i18n-aria-label')).toBe('searchConnections');
        const actionIcon = document.getElementById('action-btn-icon');
        expect(actionIcon?.getAttribute('aria-hidden')).toBe('true');
    });

    it('says a search found nothing and clears it from the box or the empty state', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        const input = /** @type {HTMLInputElement} */ (document.getElementById('connections-search-input'));
        const clear = /** @type {HTMLElement} */ (document.getElementById('connections-search-clear'));
        expect(clear.classList.contains('hidden')).toBe(true);

        input.value = 'zzzz';
        input.dispatchEvent(new Event('input'));
        expect(rows()).toHaveLength(0);
        expect(list().querySelector('.conn-search-empty')).not.toBeNull();
        expect(list().querySelector('#connections-empty')).toBeNull();
        expect(clear.classList.contains('hidden')).toBe(false);
        const closeBtn = /** @type {HTMLButtonElement} */ (document.getElementById('close-all-conns-btn'));
        expect(closeBtn.disabled).toBe(true);

        clear.click();
        expect(input.value).toBe('');
        expect(rows()).toHaveLength(2);
        expect(clear.classList.contains('hidden')).toBe(true);
        expect(closeBtn.disabled).toBe(false);

        input.value = 'zzzz';
        input.dispatchEvent(new Event('input'));
        /** @type {HTMLElement} */ (list().querySelector('.conn-search-empty button')).click();
        expect(rows()).toHaveLength(2);
    });

    it('does not match a query spanning two fields', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const input = /** @type {HTMLInputElement} */ (document.getElementById('connections-search-input'));
        // 'a.example 1.1' spans the host/destinationIP boundary: no single
        // field contains it, so the connection must not match.
        input.value = 'a.example 1.1';
        input.dispatchEvent(new Event('input'));
        expect(rows()).toHaveLength(0);
        // Sanity: a query inside one field still matches.
        input.value = 'a.example';
        input.dispatchEvent(new Event('input'));
        expect(rows()).toHaveLength(1);
    });

    it('exposes every sort control as a toggle before the first sort pass', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [] });
        initConnectionsPage();
        await flush();
        const controls = [...document.querySelectorAll('#conn-table-header .sortable')];
        expect(controls).toHaveLength(7);
        for (const el of controls) expect(el.getAttribute('aria-pressed')).not.toBeNull();
    });

    it('opens the detail panel through the delegated click listener', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        // Re-render a few times: the click must still open the panel exactly once.
        await refresh();
        await refresh();

        // Count how many times a detail panel is inserted: a leaked per-row
        // or per-refresh listener would open (and insert) it more than once.
        const mo = new MutationObserver(() => {});
        mo.observe(document.body, { childList: true, subtree: true });

        const cell = /** @type {HTMLElement} */ (rows()[0].querySelector('span'));
        cell.click();
        const opened = mo.takeRecords()
            .flatMap((r) => Array.from(r.addedNodes))
            .filter((n) => n instanceof Element && n.id === 'conn-detail-panel')
            .length;
        mo.disconnect();
        expect(opened).toBe(1);
        const panel = document.getElementById('conn-detail-panel');
        expect(panel).not.toBeNull();
        expect(panel?.querySelector('h3')?.textContent).toBe('a.example');
        expect(document.querySelectorAll('#conn-detail-panel')).toHaveLength(1);
    });

    it('opens the detail panel from the keyboard through the delegated listener', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        await refresh();
        const row = rows()[0];
        expect(row.getAttribute('role')).toBe('button');
        expect(row.tabIndex).toBe(0);
        const ev = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true });
        row.dispatchEvent(ev);
        expect(ev.defaultPrevented).toBe(true);
        expect(document.querySelectorAll('#conn-detail-panel')).toHaveLength(1);
    });

    it('moves focus into the detail dialog and returns it to the row on Escape', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = openFirstRow();
        const panel = document.getElementById('conn-detail-panel');
        expect(panel?.getAttribute('role')).toBe('dialog');
        expect(panel?.getAttribute('aria-modal')).toBe('true');
        expect(document.getElementById(panel?.getAttribute('aria-labelledby') || '')?.textContent).toBe('a.example');
        expect(document.activeElement?.id).toBe('detail-dismiss-btn');
        document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        expect(document.activeElement).toBe(row);
    });

    it('pulls Tab back into the detail dialog when focus slipped outside it', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = openFirstRow();
        /** @type {HTMLElement} */ (document.activeElement).blur();
        const ev = new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true });
        document.body.dispatchEvent(ev);
        expect(ev.defaultPrevented).toBe(true);
        expect(document.getElementById('conn-detail-bg')?.contains(document.activeElement)).toBe(true);
        document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        expect(document.activeElement).toBe(row);
    });

    it('returns focus to a clicked row even when the click did not focus it', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = rows()[0];
        const tab = /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed'));
        tab.focus();
        /** @type {HTMLElement} */ (row.querySelector('span')).click();
        document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        expect(document.activeElement).toBe(row);
    });

    it('moves focus to the selected tab when the opening row is gone on close', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = openFirstRow();
        row.remove();
        document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        expect(document.activeElement?.id).toBe('conn-tab-active');
    });

    it('moves focus to the selected tab after closing the connection from its dialog', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        openFirstRow();
        mockedGetConnections.mockResolvedValue({ connections: [] });
        /** @type {HTMLElement} */ (document.getElementById('detail-close-btn')).click();
        await flush();
        await flush();
        expect(document.activeElement?.id).toBe('conn-tab-active');
    });

    it('keeps keyboard focus on a row that the refresh re-creates', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        rows()[1].focus();
        // Host change → new signature → the row element is rebuilt.
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'c.example', 0)] });
        await refresh();
        const active = /** @type {HTMLElement | null} */ (document.activeElement);
        expect(active?.classList.contains('conn-row')).toBe(true);
        expect(active?.dataset.connId).toBe('2');
    });

    it('moves focus to the selected tab when the focused row was the last one', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        rows()[0].focus();
        mockedGetConnections.mockResolvedValue({ connections: [] });
        await refresh();
        expect(document.activeElement).toBe(document.querySelector('.conn-tab[aria-selected="true"]'));
    });

    it('closes the detail dialog and lets go of the keyboard when the page is left', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        openFirstRow();
        destroyConnectionsPage();
        vi.advanceTimersByTime(200);
        expect(document.getElementById('conn-detail-bg')?.classList.contains('hidden')).toBe(true);
        // Tab on the next page is no longer pulled back into the dialog.
        const ev = new KeyboardEvent('keydown', { key: 'Tab', bubbles: true, cancelable: true });
        document.body.dispatchEvent(ev);
        expect(ev.defaultPrevented).toBe(false);
    });

    it('closes the detail dialog on a backdrop click after a click inside the panel', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        /** @type {HTMLElement} */ (rows()[0].querySelector('span')).click();
        const bg = /** @type {HTMLElement} */ (document.getElementById('conn-detail-bg'));
        /** @type {HTMLElement} */ (document.getElementById('conn-detail-panel')).click();
        vi.advanceTimersByTime(200);
        expect(bg.classList.contains('hidden')).toBe(false);
        bg.click();
        vi.advanceTimersByTime(200);
        expect(bg.classList.contains('hidden')).toBe(true);
    });

    it('stops the closing detail overlay from taking clicks during its fade', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = openFirstRow();
        const bg = /** @type {HTMLElement} */ (document.getElementById('conn-detail-bg'));
        expect(bg.style.pointerEvents).toBe('');
        document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        expect(bg.style.pointerEvents).toBe('none');
        row.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
        expect(bg.style.pointerEvents).toBe('');
    });

    it('keeps a dialog reopened during the close animation visible', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = openFirstRow();
        document.activeElement?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
        row.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
        vi.advanceTimersByTime(200);
        expect(document.getElementById('conn-detail-bg')?.classList.contains('hidden')).toBe(false);
    });

    it('patches idle dimming in place when traffic starts', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 100)] });
        initConnectionsPage();
        await flush();
        const [row] = rows();
        expect(row.classList.contains('conn-row--idle')).toBe(true);

        vi.setSystemTime(Date.now() + 2000);
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 5000)] });
        await refresh();
        expect(rows()[0]).toBe(row);
        expect(row.classList.contains('conn-row--idle')).toBe(false);
        expect(row.querySelector('.conn-rate--down')?.textContent).toBeTruthy();
    });

    it('keeps sorted order and moves rows when the order changes', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example', 'b.example']);
        const byHost = new Map(rows().map((r) => [hostOf(r), r]));

        // Sort by host (text column: first click = A→Z, second = Z→A).
        const hostHeader = /** @type {HTMLElement} */ (document.querySelector('#conn-table-header [data-sort="host"]'));
        hostHeader.click();
        expect(rows().map(hostOf)).toEqual(['a.example', 'b.example']);
        hostHeader.click(); // descending
        expect(rows().map(hostOf)).toEqual(['b.example', 'a.example']);
        for (const r of rows()) expect(r).toBe(byHost.get(hostOf(r)));
    });

    it('old request returns after new page init', async () => {
        /** @type {(value: any) => void} */
        let resolveOld = () => {};
        mockedGetConnections.mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }));
        initConnectionsPage();
        await flush();
        expect(mockedGetConnections).toHaveBeenCalledTimes(1);

        // Leave the page while the first request is still in flight, then come back.
        destroyConnectionsPage();
        mockedGetConnections.mockResolvedValue({ connections: [conn('2', 'new.example', 0)] });
        initConnectionsPage();
        await flush();
        // The stale request does not hold back the new page's first fetch.
        expect(mockedGetConnections).toHaveBeenCalledTimes(2);
        expect(rows().map(hostOf)).toEqual(['new.example']);

        // The old response arrives late: it is dropped, not rendered or archived.
        resolveOld({ connections: [conn('1', 'old.example', 0)] });
        await flush();
        expect(rows().map(hostOf)).toEqual(['new.example']);
        const closedTab = /** @type {HTMLElement|null} */ (document.getElementById('conn-tab-closed'));
        expect(closedTab).not.toBeNull();
        closedTab?.click();
        await flush();
        expect(rows().map(hostOf)).not.toContain('old.example');
        expect(rows().map(hostOf)).not.toContain('new.example');
    });

    it('the row close button closes that connection and moves it to Closed, also when the refresh fails', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        mockedGetConnections.mockRejectedValue(new Error('core unreachable'));
        // Only this row's click counts, not an earlier test's close.
        vi.mocked(closeConnection).mockClear();
        const btn = /** @type {HTMLElement} */ (rows()[0].querySelector('[data-close-conn]'));
        btn.click();
        await flush();
        await flush();
        expect(closeConnection).toHaveBeenCalledWith('1');
        expect(rows().map(hostOf)).toEqual(['b.example']);
        expect(document.getElementById('conn-tab-closed-count')?.textContent).toBe(' · 1');
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed')).click();
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example']);
    });

    it('a refresh answered without a connection list keeps the rows instead of closing them all', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example']);
        mockedGetConnections.mockResolvedValue({});
        await vi.advanceTimersByTimeAsync(3000);
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example']);
        // Totals without the list are no answer either.
        mockedGetConnections.mockResolvedValue({ downloadTotal: 10, uploadTotal: 0 });
        await vi.advanceTimersByTimeAsync(3000);
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example']);
        // The core's empty list (Go's nil slice) still empties it.
        mockedGetConnections.mockResolvedValue({ downloadTotal: 0, uploadTotal: 0, connections: null });
        await vi.advanceTimersByTimeAsync(3000);
        await flush();
        expect(rows()).toHaveLength(0);
    });

    it('the row close button keeps focus while its close runs and is not sent twice', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        vi.mocked(closeConnection).mockClear();
        /** @type {(v?: any) => void} */
        let finish = () => {};
        vi.mocked(closeConnection).mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const btn = /** @type {HTMLButtonElement} */ (rows()[0].querySelector('[data-close-conn]'));
        btn.focus();
        btn.click();
        btn.click();
        // Not `disabled`, which would drop focus to <body> while the close runs.
        expect(btn.disabled).toBe(false);
        expect(btn.getAttribute('aria-disabled')).toBe('true');
        expect(document.activeElement).toBe(btn);
        expect(closeConnection).toHaveBeenCalledTimes(1);
        finish();
        await flush();
        await flush();
        expect(rows().map(hostOf)).toEqual(['b.example']);
        expect(document.activeElement).not.toBe(document.body);
    });

    it('a connection closed from its detail dialog goes to Closed, also when the refresh fails', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = openFirstRow();
        mockedGetConnections.mockRejectedValue(new Error('core unreachable'));
        /** @type {HTMLElement} */ (document.getElementById('detail-close-btn')).click();
        await flush();
        await flush();
        expect(rows().map(hostOf)).toEqual(['b.example']);
        // The count drops with the row although the refresh failed.
        expect(document.getElementById('stat-total')?.textContent).toContain('1');
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed')).click();
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example']);
        // The Closed tab counts it although the refresh failed.
        expect(document.getElementById('conn-tab-closed-count')?.textContent).toBe(' · 1');
        // The failed refresh says so in place of the summary.
        expect(document.getElementById('conn-load-error')?.textContent).toBe('Failed to load connections');
        expect(document.getElementById('conn-load-error')?.hidden).toBe(false);
        expect(document.getElementById('conn-summary')?.hidden).toBe(true);
        // The next fetch that works brings the summary back with its count.
        mockedGetConnections.mockResolvedValue({ connections: [conn('2', 'b.example', 0)] });
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-active')).click();
        await vi.advanceTimersByTimeAsync(2000);
        await flush();
        expect(document.getElementById('conn-summary')?.hidden).toBe(false);
        expect(document.getElementById('conn-load-error')?.hidden).toBe(true);
        expect(document.getElementById('stat-total')?.textContent).toContain('1');
    });

    it('a request in flight when the page is destroyed does not render', async () => {
        /** @type {(value: any) => void} */
        let resolveOld = () => {};
        mockedGetConnections.mockResolvedValueOnce({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example']);

        mockedGetConnections.mockImplementationOnce(() => new Promise((resolve) => { resolveOld = resolve; }));
        await vi.advanceTimersByTimeAsync(2000);
        destroyConnectionsPage();
        resolveOld({ connections: [conn('9', 'late.example', 0)] });
        await flush();
        expect(rows().map(hostOf)).toEqual(['a.example']);
    });
    it('a close that finishes after the page was left does not refresh it', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        openFirstRow();
        const finishClose = await holdClose(closeConnection, 'detail-close-btn');
        const fetchesBefore = mockedGetConnections.mock.calls.length;
        destroyConnectionsPage();
        mockedGetConnections.mockResolvedValue({ connections: [conn('9', 'late.example', 0)] });
        finishClose(undefined);
        await flush();
        await flush();
        expect(mockedGetConnections.mock.calls.length).toBe(fetchesBefore);
        expect(rows().map(hostOf)).not.toContain('late.example');
    });

    it('a Close All that finishes after the page was opened again keeps its new list', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const finishClose = await holdClose(closeAllConnections, 'close-all-conns-btn');
        destroyConnectionsPage();
        mockedGetConnections.mockResolvedValue({ connections: [conn('2', 'new.example', 0)] });
        initConnectionsPage();
        await flush();
        expect(rows().map(hostOf)).toEqual(['new.example']);
        finishClose(undefined);
        await flush();
        await flush();
        expect(rows().map(hostOf)).toEqual(['new.example']);
    });

    it.each([
        ['an empty list', []],
        ['null, the core\'s empty list', null],
    ])('a Close All also drops a connection a poll of the same visit listed while it ran (%s)', async (_label, emptied) => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const finishClose = await holdClose(closeAllConnections, 'close-all-conns-btn');
        // A poll during the DELETE lists a connection opened meanwhile.
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('3', 'meanwhile.example', 0)] });
        await vi.advanceTimersByTimeAsync(2000);
        await flush();
        // The core no longer lists it after the close; the refresh after
        // that cannot read the core.
        mockedGetConnections.mockRejectedValue(new Error('core unreachable'));
        mockedGetConnections.mockResolvedValueOnce({ connections: emptied });
        finishClose(undefined);
        await flush();
        await flush();
        await flush();
        expect(rows().map(hostOf)).not.toContain('meanwhile.example');
    });

    it('a connection opened during a Close All is archived as closed after it started', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const finishClose = await holdClose(closeAllConnections, 'close-all-conns-btn');
        await vi.advanceTimersByTimeAsync(1000);
        // Opened a second after the close began, listed by the next poll.
        const late = { ...conn('3', 'meanwhile.example', 0), start: new Date(Date.now()).toISOString() };
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), late] });
        await vi.advanceTimersByTimeAsync(2000);
        await flush();
        mockedGetConnections.mockResolvedValue({ connections: [] });
        finishClose(undefined);
        await flush();
        await flush();
        await flush();
        /** @type {HTMLElement} */ (document.getElementById('conn-tab-closed')).click();
        await flush();
        const row = rows().find((r) => hostOf(r) === 'meanwhile.example');
        expect(row).toBeTruthy();
        // Closed at the confirmation (two seconds after it started), not
        // at the time the close began (before it started: a duration of 0).
        expect(row?.textContent).toMatch(/2\s*s/);
    });

    it('a Close All keeps a connection opened while it ran that the core still lists', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const finishClose = await holdClose(closeAllConnections, 'close-all-conns-btn');
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('3', 'meanwhile.example', 0)] });
        await vi.advanceTimersByTimeAsync(2000);
        await flush();
        // The close missed it: the core still lists it afterwards.
        mockedGetConnections.mockRejectedValue(new Error('core unreachable'));
        mockedGetConnections.mockResolvedValueOnce({ connections: [conn('3', 'meanwhile.example', 0)] });
        finishClose(undefined);
        await flush();
        await flush();
        await flush();
        expect(rows().map(hostOf)).toContain('meanwhile.example');
    });

    it('a Close All that finishes after the page was opened again fetches that page anew', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const finishClose = await holdClose(closeAllConnections, 'close-all-conns-btn');
        destroyConnectionsPage();
        // The new page reads a connection the pending Close All then closes.
        mockedGetConnections.mockResolvedValue({ connections: [conn('2', 'new.example', 0), conn('3', 'doomed.example', 0)] });
        initConnectionsPage();
        await flush();
        expect(rows().map(hostOf)).toEqual(['new.example', 'doomed.example']);
        mockedGetConnections.mockResolvedValue({ connections: [conn('2', 'new.example', 0)] });
        finishClose(undefined);
        await flush();
        await flush();
        await flush();
        expect(rows().map(hostOf)).toEqual(['new.example']);
    });

    it('a close that finishes after the page was left drops its row from the kept list', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = openFirstRow();
        const finishClose = await holdClose(closeConnection, 'detail-close-btn');
        destroyConnectionsPage();
        finishClose(undefined);
        await flush();
        // Back on the page, the core cannot be read: the closed row stays gone.
        mockedGetConnections.mockRejectedValue(new Error('core unreachable'));
        initConnectionsPage();
        await flush();
        expect(rows().map(hostOf)).toEqual(['b.example']);
    });

    it('a close from a dialog that finishes late leaves a dialog opened since alone', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0), conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        const open = (/** @type {string} */ host) => {
            const row = rows().find((r) => hostOf(r) === host);
            row?.focus();
            row?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
        };
        open('a.example');
        const finishClose = await holdClose(closeConnection, 'detail-close-btn');
        destroyConnectionsPage();
        mockedGetConnections.mockResolvedValue({ connections: [conn('2', 'b.example', 0)] });
        initConnectionsPage();
        await flush();
        open('b.example');
        finishClose(undefined);
        await flush();
        vi.advanceTimersByTime(200);
        expect(document.getElementById('conn-detail-bg')?.classList.contains('hidden')).toBe(false);
    });

    it('a late close leaves a new dialog for the same connection open', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const open = () => {
            const row = rows()[0];
            row?.focus();
            row?.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true }));
        };
        open();
        const finishClose = await holdClose(closeConnection, 'detail-close-btn');
        // The page is left and opened again; the same connection gets a new dialog.
        destroyConnectionsPage();
        initConnectionsPage();
        await flush();
        open();
        finishClose(undefined);
        await flush();
        vi.advanceTimersByTime(200);
        expect(document.getElementById('conn-detail-bg')?.classList.contains('hidden')).toBe(false);
    });

    it('a close whose refresh outlives the page moves no focus on the new page', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        openFirstRow();
        /** @type {(value: any) => void} */
        let finishRefresh = () => {};
        mockedGetConnections.mockImplementationOnce(() => new Promise((resolve) => { finishRefresh = resolve; }));
        /** @type {HTMLElement} */ (document.getElementById('detail-close-btn')).click();
        await flush();
        destroyConnectionsPage();
        mockedGetConnections.mockResolvedValue({ connections: [] });
        initConnectionsPage();
        await flush();
        const outside = document.createElement('button');
        document.body.appendChild(outside);
        outside.focus();
        outside.remove(); // focus falls back to the body
        finishRefresh({ connections: [] });
        await flush();
        await flush();
        expect(document.activeElement?.id).not.toBe('conn-tab-active');
    });

    it('a close that lands after the page was left closes its dialog without moving focus', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        const row = openFirstRow();
        /** @type {(value?: any) => void} */
        let finishClose = () => {};
        const mockedClose = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (closeConnection));
        mockedClose.mockImplementationOnce(() => new Promise((resolve) => { finishClose = resolve; }));
        /** @type {HTMLElement} */ (document.getElementById('detail-close-btn')).click();
        await flush();
        // Left and opened again: the same connection has a fresh row on the new page.
        destroyConnectionsPage();
        initConnectionsPage();
        await flush();
        expect(rows().some((r) => r.dataset.connId === '1')).toBe(true);
        const outside = document.createElement('button');
        document.body.appendChild(outside);
        outside.focus();
        finishClose(undefined);
        await flush();
        await flush();
        expect(document.activeElement).toBe(outside);
        vi.advanceTimersByTime(200);
        expect(document.getElementById('conn-detail-bg')?.classList.contains('hidden')).toBe(true);
        outside.remove();
    });

    it('moves focus to the tab after a dialog close that lands during a poll', async () => {
        mockedGetConnections.mockResolvedValue({ connections: [conn('1', 'a.example', 0)] });
        initConnectionsPage();
        await flush();
        openFirstRow();
        // A poll is in flight when the close finishes.
        /** @type {(value: any) => void} */
        let finishPoll = () => {};
        mockedGetConnections.mockImplementationOnce(() => new Promise((resolve) => { finishPoll = resolve; }));
        await vi.advanceTimersByTimeAsync(2000);
        const fetchesBefore = mockedGetConnections.mock.calls.length;
        mockedGetConnections.mockResolvedValue({ connections: [] });
        /** @type {HTMLElement} */ (document.getElementById('detail-close-btn')).click();
        await flush();
        finishPoll({ connections: [] });
        await flush();
        await flush();
        // The poll may have read the core before the close: one fresh fetch follows it.
        expect(mockedGetConnections.mock.calls.length).toBe(fetchesBefore + 1);
        expect(rows()).toHaveLength(0);
        expect(document.activeElement?.id).toBe('conn-tab-active');
    });
});
