import { describe, it, expect, vi, beforeEach } from 'vitest';

const GB = 1024 ** 3;
const settings = { last_config: 'a.yaml', config_order: ['a.yaml'], custom_args: [] };
/** What the backend holds now. */
/** @type {any[]} */
let configs = [];
/** What the profile list cache last read. */
/** @type {any[]} */
let staleConfigs = [];

/** The backend's answers: settings and the profile list it holds now. */
const answer = (/** @type {unknown} */ cmd) => {
    const command = String(cmd);
    if (command.includes('settings')) return { ...settings };
    return command.includes('list_configs') ? configs : null;
};
vi.mock('../../api.js', () => ({
    invoke: vi.fn(async (cmd) => answer(cmd)),
    abortLatencyTests: vi.fn(), clearProviderCache: vi.fn(), restartCore: vi.fn(),
}));
vi.mock('../lifecycle.js', () => ({
    withPageBusy: (fn) => fn(),
    persistActiveConfig: vi.fn(async () => null),
    restartedProfile: (r, requested) => (r && 'active_config' in r ? r.active_config ?? '' : requested),
    postRestartRecovery: vi.fn(), switchToConfig: vi.fn(),
}));
vi.mock('../tray.js', () => ({ updateTrayMenu: vi.fn().mockResolvedValue(undefined) }));
vi.mock('../cache.js', () => ({
    // A cache that never refreshes on its own: only a forced read sees a save.
    getConfigsCached: vi.fn(async () => staleConfigs),
    getSettingsCached: vi.fn(async () => ({ ...settings })),
    invalidateConfigCache: vi.fn(), invalidateConfigsCache: vi.fn(),
    invalidateCoreCaches: vi.fn(), invalidateProxiesCache: vi.fn(), invalidateSettingsCache: vi.fn(),
}));
import { invoke } from '../../api.js';
import { Bus, Events } from '../events.js';
import { appStore } from '../state.js';
import { initSubscriptionSettings, refreshSubscriptionAges, formatNextUpdate } from './subscriptions.js';

const profile = (/** @type {number} */ usedGb) => ({
    name: 'a.yaml',
    url_display: 'https://example.com/sub',
    sub_info: `upload=0; download=${usedGb * GB}; total=${100 * GB}; expire=0`,
});
const usage = (/** @type {HTMLElement} */ list) => list.querySelector('[role="progressbar"]')?.getAttribute('aria-valuenow');

const mount = () => {
    const page = document.createElement('section');
    page.dataset.page = 'settings';
    const list = document.createElement('div');
    page.append(list);
    document.body.append(page);
    const ctl = initSubscriptionSettings({ subAddBtn: null, updateAllSubBtn: null, configsList: list });
    return { page, list, ctl };
};
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
const listReads = () => vi.mocked(invoke).mock.calls.filter(([cmd]) => String(cmd).includes('list_configs')).length;

/**
 * Ask to delete b.yaml from its card's Delete button, then let a scheduled
 * update redraw the list under the open confirmation.
 */
const confirmDeleteThenUpdate = async () => {
    const other = (/** @type {number} */ usedGb) => ({ ...profile(usedGb), name: 'b.yaml' });
    configs = [profile(14), other(5)];
    staleConfigs = configs;
    const bg = document.createElement('div');
    bg.id = 'modal-bg';
    bg.className = 'hidden';
    bg.innerHTML = '<div id="modal-container"><h2 id="modal-title"></h2><div id="modal-content-area"></div>'
        + '<button id="modal-cancel">Cancel</button><button id="modal-confirm">OK</button></div>';
    const { list, ctl } = mount();
    document.body.append(bg);
    await ctl.renderConfigs(true);
    const deleteOf = () => list.querySelector('[data-config-name="b.yaml"] button[data-card-action="delete"]');
    const del = /** @type {HTMLButtonElement} */ (deleteOf());
    expect(del.disabled).toBe(false);
    del.focus();
    del.click();
    await vi.waitFor(() => expect(bg.classList.contains('hidden')).toBe(false));
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));

    configs = [profile(14), other(9)];
    Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'b.yaml' });
    await vi.waitFor(() => expect(deleteOf()).not.toBe(del));
    return { list, ctl };
};

describe('scheduled subscription update', () => {
    beforeEach(() => {
        document.body.replaceChildren();
        configs = [profile(14)];
        staleConfigs = configs;
        vi.mocked(invoke).mockClear();
    });

    it('only offers the last selected profile for independent edits while confirmed stopped', async () => {
        configs = staleConfigs = [{ ...profile(5), kernel: 'sing-box' }, { ...profile(7), name: 'b.yaml' }];
        const live = {
            run: { session: 'local', instance: 1, apply: 0 }, evidence: { level: 'applied' },
            default: { kind: 'mihomo', flavor: 'release' }, runtimeUnconfirmed: false, profileOverrideKnown: true,
            families: ['mihomo', 'sing-box'].map(kind => ({ kind, displayName: kind, independentDefault: true })),
        };
        const stopped = { ...live, run: null, evidence: { level: 'stopped' } };
        appStore.set('kernelInfo', live);
        const { list, ctl } = mount();
        const editor = (name = 'a.yaml') => list.querySelector(`[data-config-name="${name}"] select`);
        try {
            await ctl.renderConfigs(true);
            expect(editor()).toBeNull();
            appStore.set('kernelInfo', stopped);
            await vi.waitFor(() => expect(editor()?.value).toBe('sing-box'));
            expect(list.querySelector('[data-card-action="delete"]').disabled).toBe(true);
            appStore.set('kernelInfo', { ...stopped, runtimeUnconfirmed: true, evidence: { level: 'unconfirmed' } });
            await vi.waitFor(() => expect(editor()).toBeNull());
            expect(editor('b.yaml')).toBeNull();
            appStore.set('kernelInfo', live);
            await vi.waitFor(() => expect(editor('b.yaml')).not.toBeNull());
            const other = editor('b.yaml');
            appStore.set('kernelInfo', { ...live, run: { ...live.run } });
            await settle();
            expect(editor('b.yaml')).toBe(other);
            appStore.set('kernelInfo', stopped);
            await vi.waitFor(() => expect(editor()?.value).toBe('sing-box'));
            appStore.set('kernelInfo', live);
            await vi.waitFor(() => expect(editor()).toBeNull());
        } finally {
            ctl.destroy();
            appStore.set('kernelInfo', null);
        }
    });

    it.each([false, true])('refreshes inherited evidence after a same-run default change (hidden: %s)', async hidden => {
        const publish = (kind, flavor = 'release') => appStore.set('kernelInfo', {
            run: { session: 'local', instance: 1, apply: 0 }, kind: 'mihomo', default: { kind, flavor },
        });
        const profiles = kind => ['a.yaml', 'b.yaml', 'c.yaml'].map((name, index) => ({
            ...profile(5), name, kernel: index === 1 ? null : 'mihomo',
            kernel_source: index === 1 ? 'default' : 'override',
            effective_kernel: { kind: index === 1 ? kind : 'mihomo', flavor: 'release' },
        }));
        publish('mihomo');
        configs = staleConfigs = profiles('mihomo');
        const { list, page, ctl } = mount();
        const kinds = () => Array.from(list.querySelectorAll('[data-kernel-evidence] summary'),
            row => row.textContent.split(' · ')[0]);
        try {
            await settle();
            expect(kinds()).toEqual(['mihomo', 'mihomo', 'mihomo']);
            if (hidden) page.classList.add('hidden');
            const reads = listReads();
            configs = profiles('sing-box');
            publish('sing-box');
            expect(kinds()).toEqual([]);
            if (hidden) {
                await settle();
                expect(listReads()).toBe(reads);
                page.classList.remove('hidden');
            }
            await vi.waitFor(() => expect(kinds()).toEqual(['mihomo', 'sing-box', 'mihomo']));
            publish('sing-box');
            await settle();
            expect(listReads()).toBe(reads + 1);
            publish('sing-box', 'preview');
            await vi.waitFor(() => expect(listReads()).toBe(reads + 2));
        } finally {
            ctl.destroy();
            appStore.set('kernelInfo', null);
        }
    });

    it('follows the committed variant report and clears it after a single request', async () => {
        const { list, ctl } = mount();
        const report = () => list.querySelector('.sub-variants')?.textContent;
        const update = (/** @type {unknown} */ graft) => {
            configs = [{ ...profile(30), graft }];
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        };
        try {
            await ctl.renderConfigs(true);
            const counts = { variants: 17, added: 42, verifiedVersion: false };
            update({ ...counts, raw: 'sensitive' });
            await vi.waitFor(() => expect(report()).toContain('17'));
            expect(report()).toContain('42');
            expect(report()).not.toContain('sensitive');
            const warning = { variants: 0, added: 0, verifiedVersion: true };
            update({ ...warning, warning: 'download' });
            await vi.waitFor(() => expect(list.querySelector('.sub-variants.text-amber-500')).not.toBeNull());
            update(undefined);
            await vi.waitFor(() => expect(report()).toBeUndefined());
        } finally {
            ctl.destroy();
        }
    });

    it('redraws the card in view with the saved usage', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        expect(usage(list)).toBe('14');

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        ctl.destroy();
    });

    it('redraws a hidden list when its page is shown again', async () => {
        const { page, list, ctl } = mount();
        await ctl.renderConfigs(true);
        page.classList.add('hidden');
        const reads = listReads();

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await settle();
        expect(listReads()).toBe(reads);

        page.classList.remove('hidden');
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        ctl.destroy();
    });

    it('keeps a scheduled redraw that a config change on a hidden page cut short', async () => {
        const { page, list, ctl } = mount();
        await ctl.renderConfigs(true);
        /** @type {() => void} */
        let release = () => {};
        const held = new Promise((resolve) => { release = () => resolve(undefined); });
        vi.mocked(invoke).mockImplementationOnce(async () => { await held; return { ...settings }; });

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        // The page is left and a profile switch lands while that redraw reads.
        page.classList.add('hidden');
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        release();
        await settle();
        expect(usage(list)).toBe('14');

        page.classList.remove('hidden');
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        ctl.destroy();
    });

    it('waits for a card drag to end before redrawing', async () => {
        configs = [profile(14), { ...profile(5), name: 'b.yaml' }];
        staleConfigs = configs;
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const card = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"]'));
        const handle = /** @type {HTMLElement} */ (card.querySelector('.sub-drag-handle'));
        handle.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 1, bubbles: true, button: 0, clientY: 10 }));

        configs = [profile(30), { ...profile(5), name: 'b.yaml' }];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await settle();
        // The held card is still the one in the list.
        expect(list.querySelector('[data-config-name="a.yaml"]')).toBe(card);

        document.dispatchEvent(new PointerEvent('pointerup', { pointerId: 1, bubbles: true, button: 0, clientY: 10 }));
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        expect(list.querySelectorAll('[data-config-name="a.yaml"]')).toHaveLength(1);
        ctl.destroy();
    });

    it.each([
        ['the window loses focus', () => window.dispatchEvent(new Event('blur'))],
        ['the button was released outside the window', () => document.dispatchEvent(new PointerEvent('pointermove', { pointerId: 1, bubbles: true, buttons: 0, clientY: 40 }))],
        ['the system takes the pointer back', () => document.dispatchEvent(new PointerEvent('pointercancel', { bubbles: true, pointerId: 1 }))],
        ['the press left the window before it moved', () => document.dispatchEvent(new PointerEvent('pointerout', { bubbles: true, pointerId: 1, relatedTarget: null }))],
    ])('ends a drag and runs the waiting redraw when %s', async (_why, interrupt) => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const handle = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"] .sub-drag-handle'));
        handle.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 1, bubbles: true, cancelable: true, button: 0, clientY: 10 }));
        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await settle();
        expect(usage(list)).toBe('14');

        interrupt();
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        // A new drag can start.
        const next = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"] .sub-drag-handle'));
        const down = new PointerEvent('pointerdown', { pointerId: 1, bubbles: true, cancelable: true, button: 0, clientY: 10 });
        next.dispatchEvent(down);
        expect(down.defaultPrevented).toBe(true);
        document.dispatchEvent(new PointerEvent('pointerup', { pointerId: 1, bubbles: true, button: 0, clientY: 10 }));
        ctl.destroy();
    });

    it('captures a moving drag pointer, so a release outside the window still drops it', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        /** @type {number[]} */
        const captured = [];
        /** @type {any} */ (list).setPointerCapture = (/** @type {number} */ id) => { captured.push(id); };
        /** @type {any} */ (list).hasPointerCapture = (/** @type {number} */ id) => captured.includes(id);
        /** @type {any} */ (list).releasePointerCapture = (/** @type {number} */ id) => { captured.splice(captured.indexOf(id), 1); };
        const handle = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"] .sub-drag-handle'));
        handle.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 7, bubbles: true, cancelable: true, button: 0, clientY: 10 }));
        // A press alone captures nothing: a click stays on the handle it pressed.
        expect(captured).toEqual([]);
        document.dispatchEvent(new PointerEvent('pointermove', { pointerId: 7, bubbles: true, buttons: 1, clientY: 40 }));
        expect(captured).toEqual([7]);
        window.dispatchEvent(new Event('blur'));
        expect(captured).toEqual([]);
        ctl.destroy();
    });

    it('keeps a touch drag when the list takes capture from the handle', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        /** @type {number[]} */
        const captured = [];
        /** @type {any} */ (list).setPointerCapture = (/** @type {number} */ id) => { captured.push(id); };
        /** @type {any} */ (list).hasPointerCapture = (/** @type {number} */ id) => captured.includes(id);
        /** @type {any} */ (list).releasePointerCapture = (/** @type {number} */ id) => { captured.splice(captured.indexOf(id), 1); };
        const card = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"]'));
        const handle = /** @type {HTMLElement} */ (card.querySelector('.sub-drag-handle'));
        handle.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 7, bubbles: true, cancelable: true, button: 0, clientY: 10, pointerType: 'touch' }));
        document.dispatchEvent(new PointerEvent('pointermove', { pointerId: 7, bubbles: true, buttons: 1, clientY: 40, pointerType: 'touch' }));
        expect(card.style.opacity).toBe('0');
        // The handle's implicit touch capture moves to the list: the drag goes on.
        handle.dispatchEvent(new PointerEvent('lostpointercapture', { pointerId: 7, bubbles: true, pointerType: 'touch' }));
        expect(card.style.opacity).toBe('0');
        expect(captured).toEqual([7]);
        // The list itself losing it does cancel.
        list.dispatchEvent(new PointerEvent('lostpointercapture', { pointerId: 7, bubbles: true, pointerType: 'touch' }));
        expect(card.style.opacity).toBe('');
        ctl.destroy();
    });

    it('keeps the newest next-update time in Edit when two reads after updates answer out of order', async () => {
        const interval = 3 * 86400;
        const nowSec = Math.floor(Date.now() / 1000);
        const at = (/** @type {number} */ lastUpdated) => [{ ...profile(14), auto_update_interval: interval, last_updated: lastUpdated }];
        configs = at(nowSec - 4 * 86400);
        staleConfigs = configs;
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        /** @type {HTMLButtonElement} */ (list.querySelector('[data-config-name="a.yaml"] button[data-card-action="edit"]')).click();
        await vi.waitFor(() => expect(document.getElementById('edit-subscription-modal')).not.toBeNull());
        const line = () => document.getElementById('edit-next-update')?.textContent;
        expect(line()).toBe(formatNextUpdate(nowSec - 4 * 86400, interval));
        /** @type {Array<{ value: any[], resolve: (v: any) => void }>} */
        const pending = [];
        let value = configs;
        vi.mocked(invoke).mockImplementation(async (cmd) => {
            if (!String(cmd).includes('list_configs')) return answer(cmd);
            const answerNow = value;
            return new Promise((resolve) => { pending.push({ value: answerNow, resolve }); });
        });
        try {
            // An update, then another: the second read's list is the newer one.
            value = at(nowSec - 2 * 86400);
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
            value = at(nowSec);
            Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
            await settle();
            // The newer answer lands first, the older one last.
            for (const read of [...pending].reverse()) { read.resolve(read.value); await settle(); }
            expect(line()).toBe(formatNextUpdate(nowSec, interval));
        } finally {
            vi.mocked(invoke).mockImplementation(async (cmd) => answer(cmd));
            for (const read of pending) read.resolve(read.value);
            /** @type {HTMLElement | null} */ (document.getElementById('edit-modal-cancel'))?.click();
            ctl.destroy();
        }
    });

    it('returns focus to the redrawn Edit button when Edit closes', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const edit = /** @type {HTMLButtonElement} */ (list.querySelector('[data-config-name="a.yaml"] button[data-card-action="edit"]'));
        edit.focus();
        edit.click();
        await vi.waitFor(() => expect(document.getElementById('edit-subscription-modal')).not.toBeNull());
        // The focus trap arms on the next frame and moves focus into Edit.
        await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        expect(document.getElementById('edit-subscription-modal')?.contains(document.activeElement)).toBe(true);

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        const redrawn = list.querySelector('[data-config-name="a.yaml"] button[data-card-action="edit"]');
        expect(redrawn).not.toBe(edit);

        /** @type {HTMLElement} */ (document.getElementById('edit-modal-cancel')).click();
        expect(document.activeElement).toBe(redrawn);
        ctl.destroy();
    });

    it('returns focus to the renamed card\'s Edit button after a rename', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const edit = /** @type {HTMLButtonElement} */ (list.querySelector('[data-config-name="a.yaml"] button[data-card-action="edit"]'));
        edit.focus();
        edit.click();
        await vi.waitFor(() => expect(document.getElementById('edit-subscription-modal')).not.toBeNull());
        await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));

        const original = vi.mocked(invoke).getMockImplementation();
        vi.mocked(invoke).mockImplementation(async (cmd, args) => {
            if (String(cmd).includes('rename')) {
                configs = [{ ...profile(14), name: 'c.yaml' }];
                staleConfigs = configs;
                return 'c.yaml';
            }
            return original?.(cmd, args);
        });
        try {
            const nameInput = /** @type {HTMLInputElement} */ (document.getElementById('edit-name'));
            nameInput.value = 'c';
            /** @type {HTMLElement} */ (document.getElementById('edit-modal-save')).click();
            await vi.waitFor(() => {
                const redrawn = list.querySelector('[data-config-name="c.yaml"] button[data-card-action="edit"]');
                expect(redrawn).not.toBeNull();
                expect(document.activeElement).toBe(redrawn);
            }, { timeout: 1500 });
        } finally {
            vi.mocked(invoke).mockImplementation(/** @type {any} */ (original));
            ctl.destroy();
        }
    });

    it('returns focus to the redrawn Delete button when Delete is cancelled', async () => {
        const { list, ctl } = await confirmDeleteThenUpdate();
        const redrawn = list.querySelector('[data-config-name="b.yaml"] button[data-card-action="delete"]');

        /** @type {HTMLElement} */ (document.getElementById('modal-cancel')).click();
        await vi.waitFor(() => expect(document.activeElement).toBe(redrawn), { timeout: 1500 });
        expect(invoke).not.toHaveBeenCalledWith(expect.stringContaining('delete'), expect.anything());
        ctl.destroy();
    });

    it('returns focus to the redrawn Delete button when a confirmed delete fails', async () => {
        const { list, ctl } = await confirmDeleteThenUpdate();

        const original = vi.mocked(invoke).getMockImplementation();
        vi.mocked(invoke).mockImplementation(async (cmd, args) => {
            if (String(cmd).includes('delete')) throw new Error('file in use');
            return original?.(cmd, args);
        });
        try {
            /** @type {HTMLElement} */ (document.getElementById('modal-confirm')).click();
            await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith(expect.stringContaining('delete'), expect.anything()));
            await vi.waitFor(() => {
                const redrawn = list.querySelector('[data-config-name="b.yaml"] button[data-card-action="delete"]');
                expect(redrawn).not.toBeNull();
                expect(document.activeElement).toBe(redrawn);
            }, { timeout: 1500 });
        } finally {
            vi.mocked(invoke).mockImplementation(/** @type {any} */ (original));
            ctl.destroy();
        }
    });

    it('leaves focus in a newer confirmation opened while a failed delete ran', async () => {
        const named = (/** @type {string} */ name, /** @type {number} */ usedGb) => ({ ...profile(usedGb), name });
        configs = [profile(14), named('b.yaml', 5), named('c.yaml', 3)];
        staleConfigs = configs;
        const bg = document.createElement('div');
        bg.id = 'modal-bg';
        bg.className = 'hidden';
        bg.innerHTML = '<div id="modal-container"><h2 id="modal-title"></h2><div id="modal-content-area"></div>'
            + '<button id="modal-cancel">Cancel</button><button id="modal-confirm">OK</button></div>';
        const { list, ctl } = mount();
        document.body.append(bg);
        await ctl.renderConfigs(true);
        const deleteOf = (/** @type {string} */ name) => /** @type {HTMLButtonElement} */ (
            list.querySelector(`[data-config-name="${name}"] button[data-card-action="delete"]`));

        const original = vi.mocked(invoke).getMockImplementation();
        /** @type {(err: Error) => void} */
        let failDelete = () => {};
        vi.mocked(invoke).mockImplementation(async (cmd, args) => {
            if (String(cmd).includes('delete')) return new Promise((_resolve, reject) => { failDelete = reject; });
            return original?.(cmd, args);
        });
        try {
            deleteOf('b.yaml').focus();
            deleteOf('b.yaml').click();
            await vi.waitFor(() => expect(bg.classList.contains('hidden')).toBe(false));
            /** @type {HTMLElement} */ (document.getElementById('modal-confirm')).click();
            await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith(expect.stringContaining('delete'), expect.anything()), { timeout: 1500 });

            // Another card's Delete opens the shared dialog again meanwhile.
            deleteOf('c.yaml').focus();
            deleteOf('c.yaml').click();
            await vi.waitFor(() => {
                expect(bg.classList.contains('hidden')).toBe(false);
                expect(bg.contains(document.activeElement)).toBe(true);
            }, { timeout: 1500 });

            failDelete(new Error('file in use'));
            await settle();
            await new Promise((resolve) => setTimeout(resolve, 50));
            expect(bg.contains(document.activeElement)).toBe(true);
            /** @type {HTMLElement} */ (document.getElementById('modal-cancel')).click();
            await new Promise((resolve) => setTimeout(resolve, 400));
        } finally {
            vi.mocked(invoke).mockImplementation(/** @type {any} */ (original));
            ctl.destroy();
            bg.remove();
        }
    });

    it('keeps keyboard focus on the same control through a redraw', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const button = /** @type {HTMLButtonElement} */ (list.querySelector('[data-config-name="a.yaml"] button'));
        const index = [...(list.querySelector('[data-config-name="a.yaml"]')?.querySelectorAll('button') ?? [])].indexOf(button);
        button.focus();

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        const redrawn = list.querySelector('[data-config-name="a.yaml"]')?.querySelectorAll('button')[index];
        expect(redrawn).not.toBe(button);
        expect(document.activeElement).toBe(redrawn);
        ctl.destroy();
    });

    it('keeps focus on the same action when the card gains or loses its Update button', async () => {
        configs = [profile(14), { ...profile(5), name: 'b.yaml' }];
        staleConfigs = configs;
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const del = /** @type {HTMLButtonElement} */ (list.querySelector('[data-config-name="b.yaml"] [data-card-action="delete"]'));
        del.focus();

        // The link was removed: Update goes, and Delete moves up a place.
        configs = [profile(30), { ...profile(5), name: 'b.yaml', url_display: '' }];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        const redrawn = list.querySelector('[data-config-name="b.yaml"] [data-card-action="delete"]');
        expect(redrawn).not.toBe(del);
        expect(document.activeElement).toBe(redrawn);
        ctl.destroy();
    });

    it('keeps the placeholder of a subscription still being added', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const pending = document.createElement('div');
        pending.className = 'glass-card sub-card-pending';
        list.append(pending);

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await vi.waitFor(() => expect(usage(list)).toBe('30'));
        expect(pending.parentElement).toBe(list);
        expect(list.lastElementChild).toBe(pending);
        ctl.destroy();
    });

    it('does not start a second drag while one still holds a card', async () => {
        configs = [profile(14), { ...profile(5), name: 'b.yaml' }];
        staleConfigs = configs;
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const handle = (/** @type {string} */ name) => /** @type {HTMLElement} */ (list.querySelector(`[data-config-name="${name}"] .sub-drag-handle`));
        const first = new PointerEvent('pointerdown', { pointerId: 1, bubbles: true, cancelable: true, button: 0, clientY: 10 });
        handle('a.yaml').dispatchEvent(first);
        expect(first.defaultPrevented).toBe(true);
        const second = new PointerEvent('pointerdown', { pointerId: 2, bubbles: true, cancelable: true, button: 0, clientY: 60 });
        handle('b.yaml').dispatchEvent(second);
        expect(second.defaultPrevented).toBe(false);
        document.dispatchEvent(new PointerEvent('pointerup', { pointerId: 1, bubbles: true, button: 0, clientY: 10 }));
        ctl.destroy();
    });

    it('does not redraw when a drag held across teardown ends', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const handle = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"] .sub-drag-handle'));
        handle.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 1, bubbles: true, button: 0, clientY: 10 }));
        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await settle();
        ctl.destroy();
        const reads = listReads();

        document.dispatchEvent(new PointerEvent('pointerup', { pointerId: 1, bubbles: true, button: 0, clientY: 10 }));
        await settle();
        expect(listReads()).toBe(reads);
        expect(usage(list)).toBe('14');
    });

    it('puts back a card held mid-drag when torn down', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        const card = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"]'));
        const handle = /** @type {HTMLElement} */ (card.querySelector('.sub-drag-handle'));
        handle.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 1, bubbles: true, cancelable: true, button: 0, clientY: 10 }));
        document.dispatchEvent(new PointerEvent('pointermove', { pointerId: 1, bubbles: true, buttons: 1, clientY: 40 }));
        expect(card.style.opacity).toBe('0');
        expect(document.body.querySelectorAll('[data-config-name="a.yaml"]')).toHaveLength(2);
        const reads = listReads();

        ctl.destroy();
        expect(card.style.opacity).toBe('');
        expect(card.style.pointerEvents).toBe('');
        expect(document.body.querySelectorAll('[data-config-name="a.yaml"]')).toHaveLength(1);
        await settle();
        expect(listReads()).toBe(reads);
    });

    it('lands a just-dropped card at once when torn down, still saving its order', async () => {
        configs = [profile(14), { ...profile(5), name: 'b.yaml' }];
        staleConfigs = configs;
        const animate = Element.prototype.animate;
        /** @type {any[]} */
        const anims = [];
        // An animation that only ends when told to.
        Element.prototype.animate = /** @type {any} */ (function () {
            const anim = /** @type {any} */ ({
                cancel() { anim.oncancel?.(); },
                finish() { queueMicrotask(() => anim.onfinish?.()); },
            });
            anims.push(anim);
            return anim;
        });
        try {
            const { list, ctl } = mount();
            await ctl.renderConfigs(true);
            const cards = /** @type {HTMLElement[]} */ ([...list.querySelectorAll('[data-config-name]')]);
            cards.forEach((c, i) => { c.getBoundingClientRect = () => /** @type {any} */ ({ top: i * 100, height: 80, left: 0, width: 200, bottom: i * 100 + 80, right: 200 }); });
            list.getBoundingClientRect = () => /** @type {any} */ ({ top: 0, height: 200, left: 0, width: 200, bottom: 200, right: 200 });
            const card = cards[0];
            const handle = /** @type {HTMLElement} */ (card.querySelector('.sub-drag-handle'));
            handle.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 1, bubbles: true, cancelable: true, button: 0, clientY: 10 }));
            document.dispatchEvent(new PointerEvent('pointermove', { pointerId: 1, bubbles: true, buttons: 1, clientY: 170 }));
            document.dispatchEvent(new PointerEvent('pointerup', { pointerId: 1, bubbles: true, button: 0, clientY: 170 }));
            expect(anims).toHaveLength(1);
            expect(document.body.querySelectorAll('[data-config-name="a.yaml"]')).toHaveLength(2);

            ctl.destroy();
            // The floating copy is gone with the page.
            expect(document.body.querySelectorAll('[data-config-name="a.yaml"]')).toHaveLength(1);
            await vi.waitFor(() => expect(card.style.opacity).toBe(''));
            await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith(expect.stringContaining('save_settings'), expect.anything()));
        } finally {
            Element.prototype.animate = animate;
        }
    });

    it('drops a card without motion when the system asks for less', async () => {
        const matchMedia = window.matchMedia;
        const animate = Element.prototype.animate;
        window.matchMedia = /** @type {any} */ (vi.fn((q) => ({ matches: q.includes('reduce'), media: q, addEventListener() {}, removeEventListener() {} })));
        /** @type {any[]} */
        const timings = [];
        Element.prototype.animate = /** @type {any} */ (function (_frames, timing) {
            timings.push(timing);
            const anim = /** @type {any} */ ({ cancel() { anim.oncancel?.(); } });
            setTimeout(() => anim.onfinish?.(), 0);
            return anim;
        });
        try {
            const { list, ctl } = mount();
            await ctl.renderConfigs(true);
            const card = /** @type {HTMLElement} */ (list.querySelector('[data-config-name="a.yaml"]'));
            const handle = /** @type {HTMLElement} */ (card.querySelector('.sub-drag-handle'));
            handle.dispatchEvent(new PointerEvent('pointerdown', { pointerId: 1, bubbles: true, cancelable: true, button: 0, clientY: 10 }));
            document.dispatchEvent(new PointerEvent('pointermove', { pointerId: 1, bubbles: true, buttons: 1, clientY: 40 }));
            document.dispatchEvent(new PointerEvent('pointerup', { pointerId: 1, bubbles: true, button: 0, clientY: 40 }));
            expect(timings.map((t) => t?.duration)).toEqual([0]);
            await vi.waitFor(() => expect(card.style.opacity).toBe(''));
            expect(document.body.querySelectorAll('[data-config-name="a.yaml"]')).toHaveLength(1);
            ctl.destroy();
        } finally {
            window.matchMedia = matchMedia;
            Element.prototype.animate = animate;
        }
    });

    it('stops redrawing once destroyed', async () => {
        const { list, ctl } = mount();
        await ctl.renderConfigs(true);
        ctl.destroy();

        configs = [profile(30)];
        Bus.emit(Events.SUBSCRIPTION_UPDATED, { name: 'a.yaml' });
        await settle();
        expect(usage(list)).toBe('14');
    });
});

describe('relative times on an open list', () => {
    beforeEach(() => {
        document.body.innerHTML = '';
        vi.mocked(invoke).mockClear();
    });

    it('ages "updated ... ago" and "days left" in place, with no read or redraw', async () => {
        vi.useFakeTimers({ toFake: ['Date'] });
        try {
            const now = Date.parse('2026-12-26T09:00:00Z');
            vi.setSystemTime(now);
            const sec = Math.floor(now / 1000);
            configs = [{ ...profile(14), last_updated: sec, sub_info: `upload=0; download=${14 * GB}; total=${100 * GB}; expire=${sec + 2 * 86400 - 60}` }];
            staleConfigs = configs;
            const { list, ctl } = mount();
            await ctl.renderConfigs(true);
            const timeEl = /** @type {HTMLElement} */ (list.querySelector('[data-updated-at]'));
            const expEl = /** @type {HTMLElement} */ (list.querySelector('[data-expire]'));
            const card = list.firstElementChild;
            const before = timeEl.textContent;
            const daysBefore = expEl.textContent;
            const reads = listReads();

            vi.setSystemTime(now + 2 * 86400 * 1000);
            refreshSubscriptionAges(list);

            expect(timeEl.textContent).not.toBe(before);
            expect(expEl.textContent).not.toBe(daysBefore);
            expect(expEl.dataset.tone).toBe('danger');
            expect(list.firstElementChild).toBe(card);
            expect(listReads()).toBe(reads);
            ctl.destroy();
        } finally {
            vi.useRealTimers();
        }
    });
});
