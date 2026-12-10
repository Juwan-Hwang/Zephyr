// @vitest-environment happy-dom
import { describe, it, expect, vi, afterEach } from 'vitest';

/** @type {string[]} */
let coreLines = [];
/** @type {any[]} */
let extEvents = [];
/** @type {((entry: any) => void) | null} */
let extSubscriber = null;
vi.mock('../api.js', () => ({ readCoreLog: vi.fn(async (/** @type {number} */ offset) => (offset > 0 ? { lines: [], next_offset: offset } : { lines: coreLines, next_offset: coreLines.length ? 100 : 0 })) }));
vi.mock('../modules/backend-events.js', () => ({
    getExtLogEvents: () => extEvents,
    subscribeToEvents: (/** @type {(entry: any) => void} */ cb) => { extSubscriber = cb; return () => {}; },
    unsubscribeFromEvents: () => {},
}));

describe('logs page', () => {
    it('does not create page resources after application cleanup', async () => {
        vi.resetModules();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { readCoreLog } = await import('../api.js');
        const { runCleanup, _resetCleanupStateForTests } = await import('../utils/cleanup-registry.js');
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        try {
            await runCleanup();
            vi.mocked(readCoreLog).mockClear();
            await initLogsPage();
            await initLogsPage();
            expect(document.querySelector('[data-page="logs"]').children).toHaveLength(0);
            expect(readCoreLog).not.toHaveBeenCalled();
        } finally { destroyLogsPage(); _resetCleanupStateForTests(); }
    });
    it.each(['leave', 'shutdown'])('does not restart polling after a pending entry ends (%s)', async (reason) => {
        vi.resetModules();
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { readCoreLog } = await import('../api.js');
        let finish;
        vi.mocked(readCoreLog).mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        const { runCleanup, _resetCleanupStateForTests } = await import('../utils/cleanup-registry.js');
        const starting = initLogsPage();
        try {
            await vi.advanceTimersByTimeAsync(0);
            expect(finish).toBeTypeOf('function');
            if (reason === 'shutdown') await runCleanup();
            else destroyLogsPage();
            finish({ lines: [], next_offset: 0 });
            await starting;
            vi.mocked(readCoreLog).mockClear();
            await vi.advanceTimersByTimeAsync(5000);
            expect(readCoreLog).not.toHaveBeenCalled();
        } finally {
            finish?.({ lines: [], next_offset: 0 });
            try { await starting; }
            finally { destroyLogsPage(); _resetCleanupStateForTests(); vi.useRealTimers(); }
        }
    });

    // Fixtures are cleared even when a test fails part-way.
    afterEach(() => {
        coreLines = [];
        extEvents = [];
    });

    it('keeps tab, level and search when the page is left and re-entered', async () => {
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        await initLogsPage();

        /** @type {HTMLElement} */ (document.querySelector('#log-panel-core .log-level-seg[data-level="warn"]')).click();
        const search = /** @type {HTMLInputElement} */ (document.getElementById('log-search'));
        search.value = 'dns';
        search.dispatchEvent(new Event('input'));
        await new Promise((r) => setTimeout(r, 200));
        /** @type {HTMLElement} */ (document.querySelector('#log-panel-ext .log-level-seg[data-level="error"]')).click();
        /** @type {HTMLElement} */ (document.getElementById('log-tab-ext')).click();

        destroyLogsPage();
        document.querySelector('[data-page="logs"]')?.replaceChildren();
        await initLogsPage();

        expect(document.querySelector('#log-panel-core .log-level-seg.active')?.getAttribute('data-level')).toBe('warn');
        expect(/** @type {HTMLInputElement} */ (document.getElementById('log-search')).value).toBe('dns');
        expect(document.querySelector('#log-panel-ext .log-level-seg.active')?.getAttribute('data-level')).toBe('error');
        expect(document.querySelector('#log-panel-ext .log-level-seg[data-level="error"]')?.getAttribute('aria-pressed')).toBe('true');
        expect(document.getElementById('log-tab-ext')?.getAttribute('aria-selected')).toBe('true');
        expect(document.getElementById('log-panel-core')?.classList.contains('hidden')).toBe(true);
        destroyLogsPage();
    });

    it('core and app logs share one filter bar (same level steps, same search)', async () => {
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        await initLogsPage();
        const bar = (/** @type {string} */ panel) => document.querySelector(`${panel} .log-filter-bar`);
        const core = bar('#log-panel-core');
        const ext = bar('#log-panel-ext');
        expect(core).not.toBeNull();
        expect(ext).not.toBeNull();
        const steps = (/** @type {Element|null} */ el) => [...(el?.querySelectorAll('.seg-tab') || [])].map((b) => b.getAttribute('data-level') + ':' + b.getAttribute('data-i18n'));
        expect(steps(ext)).toEqual(steps(core));
        expect(steps(core)).toEqual(['all:logLevelAll', 'info:logLevelInfoUp', 'warn:logLevelWarnUp', 'error:logLevelErrorOnly']);
        expect(document.querySelectorAll('.log-level-btn').length).toBe(0);
        // Each panel's search label points at its own input (ids differ by panel).
        for (const el of [core, ext]) {
            const input = el?.querySelector('input[type="search"]');
            expect(input?.id).toBeTruthy();
            expect(el?.querySelector('label.search-field')?.getAttribute('for')).toBe(input?.id);
        }
        const shape = (/** @type {Element|null} */ el) => el?.outerHTML.replace(/(id|for)="[^"]*"/g, '').replace(/ (active|hidden)/g, '').replace(/aria-pressed="\w+"/g, '').replace(/>[^<]*\d[^<]*</g, '><');
        expect(shape(ext)).toBe(shape(core));
        destroyLogsPage();
    });

    it('a live app event the filter hides turns "no events yet" into "no match"', async () => {
        vi.resetModules();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        await initLogsPage();
        /** @type {HTMLElement} */ (document.getElementById('log-tab-ext')).click();
        /** @type {HTMLElement} */ (document.querySelector('#log-panel-ext .log-level-seg[data-level="error"]')).click();
        const title = () => document.querySelector('#log-ext-empty .empty-state-title')?.getAttribute('data-i18n');
        expect(title()).toBe('ruleLibraryLogEmpty');
        const entry = { source: 'backend', type: 'info', message: 'm', timestamp: 'Wed 2026-10-21 8:00 AM CST (UTC+08:00)' };
        extEvents.push(entry);
        extSubscriber?.(entry);
        expect(title()).toBe('ruleLibraryLogNoMatch');
        destroyLogsPage();
    });

    it('both panels filter by level on their own, the error step including fatal', async () => {
        vi.resetModules();
        coreLines = ['level=info msg=a', 'level=warning msg=b', 'level=error msg=c', 'level=fatal msg=d'];
        const ts = '2026-10-21T00:00:00Z';
        extEvents = ['info', 'warn', 'error', 'fatal'].map((type, i) => ({ source: 'backend', type, message: `m${i}`, timestamp: ts }));
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        await initLogsPage();
        const count = (/** @type {string} */ id) => document.getElementById(id)?.textContent?.trim();
        await vi.waitFor(() => expect(count('log-line-count')).toMatch(/^4\b/));
        const pick = (/** @type {string} */ panel, /** @type {string} */ level) =>
            /** @type {HTMLElement} */ (document.querySelector(`${panel} .log-level-seg[data-level="${level}"]`)).click();

        expect(count('log-line-count')).toMatch(/^4\b/);
        pick('#log-panel-core', 'error');
        expect(count('log-line-count')).toMatch(/\b2 \/ 4\b/);
        // The app panel keeps its own level.
        /** @type {HTMLElement} */ (document.getElementById('log-tab-ext')).click();
        expect(count('log-ext-line-count')).toMatch(/^4\b/);
        pick('#log-panel-ext', 'error');
        expect(count('log-ext-line-count')).toMatch(/\b2 \/ 4\b/);
        // The error step keeps fatal (m3), not just a count of two.
        expect(document.getElementById('log-ext-list')?.textContent).toContain('m3');
        expect(document.getElementById('log-ext-list')?.textContent).not.toContain('m1');
        pick('#log-panel-ext', 'warn');
        expect(count('log-ext-line-count')).toMatch(/\b3 \/ 4\b/);
        expect(count('log-line-count')).toMatch(/\b2 \/ 4\b/);
        destroyLogsPage();
    });

    it('surfaces real core log read errors and clears them on recovery while ignoring not-started errors', async () => {
        vi.resetModules();
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { readCoreLog } = await import('../api.js');
        const mockRead = vi.mocked(readCoreLog);
        mockRead.mockRejectedValueOnce(new Error('No log file available (core not started)'));
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        try {
            await initLogsPage();
            const banner = document.getElementById('log-core-error');
            expect(banner?.classList.contains('hidden')).toBe(true);

            // Real I/O error must be surfaced instead of leaving a silent empty view.
            mockRead.mockRejectedValueOnce(new Error('Failed to open log file: NotFound'));
            await vi.advanceTimersByTimeAsync(1000);
            expect(banner?.classList.contains('hidden')).toBe(false);
            expect(document.getElementById('log-core-error-detail')?.textContent).toContain('Failed to open log file');

            // Subsequent successful read clears the error banner automatically.
            mockRead.mockResolvedValueOnce({ lines: ['level=info msg=recovered'], next_offset: 25, file_size: 25, has_more: false, rotated: false });
            await vi.advanceTimersByTimeAsync(1000);
            expect(banner?.classList.contains('hidden')).toBe(true);
            expect(document.getElementById('log-line-count')?.textContent?.trim()).toMatch(/^1\b/);
        } finally {
            destroyLogsPage();
            vi.useRealTimers();
        }
    });

    it('advances offset past lines returned with rotated=true so next poll does not duplicate them', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { readCoreLog } = await import('../api.js');
        const mockRead = vi.mocked(readCoreLog);
        mockRead.mockResolvedValueOnce({
            lines: ['level=info msg=before-rotation'],
            next_offset: 100,
            file_size: 100,
            has_more: false,
            rotated: false,
        });
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        try {
            await initLogsPage();
            mockRead.mockClear();

            // Backend detects rotation and returns the first chunk of the new file (offset 0..18).
            mockRead.mockResolvedValueOnce({
                lines: ['level=info msg=new'],
                next_offset: 18,
                file_size: 18,
                has_more: false,
                rotated: true,
            });
            await vi.advanceTimersByTimeAsync(1000);
            expect(document.getElementById('log-line-count')?.textContent?.trim()).toMatch(/^1\b/);

            // Next poll must request offset=18 (not 0) so the initial rotated lines are not duplicated.
            mockRead.mockResolvedValueOnce({
                lines: [],
                next_offset: 18,
                file_size: 18,
                has_more: false,
                rotated: false,
            });
            await vi.advanceTimersByTimeAsync(1000);
            expect(mockRead).toHaveBeenLastCalledWith(18, expect.any(Number));
            expect(document.getElementById('log-line-count')?.textContent?.trim()).toMatch(/^1\b/);
        } finally {
            destroyLogsPage();
            vi.useRealTimers();
        }
    });

    it('keeps offset but drops lines when Clear is clicked during an in-flight read', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { readCoreLog } = await import('../api.js');
        const mockRead = vi.mocked(readCoreLog);
        mockRead.mockResolvedValueOnce({
            lines: ['level=info msg=initial'],
            next_offset: 50,
            file_size: 50,
            has_more: false,
            rotated: false,
        });
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        try {
            await initLogsPage();
            mockRead.mockClear();

            /** @type {(value: any) => void} */
            let resolvePending = () => {};
            mockRead.mockReturnValueOnce(
                new Promise((resolve) => {
                    resolvePending = resolve;
                })
            );

            // Start a poll at offset 50, then click Clear before it resolves.
            await vi.advanceTimersByTimeAsync(1000);
            expect(mockRead).toHaveBeenCalledWith(50, expect.any(Number));
            const clearBtn = document.getElementById('log-clear-btn');
            expect(clearBtn).not.toBeNull();
            clearBtn?.click();

            // Pending read resolves with bytes 50..120: lines must stay cleared, offset advances to 120.
            resolvePending({
                lines: ['level=info msg=in-flight'],
                next_offset: 120,
                file_size: 120,
                has_more: false,
                rotated: false,
            });
            await Promise.resolve();
            await Promise.resolve();
            expect(document.getElementById('log-line-count')?.textContent?.trim()).toMatch(/^0\b/);

            // Next poll must request offset=120 so cleared lines do not reappear.
            mockRead.mockResolvedValueOnce({
                lines: [],
                next_offset: 120,
                file_size: 120,
                has_more: false,
                rotated: false,
            });
            await vi.advanceTimersByTimeAsync(1000);
            expect(mockRead).toHaveBeenLastCalledWith(120, expect.any(Number));
            expect(document.getElementById('log-line-count')?.textContent?.trim()).toMatch(/^0\b/);
        } finally {
            destroyLogsPage();
            vi.useRealTimers();
        }
    });

    it('ignores late read rejections after logs are paused', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { readCoreLog } = await import('../api.js');
        const mockRead = vi.mocked(readCoreLog);
        mockRead.mockResolvedValueOnce({
            lines: [],
            next_offset: 0,
            file_size: 0,
            has_more: false,
            rotated: false,
        });
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        try {
            await initLogsPage();
            /** @type {(reason?: any) => void} */
            let rejectPending = () => {};
            mockRead.mockReturnValueOnce(
                new Promise((_resolve, reject) => {
                    rejectPending = reject;
                })
            );

            await vi.advanceTimersByTimeAsync(1000);
            const pauseBtn = document.getElementById('log-pause-btn');
            expect(pauseBtn).not.toBeNull();
            pauseBtn?.click();

            rejectPending(new Error('Failed to open log file: transient'));
            await Promise.resolve();
            await Promise.resolve();
            expect(document.getElementById('log-core-error')?.classList.contains('hidden')).toBe(true);
        } finally {
            destroyLogsPage();
            vi.useRealTimers();
        }
    });

    it('resets unread jump badge when an empty rotated log replaces buffered lines while scrolled away', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { readCoreLog } = await import('../api.js');
        const mockRead = vi.mocked(readCoreLog);
        mockRead.mockResolvedValueOnce({
            lines: ['level=info msg=initial'],
            next_offset: 30,
            file_size: 30,
            has_more: false,
            rotated: false,
        });
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        try {
            await initLogsPage();
            mockRead.mockClear();

            // Simulate user scrolling away from the bottom to pause auto-scroll.
            const contentEl = document.getElementById('log-content');
            expect(contentEl).not.toBeNull();
            if (contentEl) {
                Object.defineProperty(contentEl, 'scrollHeight', { value: 1000, configurable: true });
                Object.defineProperty(contentEl, 'clientHeight', { value: 200, configurable: true });
                contentEl.scrollTop = 0;
                contentEl.dispatchEvent(new Event('scroll'));
            }

            // New lines arrive while scrolled away: jump badge shows unread count.
            mockRead.mockResolvedValueOnce({
                lines: ['level=info msg=away-1', 'level=info msg=away-2'],
                next_offset: 80,
                file_size: 80,
                has_more: false,
                rotated: false,
            });
            await vi.advanceTimersByTimeAsync(1000);
            const jumpNew = document.getElementById('log-jump-new');
            expect(jumpNew?.classList.contains('hidden')).toBe(false);
            expect(jumpNew?.textContent).toContain('2');

            // Log rotates to an empty file: unread badge must be cleared instead of staying at 2.
            mockRead.mockResolvedValueOnce({
                lines: [],
                next_offset: 0,
                file_size: 0,
                has_more: false,
                rotated: true,
            });
            await vi.advanceTimersByTimeAsync(1000);
            expect(jumpNew?.classList.contains('hidden')).toBe(true);
            expect(jumpNew?.textContent).toBe('');
            expect(document.getElementById('log-line-count')?.textContent?.trim()).toMatch(/^0\b/);
        } finally {
            destroyLogsPage();
            vi.useRealTimers();
        }
    });

    it('advances offset across Pause + Clear so Resume does not re-fetch cleared in-flight lines', async () => {
        vi.useFakeTimers();
        document.body.innerHTML = '<div data-page="logs"></div>';
        const { readCoreLog } = await import('../api.js');
        const mockRead = vi.mocked(readCoreLog);
        mockRead.mockResolvedValueOnce({
            lines: ['level=info msg=initial'],
            next_offset: 40,
            file_size: 40,
            has_more: false,
            rotated: false,
        });
        const { initLogsPage, destroyLogsPage } = await import('./logs.js');
        try {
            await initLogsPage();
            mockRead.mockClear();

            /** @type {(value: any) => void} */
            let resolvePending = () => {};
            mockRead.mockReturnValueOnce(
                new Promise((resolve) => {
                    resolvePending = resolve;
                })
            );

            // Start a poll at offset 40, then click Pause followed by Clear while it is in flight.
            await vi.advanceTimersByTimeAsync(1000);
            expect(mockRead).toHaveBeenCalledWith(40, expect.any(Number));
            const pauseBtn = document.getElementById('log-pause-btn');
            const clearBtn = document.getElementById('log-clear-btn');
            expect(pauseBtn).not.toBeNull();
            expect(clearBtn).not.toBeNull();
            pauseBtn?.click();
            clearBtn?.click();

            // Pending read finishes while paused: lines stay dropped, offset advances to 110.
            resolvePending({
                lines: ['level=info msg=cleared-while-paused'],
                next_offset: 110,
                file_size: 110,
                has_more: false,
                rotated: false,
            });
            await Promise.resolve();
            await Promise.resolve();
            expect(document.getElementById('log-line-count')?.textContent?.trim()).toMatch(/^0\b/);

            // Resume triggers fetchLogs: it must request offset=110 (not 40).
            mockRead.mockResolvedValueOnce({
                lines: [],
                next_offset: 110,
                file_size: 110,
                has_more: false,
                rotated: false,
            });
            pauseBtn?.click();
            await Promise.resolve();
            await Promise.resolve();
            expect(mockRead).toHaveBeenLastCalledWith(110, expect.any(Number));
            expect(document.getElementById('log-line-count')?.textContent?.trim()).toMatch(/^0\b/);
        } finally {
            destroyLogsPage();
            vi.useRealTimers();
        }
    });
});
