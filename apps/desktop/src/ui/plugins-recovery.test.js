import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

vi.mock('./prism.js', () => ({
    overrideList: vi.fn(), overrideCreate: vi.fn(), overrideUpdate: vi.fn(), overrideDelete: vi.fn(),
    overrideGetContent: vi.fn(), overrideSetContent: vi.fn(), overrideReorder: vi.fn(), overrideToggle: vi.fn(),
    overrideTest: vi.fn(), overrideRefreshRemote: vi.fn(), overrideApplyAll: vi.fn(), overrideExport: vi.fn(), overrideImport: vi.fn(),
}));
vi.mock('../utils/logger.js', () => ({ rulesLogger: { warn: vi.fn(), debug: vi.fn(), info: vi.fn(), error: vi.fn() } }));
vi.mock('./icons.js', () => ({ SVG_ICONS: {} }));
vi.mock('./proxies.js', () => ({ stopSmartAutoTest: vi.fn(), startSmartAutoTest: vi.fn(), refreshProxies: vi.fn() }));
vi.mock('../i18n.js', () => ({ t: (key) => key, currentLang: 'en' }));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn(), showModal: vi.fn(), showConfirmModal: vi.fn() }));
vi.mock('../utils/focus-trap.js', () => ({ createFocusTrap: vi.fn(() => ({ activate: vi.fn(), deactivate: vi.fn() })) }));
vi.mock('./link-dialog.js', () => ({ showLinkDialog: vi.fn() }));
vi.mock('./editor/prism-editor.js', () => ({ createEditor: vi.fn(), getEditorContent: vi.fn() }));
vi.mock('./events.js', () => ({ Bus: { on: vi.fn(), emit: vi.fn() }, Events: { I18N_APPLIED: 'i18n-applied' } }));
vi.mock('./tray.js', () => ({ getLatestLandedSeq: vi.fn(), noteExternalClipboardWrite: vi.fn(), nextClipboardSeq: vi.fn(), withClipboardTimeout: (promise) => promise }));

import { initPlugins } from './plugins.js';
import { overrideList, overrideToggle, overrideApplyAll, overrideReorder } from './prism.js';
import { showNotification } from './notifications.js';

const override = (id, enabled = true, pendingRemoval = false) => ({
    id, name: id, enabled, pendingRemoval, ext: 'prismYaml', type: 'local', global: true,
    profileIds: [], url: null, order: 0, createdAt: 0, updatedAt: null, lastSuccess: null,
});

describe('override recovery reads', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        overrideList.mockReset();
        overrideToggle.mockReset();
        overrideApplyAll.mockReset().mockResolvedValue([]);
        overrideReorder.mockReset().mockResolvedValue(undefined);
        document.body.innerHTML = '<button id="open-plugins-btn"></button><button id="plugin-disable-all-btn"></button><div id="plugin-panel"><div id="plugin-list"></div></div>';
        initPlugins();
    });
    afterEach(() => document.body.replaceChildren());

    it.each([false, true])('retains cards and returns focus only when Retry owns focus (%s)', async (focusedRetry) => {
        overrideList.mockResolvedValueOnce([override('first')]).mockRejectedValueOnce(new Error('Unreadable metadata'))
            .mockResolvedValueOnce([override('first', false, true)]);
        overrideToggle.mockRejectedValueOnce(new Error('OVERRIDE_REMOVAL_PENDING: Removal needs Apply All'));
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.querySelector('#plugin-list > [data-id]')).not.toBeNull());
        const card = document.querySelector('#plugin-list > [data-id]');
        card.querySelector('input[type="checkbox"]').click();
        await vi.waitFor(() => expect(document.getElementById('plugin-list-retry')).not.toBeNull());
        expect(document.querySelector('#plugin-list > [data-id]')).toBe(card);
        expect(document.getElementById('plugin-list').dataset.unverified).toBe('true');
        expect(document.getElementById('plugin-list').inert).toBe(true);
        expect(card.querySelector('input').indeterminate).toBe(true);
        const retry = document.getElementById('plugin-list-retry');
        const other = document.getElementById('open-plugins-btn');
        (focusedRetry ? retry : other).focus();
        retry.click();
        await vi.waitFor(() => expect(document.getElementById('plugin-list-retry')).toBeNull());
        expect(document.querySelector('#plugin-list > [data-id] input').checked).toBe(false);
        expect(document.getElementById('plugin-list').inert).toBe(false);
        expect(document.querySelector('#plugin-list > [data-id] input').indeterminate).toBe(false);
        expect(document.activeElement).toBe(focusedRetry ? document.querySelector('#plugin-list > [data-id]') : other);
        expect(showNotification).toHaveBeenCalledWith('Removal needs Apply All', 'warning');
    });

    it('marks the optimistic switch unknown if both the toggle and its recovery read fail', async () => {
        overrideList.mockResolvedValueOnce([override('first')]).mockRejectedValueOnce(new Error('Metadata unreadable'));
        overrideToggle.mockRejectedValueOnce(new Error('Save failed'));
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.querySelector('.override-toggle-input')).not.toBeNull());
        document.querySelector('.override-toggle-input').click();
        await vi.waitFor(() => expect(document.getElementById('plugin-list-retry')).not.toBeNull());
        expect(document.querySelector('.override-toggle-input').indeterminate).toBe(true);
        expect(document.getElementById('plugin-list').inert).toBe(true);
    });

    it('restores focus to the refreshed override switch after a successful toggle', async () => {
        overrideList.mockResolvedValueOnce([override('first')]).mockResolvedValueOnce([override('first', false)]);
        overrideToggle.mockResolvedValueOnce(undefined);
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.querySelector('.override-toggle-input')).not.toBeNull());
        const first = document.querySelector('.override-toggle-input');
        const list = document.getElementById('plugin-list');
        const appended = vi.spyOn(list, 'appendChild');
        const inserted = vi.spyOn(list, 'insertBefore');
        try {
            first.focus(); first.click();
            // The synchronous optimistic update must leave the attached card in place.
            expect(appended).not.toHaveBeenCalled();
            expect(inserted).not.toHaveBeenCalled();
        } finally { appended.mockRestore(); inserted.mockRestore(); }
        await vi.waitFor(() => expect(document.querySelector('.override-toggle-input')).not.toBe(first));
        expect(document.activeElement).toBe(document.querySelector('.override-toggle-input'));
        expect(document.activeElement.checked).toBe(false);
    });

    it('does not publish a read taken before a committed reorder', async () => {
        const original = [override('first'), override('second')];
        overrideList.mockResolvedValueOnce(original);
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.querySelectorAll('#plugin-list > [data-id]')).toHaveLength(2));
        let release;
        overrideList.mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }))
            .mockResolvedValueOnce([...original].reverse());
        document.getElementById('open-plugins-btn').click();
        document.querySelector('#plugin-list > [data-id="first"] .override-down-btn').click();
        await vi.waitFor(() => expect(overrideReorder).toHaveBeenCalledWith(['second', 'first']));
        release(original);
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect([...document.querySelectorAll('#plugin-list > [data-id]')].map((card) => card.dataset.id)).toEqual(['second', 'first']);
    });

    it('refreshes committed order before the next queued move and retires a read started during saving', async () => {
        let stored = [override('a'), override('b'), override('c')];
        overrideList.mockImplementation(async () => stored);
        let finishSave;
        overrideReorder.mockImplementationOnce((ids) => new Promise((resolve) => { finishSave = () => {
            stored = ids.map((id) => stored.find((item) => item.id === id)); resolve();
        }; })).mockImplementation(async (ids) => { stored = ids.map((id) => stored.find((item) => item.id === id)); });
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.querySelectorAll('#plugin-list > [data-id]')).toHaveLength(3));
        document.querySelector('[data-id="b"] .override-up-btn').click();
        let finishRead;
        try {
            await vi.waitFor(() => expect(finishSave).toBeTypeOf('function'));
            const stale = [...stored];
            overrideList.mockImplementationOnce(() => new Promise((resolve) => { finishRead = () => resolve(stale); }));
            document.getElementById('open-plugins-btn').click();
            await vi.waitFor(() => expect(finishRead).toBeTypeOf('function'));
            finishSave();
            await vi.waitFor(() => expect(overrideList).toHaveBeenCalledTimes(3));
            finishRead();
            await new Promise((resolve) => setTimeout(resolve, 0));
            expect([...document.querySelectorAll('#plugin-list > [data-id]')].map((card) => card.dataset.id)).toEqual(['b', 'a', 'c']);
            document.querySelector('[data-id="b"] .override-down-btn').click();
            await vi.waitFor(() => expect(overrideReorder).toHaveBeenLastCalledWith(['a', 'b', 'c']));
        } finally { finishSave?.(); finishRead?.(); }
    });

    it('shows pending removal on reopen and retries through Apply All', async () => {
        overrideList.mockResolvedValueOnce([override('pending', false, true), override('disabled', false)])
            .mockResolvedValueOnce([override('pending', false), override('disabled', false)]);
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.querySelector('[data-id="pending"]')).not.toBeNull());
        expect(document.querySelector('[data-id="pending"] [data-override-status]').classList.contains('hidden')).toBe(false);
        expect(document.querySelector('[data-id="disabled"] [data-override-status]').classList.contains('hidden')).toBe(true);
        document.querySelector('[data-id="pending"] [data-override-retry-removal]').click();
        await vi.waitFor(() => expect(overrideApplyAll).toHaveBeenCalledOnce());
        await vi.waitFor(() => expect(document.querySelector('[data-id="pending"] [data-override-status]').classList.contains('hidden')).toBe(true));
    });

    it('retries disabled pending removals and continues Disable All after a saved pending result', async () => {
        overrideList.mockResolvedValueOnce([override('pending', false, true), override('active')])
            .mockResolvedValueOnce([override('pending', false, true), override('active', false)]);
        overrideToggle.mockRejectedValueOnce(new Error('OVERRIDE_REMOVAL_PENDING: Removal needs Apply All')).mockResolvedValueOnce(undefined);
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.querySelectorAll('#plugin-list > [data-id]')).toHaveLength(2));
        document.getElementById('plugin-disable-all-btn').click();
        await vi.waitFor(() => expect(overrideList).toHaveBeenCalledTimes(2));
        expect(overrideToggle).toHaveBeenNthCalledWith(1, 'pending', false);
        expect(overrideToggle).toHaveBeenNthCalledWith(2, 'active', false);
        expect(overrideApplyAll).not.toHaveBeenCalled();
        await vi.waitFor(() => expect(showNotification).toHaveBeenCalledWith('Removal needs Apply All', 'warning'));
    });

    it('does not publish an older list after a newer recovery read failed', async () => {
        overrideList.mockResolvedValueOnce([override('current')]);
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.querySelector('#plugin-list > [data-id]')?.dataset.id).toBe('current'));
        let release;
        overrideList.mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }))
            .mockRejectedValueOnce(new Error('Current read failed'));
        document.getElementById('open-plugins-btn').click();
        document.getElementById('open-plugins-btn').click();
        await vi.waitFor(() => expect(document.getElementById('plugin-list-retry')).not.toBeNull());
        release([override('stale')]);
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(document.querySelector('#plugin-list > [data-id]').dataset.id).toBe('current');
        expect(document.getElementById('plugin-list').dataset.unverified).toBe('true');
    });
});
