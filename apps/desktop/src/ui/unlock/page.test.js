import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

/** Runs the mocked runner hands out, by leaf. */
const runs = new Map();
let busy = false;
/** @type {string | null} */
let active = null;
/** @type {string[]} */
let queued = [];

vi.mock('./runner.js', async () => ({
    onUnlockChange: vi.fn(),
    unlockRunOf: (/** @type {string} */ leaf) => runs.get(leaf),
    startUnlockCheck: vi.fn(),
    cancelUnlockCheck: vi.fn(),
    retryService: vi.fn(),
    isUnlockBusy: () => busy,
    activeUnlockLeaf: () => active,
    queuedUnlockLeaves: () => queued,
    revalidateUnlockNodes: vi.fn(async () => {}),
    // The real counting, so these tests follow it.
    progressOf: (/** @type {typeof import('./runner.js')} */ (await vi.importActual('./runner.js'))).progressOf,
}));
vi.mock('../navigation.js', () => ({ navigateTo: vi.fn() }));
vi.mock('../tray.js', () => ({ copyToClipboard: vi.fn() }));
vi.mock('../notifications.js', () => ({ showNotification: vi.fn() }));

/** @param {string} id @param {string} verdict */
const result = (id, verdict) => ({
    id, name: id, category: 'ai', surface: 'web', verdict, basis: 'service_response',
    region: 'JP', reason: null, note: null, evidence: [{ request: `GET ${id}`, observed: '200' }], elapsed_ms: 1,
});

const IDS = ['chatgpt', 'claude', 'netflix', 'tiktok'];

/** A run in progress: the first `done` checks answered, the next one running, the rest waiting. @param {number} done */
function runningRun(done) {
    const items = new Map(IDS.map((id, i) => [id, i < done
        ? { id, state: 'done', result: result(id, i === 2 ? 'restricted' : 'available') }
        : { id, state: i === done ? 'running' : 'queued' }]));
    return { state: 'running', items };
}

/** Frames requested by the page, run on demand. @type {FrameRequestCallback[]} */
let frames = [];
function flushFrames() {
    const now = frames;
    frames = [];
    now.forEach((cb) => cb(0));
}

/** The page's clock (what it reads to tell a finished entry animation). */
let clock = 0;

/** @returns {HTMLElement} */
const pageRoot = () => /** @type {HTMLElement} */ (document.querySelector('[data-page="unlock"]'));

/**
 * The page, opened and shown, and the runner's change notification it
 * listens to (what the runner calls on every result and progress step).
 * @param {Parameters<typeof import('./page.js').openUnlockPage>[0]} opts
 */
async function open(opts) {
    const runner = await import('./runner.js');
    const page = await import('./page.js');
    page.openUnlockPage(opts);
    // navigateTo is mocked: show the page as it would.
    pageRoot().classList.remove('hidden');
    flushFrames();
    const changed = /** @type {() => void} */ (vi.mocked(runner.onUnlockChange).mock.calls.at(-1)?.[0]);
    /** The runner reports a change; the page repaints on the next frame. */
    const tick = () => { changed(); flushFrames(); };
    return { page, tick };
}

/**
 * What each test's page left on `document` and the clock. Every test loads a
 * fresh copy of the page module, and a mounted copy keeps its document
 * listeners (Esc stops a check) and its revalidation timer: they are taken
 * down after each test, so an old copy cannot act in a later one.
 * @type {Array<() => void>}
 */
let teardown = [];

beforeEach(() => {
    vi.resetModules();
    teardown = [];
    const add = document.addEventListener.bind(document);
    vi.spyOn(document, 'addEventListener').mockImplementation((type, listener, options) => {
        add(type, listener, options);
        teardown.push(() => document.removeEventListener(type, listener, options));
    });
    const every = globalThis.setInterval;
    vi.stubGlobal('setInterval', (/** @type {Parameters<typeof setInterval>} */ ...args) => {
        const id = every(...args);
        teardown.push(() => clearInterval(id));
        return id;
    });
    runs.clear();
    busy = false;
    active = null;
    queued = [];
    frames = [];
    clock = 0;
    vi.spyOn(performance, 'now').mockImplementation(() => clock);
    vi.stubGlobal('requestAnimationFrame', (/** @type {FrameRequestCallback} */ cb) => { frames.push(cb); return frames.length; });
    vi.stubGlobal('cancelAnimationFrame', () => {});
    document.body.innerHTML = '<div data-page="unlock" class="hidden"></div>';
});

afterEach(() => {
    teardown.forEach((undo) => undo());
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
});

describe('Unlock page repaint during a check', () => {
    it('keeps the comparison\'s scroll containers, their positions and focus while results arrive', async () => {
        busy = true;
        active = 'A1';
        queued = ['A2'];
        runs.set('A1', runningRun(1));
        runs.set('A2', { state: 'queued', items: new Map(IDS.map((id) => [id, { id, state: 'queued' }])) });
        const { tick } = await open({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'compare', picked: ['A1', 'A2'] });
        const root = pageRoot();

        const body = /** @type {HTMLElement} */ (root.querySelector('.ul-body'));
        const wrap = /** @type {HTMLElement} */ (root.querySelector('.ul-matrix-wrap'));
        const table = root.querySelector('.ul-matrix');
        expect(body && wrap && table).toBeTruthy();
        body.scrollTop = 120;
        wrap.scrollTop = 80;
        wrap.scrollLeft = 30;
        const cell = (/** @type {string} */ id, /** @type {string} */ node) =>
            /** @type {HTMLElement} */ (root.querySelector(`tr[data-key="svc-${id}"] td[data-key="cell-${node}"] .ul-cell`));
        // The user is on the answered ChatGPT cell of A1.
        const focused = cell('chatgpt', 'A1');
        expect(focused.tagName).toBe('BUTTON');
        focused.focus();
        expect(cell('claude', 'A1').dataset.state).toBe('running');
        expect(root.querySelector('[data-focus-key="col-A1"] .ul-col-meta')?.textContent).toContain('1/4');
        const header = root.querySelector('th[data-key="col-A1"]');
        const headerBtn = root.querySelector('[data-focus-key="col-A1"]');
        expect(header && headerBtn).toBeTruthy();

        // Results come in, one repaint each.
        runs.set('A1', runningRun(2));
        tick();
        runs.set('A1', runningRun(3));
        tick();

        // The containers are the very same nodes, not rebuilt ones…
        expect(root.querySelector('.ul-body')).toBe(body);
        expect(root.querySelector('.ul-matrix-wrap')).toBe(wrap);
        expect(root.querySelector('.ul-matrix')).toBe(table);
        expect(body.isConnected && wrap.isConnected).toBe(true);
        // …so they are where the user left them…
        expect(body.scrollTop).toBe(120);
        expect(wrap.scrollTop).toBe(80);
        expect(wrap.scrollLeft).toBe(30);
        // …focus never left the control…
        expect(document.activeElement).toBe(focused);
        expect(cell('chatgpt', 'A1')).toBe(focused);
        // …and the cells and the column did change.
        const claude = cell('claude', 'A1');
        expect(claude.tagName).toBe('BUTTON');
        expect(claude.dataset.outcome).toBe('ok');
        expect(claude.querySelector('.ul-cell-r')?.textContent).toBe('JP');
        expect(cell('netflix', 'A1').dataset.outcome).toBe('denied');
        expect(cell('tiktok', 'A1').dataset.state).toBe('running');
        expect(root.querySelector('[data-focus-key="col-A1"] .ul-col-meta')?.textContent).toContain('3/4');
        // The column header and its button are patched, not replaced.
        expect(root.querySelector('th[data-key="col-A1"]')).toBe(header);
        expect(root.querySelector('[data-focus-key="col-A1"]')).toBe(headerBtn);
    });

    it('patches a run\'s end in place too, and the live region hears it', async () => {
        busy = true;
        active = 'A1';
        runs.set('A1', runningRun(3));
        const { tick } = await open({ leaf: 'A1', nodes: [{ name: 'A1' }], mode: 'compare', picked: ['A1'] });
        const root = pageRoot();
        const wrap = root.querySelector('.ul-matrix-wrap');
        const live = /** @type {HTMLElement} */ (document.querySelector('[data-unlock-live]'));
        expect(live.textContent).toBeTruthy();
        const running = live.textContent;
        const act = root.querySelector('[data-focus-key="act"]');
        expect(act?.getAttribute('data-act')).not.toBe('compare-run');

        busy = false;
        active = null;
        const done = runningRun(4);
        runs.set('A1', { ...done, state: 'done' });
        tick();
        expect(root.querySelector('.ul-matrix-wrap')).toBe(wrap);
        expect(live.textContent).not.toBe(running);
        expect(live.textContent).toContain('A1');
        // Stop is replaced by Run, not turned into it: a press that began on
        // Stop cannot finish as a click on Run.
        const run = root.querySelector('[data-focus-key="act"]');
        expect(run).not.toBe(act);
        expect(act?.isConnected).toBe(false);
        expect(act?.getAttribute('data-act')).toBe('stop');
        expect(run?.getAttribute('data-act')).toBe('compare-run');
    });

    it('keeps the single-node list and an open evidence list while the run goes on', async () => {
        busy = true;
        active = 'A1';
        runs.set('A1', runningRun(1));
        const { page, tick } = await open({ leaf: 'A1', nodes: [{ name: 'A1' }], mode: 'single' });
        const root = pageRoot();
        page._viewState().open.add('chatgpt');
        tick();
        const body = /** @type {HTMLElement} */ (root.querySelector('.ul-body'));
        const row = root.querySelector('.ul-row[data-id="chatgpt"]');
        const ev = /** @type {HTMLElement} */ (root.querySelector('#ul-d-chatgpt .ul-ev-list'));
        expect(ev).toBeTruthy();
        body.scrollTop = 64;
        ev.scrollTop = 9;
        ev.focus();

        runs.set('A1', runningRun(2));
        tick();
        expect(root.querySelector('.ul-body')).toBe(body);
        expect(root.querySelector('.ul-row[data-id="chatgpt"]')).toBe(row);
        expect(root.querySelector('#ul-d-chatgpt .ul-ev-list')).toBe(ev);
        expect(body.scrollTop).toBe(64);
        expect(ev.scrollTop).toBe(9);
        expect(document.activeElement).toBe(ev);
        expect(root.querySelector('.ul-row[data-id="claude"]')?.getAttribute('data-state')).toBe('done');
        expect(root.querySelector('.ul-progress-text')?.textContent).toContain('2');
    });

    it('lets a row that just landed finish its animation before marking it seen', async () => {
        busy = true;
        active = 'A1';
        runs.set('A1', runningRun(1));
        const { tick } = await open({ leaf: 'A1', nodes: [{ name: 'A1' }], mode: 'single' });
        const root = pageRoot();
        runs.set('A1', runningRun(2));
        tick();
        const row = root.querySelector('.ul-row[data-id="claude"]');
        expect(row?.getAttribute('data-state')).toBe('done');
        expect(row?.classList.contains('is-seen')).toBe(false);
        // Repaints while it lands leave the mark off, so the landing runs on.
        clock = 100;
        tick();
        expect(row?.classList.contains('is-seen')).toBe(false);
        clock = 500;
        tick();
        expect(root.querySelector('.ul-row[data-id="claude"]')).toBe(row);
        expect(row?.classList.contains('is-seen')).toBe(true);
    });

    it('lands another node\'s results afresh when switching nodes', async () => {
        runs.set('A1', { ...runningRun(4), state: 'done' });
        runs.set('A2', { ...runningRun(4), state: 'done' });
        const { page, tick } = await open({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }], mode: 'single' });
        const root = pageRoot();
        const row = root.querySelector('.ul-row[data-id="claude"]');
        // Within A1's landing, A2 is picked: its rows are new nodes, so their
        // landing starts over rather than running out A1's.
        clock = 100;
        page._viewState().leaf = 'A2';
        tick();
        const next = root.querySelector('.ul-row[data-id="claude"]');
        expect(next).not.toBe(row);
        expect(next?.classList.contains('is-seen')).toBe(false);
    });

    it('moves focus on when its control goes away', async () => {
        runs.set('A1', { ...runningRun(4), state: 'done' });
        const { tick } = await open({ leaf: 'A1', nodes: [{ name: 'A1' }], mode: 'single' });
        const root = pageRoot();
        const retry = /** @type {HTMLElement} */ (root.querySelector('[data-focus-key="retry-claude"]'));
        retry.focus();
        // Another node's check starts: Retry hides while the runner is busy,
        // and focus goes to its row.
        busy = true;
        active = 'A2';
        tick();
        expect(root.querySelector('[data-focus-key="retry-claude"]')).toBeNull();
        expect(document.activeElement).toBe(root.querySelector('[data-focus-key="row-claude"]'));
    });

    it('keeps focus on the same node when the open picker\'s list reorders', async () => {
        const { page, tick } = await open({ leaf: 'A1', nodes: [{ name: 'A1' }, { name: 'A2' }, { name: 'A3' }], mode: 'single' });
        const root = pageRoot();
        const view = page._viewState();
        view.pickerOpen = true;
        tick();
        /** @type {HTMLElement} */ (root.querySelector('[data-focus-key="opt-A3"]')).focus();
        // The list changes under the open picker: the option at A3's place now
        // stands for another node, and focus follows A3.
        view.nodes = [{ name: 'A3' }, { name: 'A1' }, { name: 'A2' }];
        tick();
        expect(/** @type {HTMLElement} */ (document.activeElement).dataset.focusKey).toBe('opt-A3');
    });

    it('leaves the DOM alone when nothing changed, and draws nothing while hidden', async () => {
        busy = true;
        active = 'A1';
        runs.set('A1', runningRun(1));
        const { tick } = await open({ leaf: 'A1', nodes: [{ name: 'A1' }], mode: 'compare', picked: ['A1'] });
        const root = pageRoot();
        const seen = /** @type {MutationRecord[]} */ ([]);
        const watch = new MutationObserver((list) => seen.push(...list));
        watch.observe(root, { subtree: true, childList: true, attributes: true, characterData: true });
        tick();
        await Promise.resolve();
        expect(seen).toHaveLength(0);

        root.classList.add('hidden');
        await Promise.resolve();
        seen.length = 0;
        runs.set('A1', runningRun(2));
        tick();
        await Promise.resolve();
        expect(seen).toHaveLength(0);
        expect(frames).toHaveLength(0);
        watch.disconnect();
    });
});
