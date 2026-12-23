// @ts-check
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

vi.mock('../../api.js', () => ({ invoke: vi.fn(), setSecret: vi.fn() }));
vi.mock('../../websocket.js', () => ({ setWsSecret: vi.fn() }));
vi.mock('../notifications.js', () => ({ showNotification: vi.fn(), showConfirmModal: vi.fn() }));
vi.mock('../tun.js', () => ({ restartOnCurrentProfile: vi.fn().mockResolvedValue({ secret: 'new' }) }));

import { invoke, setSecret } from '../../api.js';
import { showNotification, showConfirmModal } from '../notifications.js';
import { restartOnCurrentProfile } from '../tun.js';
import { translations } from '../../i18n.js';
import { appStore } from '../state.js';
import { Bus, Events } from '../events.js';
import { initTunServiceSetting } from './tun-service.js';

const mInvoke = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (invoke));
const mNotify = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (showNotification));
const mConfirm = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (showConfirmModal));
const t = /** @type {Record<string, string>} */ (/** @type {unknown} */ (translations.en));

const realUa = navigator.userAgent;
const setUa = (/** @type {string} */ ua) => Object.defineProperty(navigator, 'userAgent', { value: ua, configurable: true });

async function settle() {
    for (let i = 0; i < 20; i++) await new Promise((r) => setTimeout(r, 0));
}

function mount() {
    document.body.innerHTML = `
        <div id="tun-service-item">
            <p id="tun-service-state"></p>
            <button id="tun-service-install-btn" class="hidden"><span id="tun-service-install-label"></span></button>
            <button id="tun-service-uninstall-btn" class="hidden"></button>
        </div>`;
    const el = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
    return {
        item: el('tun-service-item'),
        state: el('tun-service-state'),
        install: /** @type {HTMLButtonElement} */ (el('tun-service-install-btn')),
        installLabel: el('tun-service-install-label'),
        uninstall: /** @type {HTMLButtonElement} */ (el('tun-service-uninstall-btn')),
    };
}

/** @param {Record<string, (args?: any) => any>} commands */
function backend(commands) {
    mInvoke.mockImplementation(async (/** @type {string} */ cmd, /** @type {any} */ args) => commands[cmd]?.(args) ?? null);
}

beforeEach(() => {
    vi.clearAllMocks();
    Bus.offAll(Events.TUN_SERVICE_CHANGED);
    appStore.set('currentLang', 'en');
    appStore.set('isNetworkUpdating', false);
    setUa('Mozilla/5.0 (Windows NT 10.0; Win64; x64)');
});
afterEach(() => setUa(realUa));

describe('settings: the TUN service row', () => {
    it('is hidden off Windows and asks nothing', async () => {
        setUa('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)');
        const row = mount();
        initTunServiceSetting();
        await settle();
        expect(row.item.style.display).toBe('none');
        expect(mInvoke).not.toHaveBeenCalled();
    });

    it('is hidden where the service is unsupported (portable)', async () => {
        backend({ get_tun_service_status: () => ({ state: 'unsupported' }) });
        const row = mount();
        initTunServiceSetting();
        await settle();
        expect(row.item.style.display).toBe('none');
    });

    it.each([
        ['ready', 'tunServiceStateReady', false, true],
        ['not_installed', 'tunServiceStateNotInstalled', true, false],
        ['not_authorized', 'tunServiceStateNotAuthorized', true, true],
        ['outdated', 'tunServiceStateOutdated', true, true],
        ['unavailable', 'tunServiceStateUnavailable', true, true],
    ])('shows a %s service with the actions that apply', async (state, key, canInstall, canRemove) => {
        backend({ get_tun_service_status: () => ({ state, version: state === 'ready' ? '0.1.0' : null }) });
        const row = mount();
        initTunServiceSetting();
        await settle();
        expect(row.state.textContent).toBe(t[key]);
        expect(row.state.dataset.i18n).toBe(key);
        expect(row.install.classList.contains('hidden')).toBe(!canInstall);
        expect(row.uninstall.classList.contains('hidden')).toBe(!canRemove);
        expect(row.installLabel.textContent).toBe(state === 'outdated' ? t.tunServiceUpdateAction : t.tunServiceInstallAction);
    });

    it('keeps both actions offered when the status check fails', async () => {
        mInvoke.mockRejectedValue(new Error('ipc down'));
        const row = mount();
        initTunServiceSetting();
        await settle();
        expect(row.item.style.display).toBe('');
        expect(row.state.textContent).toBe(t.tunServiceStateUnavailable);
        expect(row.install.classList.contains('hidden')).toBe(false);
        expect(row.uninstall.classList.contains('hidden')).toBe(false);
    });

    it('filters the Settings search again when the row appears under a query', async () => {
        backend({ get_tun_service_status: () => ({ state: 'ready', version: '0.1.0' }) });
        const row = mount();
        row.item.style.display = 'none';
        const search = document.createElement('input');
        search.id = 'settings-search';
        search.value = 'tun service';
        document.body.append(search);
        const onInput = vi.fn();
        search.addEventListener('input', onInput);
        initTunServiceSetting();
        await settle();
        expect(row.item.style.display).toBe('');
        expect(onInput).toHaveBeenCalledTimes(1);
    });

    it('filters the Settings search again when the status text changes on a shown row', async () => {
        backend({
            get_tun_service_status: () => ({ state: 'not_installed' }),
            install_tun_service: () => ({ state: 'ready', version: '0.1.0' }),
        });
        const row = mount();
        const search = document.createElement('input');
        search.id = 'settings-search';
        search.value = 'ready';
        document.body.append(search);
        initTunServiceSetting();
        await settle();
        const onInput = vi.fn(() => expect(row.state.textContent).toBe(t.tunServiceStateReady));
        search.addEventListener('input', onInput);
        row.install.click();
        await settle();
        expect(row.item.style.display).toBe('');
        expect(onInput).toHaveBeenCalled();
    });

    it('installs the service and shows it ready', async () => {
        backend({
            get_tun_service_status: () => ({ state: 'not_installed' }),
            install_tun_service: () => ({ state: 'ready', version: '0.1.0' }),
        });
        const row = mount();
        initTunServiceSetting();
        await settle();
        row.install.click();
        await settle();
        expect(mInvoke).toHaveBeenCalledWith('install_tun_service');
        expect(mNotify).toHaveBeenCalledWith(t.tunServiceInstalledNotice, 'success');
        expect(row.state.textContent).toBe(t.tunServiceStateReady);
        expect(row.install.classList.contains('hidden')).toBe(true);
        expect(row.install.disabled).toBe(false);
    });

    it('reports a declined install prompt', async () => {
        backend({
            get_tun_service_status: () => ({ state: 'not_installed' }),
            // eslint-disable-next-line no-throw-literal
            install_tun_service: () => { throw 'canceled'; },
        });
        const row = mount();
        initTunServiceSetting();
        await settle();
        row.install.click();
        await settle();
        expect(mNotify).toHaveBeenCalledWith(t.tunAuthCanceled, 'error');
        expect(row.state.textContent).toBe(t.tunServiceStateNotInstalled);
    });

    it('removes the service after confirmation and restarts a core that ran in it', async () => {
        let installed = true;
        backend({
            get_tun_service_status: () => ({ state: installed ? 'ready' : 'not_installed' }),
            uninstall_tun_service: () => { installed = false; return true; },
        });
        mConfirm.mockResolvedValue(true);
        const row = mount();
        initTunServiceSetting();
        await settle();
        row.uninstall.click();
        await settle();
        expect(mConfirm).toHaveBeenCalledWith(t.tunServiceTitle, t.tunServiceUninstallConfirm, { danger: true, confirmText: t.tunServiceUninstallAction });
        expect(mNotify).toHaveBeenCalledWith(t.tunServiceUninstalled, 'success');
        expect(vi.mocked(restartOnCurrentProfile)).toHaveBeenCalled();
        expect(vi.mocked(setSecret)).toHaveBeenCalledWith('new');
        expect(row.state.textContent).toBe(t.tunServiceStateNotInstalled);
        expect(row.uninstall.classList.contains('hidden')).toBe(true);
    });

    it('leaves the core alone when it did not run in the service, and does nothing when not confirmed', async () => {
        backend({ get_tun_service_status: () => ({ state: 'ready' }), uninstall_tun_service: () => false });
        mConfirm.mockResolvedValueOnce(false).mockResolvedValueOnce(true);
        const row = mount();
        initTunServiceSetting();
        await settle();
        row.uninstall.click();
        await settle();
        expect(mInvoke).not.toHaveBeenCalledWith('uninstall_tun_service');
        row.uninstall.click();
        await settle();
        expect(mInvoke).toHaveBeenCalledWith('uninstall_tun_service');
        expect(vi.mocked(restartOnCurrentProfile)).not.toHaveBeenCalled();
    });

    it('holds the network lock while it changes the service, and waits for no other change', async () => {
        /** @type {boolean[]} */
        const lockSeen = [];
        backend({
            get_tun_service_status: () => ({ state: 'not_installed' }),
            install_tun_service: () => { lockSeen.push(Boolean(appStore.get('isNetworkUpdating'))); return { state: 'ready' }; },
        });
        const row = mount();
        initTunServiceSetting();
        await settle();
        appStore.set('isNetworkUpdating', true);
        row.install.click();
        await settle();
        expect(mInvoke).not.toHaveBeenCalledWith('install_tun_service');
        expect(mNotify).toHaveBeenCalledWith(t.updNetworkBusy, 'warning');
        appStore.set('isNetworkUpdating', false);
        row.install.click();
        await settle();
        expect(lockSeen).toEqual([true]);
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('starts the core again when a failed update had already stopped it', async () => {
        backend({
            get_tun_service_status: () => ({ state: 'outdated' }),
            // eslint-disable-next-line no-throw-literal
            install_tun_service: () => { throw 'core_stopped: install_failed: exit code 1'; },
        });
        const row = mount();
        initTunServiceSetting();
        await settle();
        row.install.click();
        await settle();
        expect(mNotify).toHaveBeenCalledWith(t.tunServiceInstallFailed, 'error');
        expect(vi.mocked(restartOnCurrentProfile)).toHaveBeenCalledTimes(1);
    });

    it('leaves the core alone after a failure that stopped nothing', async () => {
        backend({
            get_tun_service_status: () => ({ state: 'ready' }),
            // eslint-disable-next-line no-throw-literal
            uninstall_tun_service: () => { throw 'uninstall_failed: exit code 1'; },
        });
        mConfirm.mockResolvedValue(true);
        const row = mount();
        initTunServiceSetting();
        await settle();
        row.uninstall.click();
        await settle();
        expect(mNotify).toHaveBeenCalledWith(t.tunServiceUninstallFailed, 'error');
        expect(vi.mocked(restartOnCurrentProfile)).not.toHaveBeenCalled();
    });

    it('follows an install made from the TUN switch', async () => {
        let state = 'not_installed';
        backend({ get_tun_service_status: () => ({ state }) });
        const row = mount();
        initTunServiceSetting();
        await settle();
        state = 'ready';
        Bus.emit(Events.TUN_SERVICE_CHANGED);
        await settle();
        expect(row.state.textContent).toBe(t.tunServiceStateReady);
    });

    it('ignores a status reply that a newer refresh already replaced', async () => {
        /** @type {Array<(status: any) => void>} */
        const pending = [];
        backend({ get_tun_service_status: () => new Promise((resolve) => pending.push(resolve)) });
        const row = mount();
        initTunServiceSetting();
        Bus.emit(Events.TUN_SERVICE_CHANGED);
        await settle();
        expect(pending.length).toBe(2);
        pending[1]({ state: 'ready' });
        await settle();
        pending[0]({ state: 'not_installed' });
        await settle();
        expect(row.state.textContent).toBe(t.tunServiceStateReady);
        expect(row.install.classList.contains('hidden')).toBe(true);
    });
});
