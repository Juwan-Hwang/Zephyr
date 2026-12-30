import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { appStore } from '../state.js';
import { inactiveKernelEditor } from './inactive.js';
import { profileEvidence } from './profile-evidence.js';

const { analyze, submit } = vi.hoisted(() => ({ analyze: vi.fn(), submit: vi.fn() }));
vi.mock('../../kernel-client.js', () => ({ analyzeProfileKernels: analyze, editInactiveKernel: submit }));
vi.mock('../../i18n.js', () => ({ t: (key, args) => [key, ...Object.values(args ?? {})].join(' ') }));
vi.mock('../notifications.js', () => ({ showNotification: vi.fn() }));

const report = {
    sampled: 1700000000, recommendation: 'next', candidates: [
        { kind: 'here', status: 'blocked', detail: 'policy' },
        { kind: 'next', status: 'static', detail: { selections: 0, losses: 2, helpers: 0, download: 1024 } },
        { kind: 'other', status: 'unknown', detail: 'build' },
    ],
};
const config = name => ({ name, kernel: null, kernel_source: 'default', effective_kernel: { kind: 'here', flavor: 'stable' } });
const result = name => ({ ...config(name), kernel_evidence: report });
let notify, evidence;
const watched = new Set();
beforeEach(() => {
    vi.stubGlobal('IntersectionObserver', class {
        constructor(callback) { notify = callback; }
        observe(row) { watched.add(row); }
        unobserve(row) { watched.delete(row); }
        disconnect() { watched.clear(); }
    });
    evidence = profileEvidence();
});
afterEach(() => {
    evidence.reset();
    appStore.set('kernelInfo', null);
    document.body.replaceChildren();
    vi.unstubAllGlobals();
    vi.resetAllMocks();
});

function add(data, editor = null) {
    const item = document.createElement('div');
    document.body.append(item);
    evidence.add(item, data, editor);
    return item.firstElementChild;
}

it('analyzes only visible uncached rows, in serial batches of at most twelve', async () => {
    const rows = Array.from({ length: 100 }, (_, i) => add(config(`${i}.yaml`)));
    const cached = add({ ...result('cached.yaml'), kernel: 'here', kernel_source: 'override' });
    expect(cached.textContent).toContain('here · kernelProfile');
    expect(cached.querySelector('button')).toBeNull();
    expect(add({ ...config('bad.yaml'), metadata_unavailable: true })).toBeNull();
    expect(watched.size).toBe(100);
    expect(analyze).not.toHaveBeenCalled();
    const first = Promise.withResolvers();
    analyze.mockReturnValueOnce(first.promise).mockImplementation(async names => names.map(result));
    notify(rows.map((target, i) => ({ target, isIntersecting: i < 15 })));
    expect(analyze.mock.calls).toEqual([[Array.from({ length: 12 }, (_, i) => `${i}.yaml`)]]);
    notify([{ target: rows[13], isIntersecting: false }]);
    first.resolve([result('1.yaml'), result('0.yaml')]);
    await vi.waitFor(() => expect(rows[14].textContent).toContain('kernelCatalogRecommend next'));
    expect(analyze.mock.calls.slice(1)).toEqual([[['12.yaml', '14.yaml']]]);
    expect(rows[0].textContent).toContain('here · kernelInherited · kernelCatalogBlocked');
    expect(rows[1].textContent).toContain('kernelCatalogCost 0 2 0');
    expect(rows[1].textContent).toContain('kernelCatalogBuild');
    expect(rows[2].textContent).toContain('kernelCatalogUnchecked');
    expect(rows[13].textContent).toContain('kernelCatalogUnchecked');
});

it('discards a late result after redraw, changed selections and missing IPC results', async () => {
    const first = Promise.withResolvers();
    analyze.mockReturnValueOnce(first.promise).mockResolvedValueOnce([
        { ...result('a'), effective_kernel: { kind: 'next', flavor: 'stable' } },
        { ...result('b'), effective_kernel: { kind: 'here', flavor: 'other' } },
        { ...result('c'), kernel: 'here' },
    ]).mockResolvedValueOnce(undefined).mockResolvedValueOnce([result('e')]);
    const old = add(config('a'));
    notify([{ target: old, isIntersecting: true }]);
    evidence.reset();
    const fresh = ['a', 'b', 'c'].map(name => add(config(name)));
    notify(fresh.map(target => ({ target, isIntersecting: true })));
    expect(analyze).toHaveBeenCalledOnce();
    first.resolve([result('a')]);
    await vi.waitFor(() => expect(analyze).toHaveBeenCalledTimes(2));
    const empty = add(config('d'));
    notify([{ target: empty, isIntersecting: true }]);
    const last = add(config('e'));
    notify([{ target: last, isIntersecting: true }]);
    await vi.waitFor(() => expect(last.textContent).toContain('kernelCatalogRecommend'));
    for (const row of [old, ...fresh, empty]) expect(row.textContent).toContain('kernelCatalogUnchecked');
});

it('prefills a writable inactive preference without activating or saving until confirmed', async () => {
    const run = { session: 'local', instance: 3, apply: 1 };
    appStore.set('kernelInfo', {
        run, runtimeUnconfirmed: false, profileOverrideKnown: true,
        families: [{ kind: 'next', displayName: 'Next', independentDefault: true }],
    });
    const refresh = vi.fn();
    const editor = inactiveKernelEditor('home.yaml', null, refresh);
    const row = add(result('home.yaml'), editor);
    document.body.append(editor);
    const activate = vi.fn();
    row.parentElement.onclick = activate;
    expect(editor.querySelector('select').value).toBe('');
    row.querySelector('button').click();
    expect(editor.open).toBe(true);
    expect(editor.querySelector('select').value).toBe('next');
    expect(activate).not.toHaveBeenCalled();
    expect(submit).not.toHaveBeenCalled();
    editor.querySelector('button').click();
    await vi.waitFor(() => expect(refresh).toHaveBeenCalledOnce());
    expect(submit.mock.calls).toEqual([['home.yaml', null, 'next', run]]);
});
