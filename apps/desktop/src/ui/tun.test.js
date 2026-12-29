// @ts-check
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mShow = vi.hoisted(() => vi.fn().mockResolvedValue(undefined));
const mIsVisible = vi.hoisted(() => vi.fn().mockResolvedValue(false));

vi.mock('../api.js', () => ({
    closeAllConnections: vi.fn().mockResolvedValue(true),
    invoke: vi.fn(),
    restartCore: vi.fn().mockResolvedValue({}),
    whileCoreReplaced: vi.fn((/** @type {() => Promise<any>} */ replace) => replace()),
    coreReplacements: vi.fn(() => 0),
    bundledWriteRun: vi.fn(() => ({ session: 'local', instance: 1, apply: 1 })),
    ownsWriteRun: vi.fn(() => true),
    refreshKernelSession: vi.fn(async () => null),
    coreReplacementInProgress: vi.fn(() => false),
    attachStartedCore: vi.fn(async receipt => ({ active_config: 'live.yaml', run: receipt.run })),
    getConfig: vi.fn(),
    getCurrentWindow: vi.fn(() => ({
        show: mShow,
        setFocus: vi.fn().mockResolvedValue(undefined),
        isVisible: mIsVisible,
    })),
}));
vi.mock('../websocket.js', () => ({ setWsSecret: vi.fn() }));
vi.mock('./notifications.js', () => ({
    showNotification: vi.fn(),
    showConfirmModal: vi.fn(),
}));
vi.mock('./lifecycle.js', () => ({
    postRestartRecovery: vi.fn().mockResolvedValue(undefined),
    restartedProfile: vi.fn((/** @type {any} */ r, /** @type {string} */ req) =>
        r && 'active_config' in r ? r.active_config ?? '' : req),
}));
vi.mock('./settings/subscriptions.js', () => ({ keepFallbackProfile: vi.fn().mockResolvedValue(true) }));

import { invoke, bundledWriteRun, ownsWriteRun, getConfig, restartCore, attachStartedCore, coreReplacements, coreReplacementInProgress, closeAllConnections } from '../api.js';
import { Bus, Events } from './events.js';
import { noteRunningProfile } from './active-profile.js';
import { postRestartRecovery } from './lifecycle.js';
import { keepFallbackProfile } from './settings/subscriptions.js';
import { showNotification, showConfirmModal } from './notifications.js';
import { appStore } from './state.js';
import { translations } from '../i18n.js';
import { initTunToggle, mirrorTunToggle } from './tun.js';

const mInvoke = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (invoke));
const mGetConfig = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (getConfig));
const mConfirm = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (showConfirmModal));
const mNotify = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (showNotification));
const t = /** @type {Record<string, string>} */ (/** @type {unknown} */ (translations.en));

const navDesc = {
    userAgent: Object.getOwnPropertyDescriptor(navigator, 'userAgent'),
    platform: Object.getOwnPropertyDescriptor(navigator, 'platform'),
};

/** @param {string} userAgent @param {string} platform */
function setPlatform(userAgent, platform) {
    Object.defineProperty(navigator, 'userAgent', { value: userAgent, configurable: true });
    Object.defineProperty(navigator, 'platform', { value: platform, configurable: true });
}

/** Resolve once every pending promise and the store's microtask batch have run. */
async function settle() {
    for (let i = 0; i < 20; i++) await new Promise((r) => setTimeout(r, 0));
}

/** @type {(() => void) | null} */
let detach = null;

function mount() {
    document.body.innerHTML = `
        <input type="checkbox" id="tun-proxy-toggle">
        <span id="tun-spinner" class="hidden"></span>
        <p id="tun-status-text"></p>
        <input type="checkbox" id="dz-tun-toggle">`;
    initTunToggle();
    const mirror = /** @type {HTMLInputElement} */ (document.getElementById('dz-tun-toggle'));
    detach = mirrorTunToggle(mirror);
    return {
        home: /** @type {HTMLInputElement} */ (document.getElementById('tun-proxy-toggle')),
        mirror,
    };
}

/** @param {HTMLInputElement} el */
function click(el) {
    el.checked = !el.checked;
    el.dispatchEvent(new Event('change', { bubbles: true }));
}

beforeEach(() => {
    vi.clearAllMocks();
    noteRunningProfile(undefined);
    vi.mocked(coreReplacements).mockReturnValue(0);
    vi.mocked(coreReplacementInProgress).mockReturnValue(false);
    appStore.set('isTunEnabled', false);
    appStore.set('isNetworkUpdating', false);
    // The core refuses TUN (no administrator rights): the toggle has to roll back.
    mGetConfig.mockResolvedValue({ tun: { enable: false } });
    mInvoke.mockImplementation(async (/** @type {string} */ cmd) => {
        if (cmd === 'get_core_instance_revision') return 1;
        if (cmd === 'apply_runtime_tun') return false;
        if (cmd === 'is_process_elevated') return false;
        return null;
    });
});

afterEach(async () => {
    detach?.();
    detach = null;
    await settle();
    for (const [key, desc] of Object.entries(navDesc)) {
        if (desc) Object.defineProperty(navigator, key, desc);
        else delete (/** @type {any} */ (navigator))[key];
    }
});

describe('console TUN switch follows the home toggle', () => {
    it.each([false, true])('keeps native uncertainty after a failed restart advances only the renderer generation (restartBeforeReply=%s)', async (restartBeforeReply) => {
        setPlatform('Mozilla/5.0 (X11; FreeBSD amd64)', 'FreeBSD amd64');
        let rejectWrite;
        mInvoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'apply_runtime_tun') return new Promise((_, reject) => { rejectWrite = reject; });
            return null;
        });
        const mRestart = vi.mocked(restartCore);
        mRestart.mockImplementationOnce(async () => {
            vi.mocked(coreReplacements).mockReturnValue(1);
            throw new Error('Restart rejected; original core survives');
        });
        const { home, mirror } = mount();
        click(home);
        try {
            await vi.waitFor(() => expect(rejectWrite).toBeTypeOf('function'));
            if (restartBeforeReply) await expect(restartCore('a.yaml', [])).rejects.toThrow('original core survives');
            rejectWrite(new Error('TUN_UPDATE_UNCONFIRMED'));
            await settle();
            if (!restartBeforeReply) await expect(restartCore('a.yaml', [])).rejects.toThrow('original core survives');
            expect(home.dataset.tunUnconfirmedInstance).toBe('1');
            expect(home.indeterminate).toBe(true);
            click(mirror);
            await settle();
            expect(home.dataset.tunUnconfirmedInstance).toBe('1');
            expect(home.indeterminate).toBe(true);
            expect(mInvoke.mock.calls.filter(([command]) => command === 'apply_runtime_tun')).toHaveLength(1);
        } finally { rejectWrite?.(new Error('cleanup')); await settle(); mRestart.mockReset().mockResolvedValue({}); }
    });

    it.each([false, true])('retires follow-up recording without leaving a configuring status (replacementPainted=%s)', async (replacementPainted) => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mGetConfig.mockResolvedValue({ tun: { enable: true } });
        let finish;
        mInvoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'record_tun_enabled') return new Promise((resolve) => { finish = resolve; });
            return null;
        });
        const { home } = mount();
        click(home);
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            vi.mocked(coreReplacements).mockReturnValue(1);
            if (replacementPainted) {
                home.checked = false;
                home.indeterminate = false;
                document.getElementById('tun-status-text').dataset.i18n = 'stateOff';
            }
            finish(null);
            await settle();
            expect(document.getElementById('tun-status-text').dataset.i18n).toBe(replacementPainted ? 'stateOff' : 'unknown');
        } finally { finish?.(null); await settle(); }
    });
    it.each([false, true])('keeps native uncertainty sticky when recording an acknowledged TUN write (followup=%s)', async (followup) => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mGetConfig.mockResolvedValue({ tun: { enable: true } });
        mInvoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'apply_runtime_tun') return followup ? null : true;
            if (command === 'record_tun_enabled') throw new Error('TUN_UPDATE_UNCONFIRMED');
            return null;
        });
        const { home, mirror } = mount();
        click(home);
        await settle();
        expect(home.indeterminate).toBe(true);
        expect(mirror.indeterminate).toBe(true);
        expect(appStore.get('isTunEnabled')).toBe(false);
        expect(home.checked).toBe(false);
        expect(mirror.checked).toBe(false);
        expect(home.dataset.tunUnconfirmedInstance).toBe('1');
        expect(mGetConfig).toHaveBeenCalledTimes(followup ? 1 : 0);
        expect(mInvoke.mock.calls.filter(([command]) => command === 'record_tun_enabled')).toHaveLength(1);
        expect(mNotify).not.toHaveBeenCalledWith(t.tunEnabled, 'success');
        expect(mNotify).not.toHaveBeenCalledWith(t.tunPrefSaveFailed, 'warning');
        expect(mNotify.mock.calls.some(([message]) => String(message).includes(t.requireRestart))).toBe(true);
        click(mirror);
        await settle();
        expect(mInvoke.mock.calls.filter(([command]) => command === 'apply_runtime_tun')).toHaveLength(1);
    });
    it('does not persist an opposite value returned by follow-up confirmation', async () => {
        setPlatform('Mozilla/5.0 (X11; FreeBSD amd64)', 'FreeBSD amd64');
        mInvoke.mockImplementation(async command => command === 'get_core_instance_revision' ? 1 : null);
        mGetConfig.mockResolvedValue({ tun: { enable: false } });
        const { home } = mount();
        click(home);
        await settle();
        expect(mInvoke.mock.calls.some(([command]) => command === 'record_tun_enabled')).toBe(false);
        expect(home.checked).toBe(false);
        expect(home.indeterminate).toBe(false);
        expect(mNotify.mock.calls.some(([, level]) => level === 'error')).toBe(true);
    });
    it.each(['TUN_UPDATE_UNCONFIRMED', 'TUN_RECORD_UNCONFIRMED', 'preference save failed'])('publishes a follow-up TUN observation only after native validation: %s', async (recordError) => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mGetConfig.mockResolvedValueOnce({ tun: { enable: true } });
        let rejectRecord;
        mInvoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'record_tun_enabled') return new Promise((_, reject) => { rejectRecord = reject; });
            return null;
        });
        const { home, mirror } = mount();
        click(home);
        try {
            await vi.waitFor(() => expect(rejectRecord).toBeTypeOf('function'));
            expect(appStore.get('isTunEnabled')).toBe(false);
            rejectRecord(new Error(recordError));
            await settle();
            const confirmed = recordError === 'preference save failed';
            expect(appStore.get('isTunEnabled')).toBe(confirmed);
            expect(home.checked).toBe(confirmed);
            expect(mirror.checked).toBe(confirmed);
            expect(home.indeterminate).toBe(!confirmed);
            if (confirmed) expect(mNotify).toHaveBeenCalledWith(t.tunPrefSaveFailed, 'warning');
        } finally { rejectRecord?.(new Error(recordError)); await settle(); }
    });

    it.each(['stopped', 'refused', 'changed', 'unknown', 'success'])('grants Linux TUN without preempting the running profile (%s)', async (outcome) => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mConfirm.mockResolvedValue(true);
        let instance = 1;
        const run = () => ({ session: 'local', instance, apply: 1 });
        vi.mocked(bundledWriteRun).mockImplementation(run);
        vi.mocked(ownsWriteRun).mockImplementation(expected => outcome !== 'stopped' && expected.instance === instance);
        const mRestart = vi.mocked(restartCore);
        mRestart.mockImplementation(async () => {
            if (outcome === 'refused') throw new Error('candidate rejected');
            instance = outcome === 'changed' ? 3 : 2;
            return { run: { ...run(), instance: 2 }, active_config: 'a.yaml' };
        });
        mInvoke.mockImplementation(async (command) => {
            if (command === 'apply_runtime_tun') {
                if (instance === 1) throw new Error('permission denied');
                if (outcome === 'unknown') throw new Error('TUN_UPDATE_UNCONFIRMED');
                return true;
            }
            if (command === 'get_settings') return { last_config: 'a.yaml', custom_args: [] };
            if (command === 'grant_linux_tun_permission') return 14;
            if (command === 'get_core_instance_revision') return instance;
            return null;
        });
        mGetConfig.mockResolvedValue({ tun: { enable: true } });
        const { home } = mount();
        click(home);
        try {
            await settle();
            const commands = mInvoke.mock.calls.map(([command]) => command);
            expect(commands).not.toContain('stop_core');
            expect(closeAllConnections).not.toHaveBeenCalled();
            const original = { session: 'local', instance: 1, apply: 1 };
            expect(mInvoke).toHaveBeenCalledWith('grant_linux_tun_permission', { run: original });
            expect(mRestart).toHaveBeenCalledTimes(outcome === 'stopped' ? 0 : 1);
            if (outcome !== 'stopped') expect(mRestart).toHaveBeenCalledWith('', [], { run: original, stops: 14 });
            expect(commands.filter(command => command === 'apply_runtime_tun')).toHaveLength(['unknown', 'success'].includes(outcome) ? 2 : 1);
            if (outcome === 'success') {
                expect(mInvoke).toHaveBeenCalledWith('record_tun_enabled', { enable: true, alreadyApplied: true, expectedInstance: 2, run: { session: 'local', instance: 2, apply: 1 } });
                expect(home.checked).toBe(true);
            } else {
                expect(commands).not.toContain('record_tun_enabled');
                expect(home.indeterminate).toBe(outcome !== 'refused');
            }
            if (outcome === 'unknown') expect(home.dataset.tunUnconfirmedInstance).toBe('2');
        } finally {
            vi.mocked(bundledWriteRun).mockReturnValue({ session: 'local', instance: 1, apply: 1 });
            vi.mocked(ownsWriteRun).mockReturnValue(true);
            mRestart.mockReset().mockResolvedValue({});
            mConfirm.mockReset();
        }
    });

    it.each([false, true])('does not persist a TUN observation across native instance replacement (duringRead=%s)', async (duringRead) => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        let instance = 1;
        mInvoke.mockImplementation(async command => {
            if (command === 'get_core_instance_revision') return instance;
            if (command === 'apply_runtime_tun' && !duringRead) instance = 2;
            return null;
        });
        mGetConfig.mockImplementationOnce(async () => { instance = 2; return { tun: { enable: true } }; });
        const { home } = mount();
        click(home);
        await settle();
        expect(mInvoke.mock.calls.some(([command]) => command === 'record_tun_enabled')).toBe(false);
        expect(home.indeterminate).toBe(true);
    });
    it('keeps a replacement confirmation when an old preference write completes', async () => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mGetConfig.mockResolvedValue({ tun: { enable: true } });
        let finish;
        mInvoke.mockImplementation(async command => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'record_tun_enabled') return new Promise(resolve => { finish = resolve; });
            return null;
        });
        const { home } = mount();
        click(home);
        try {
            await vi.waitFor(() => expect(finish).toBeTypeOf('function'));
            vi.mocked(coreReplacements).mockReturnValue(1);
            home.checked = false;
            home.indeterminate = false;
            document.getElementById('tun-status-text').dataset.i18n = 'stateOff';
            appStore.set('isTunEnabled', false);
            expect(closeAllConnections).not.toHaveBeenCalled();
            finish(true);
            await settle();
            expect(home.indeterminate).toBe(false);
            expect(home.checked).toBe(false);
            expect(document.getElementById('tun-status-text').dataset.i18n).toBe('stateOff');
        } finally { finish?.(true); await settle(); }
    });
    it.each(['TUN_UPDATE_BUSY', 'Core rejected request'])('keeps unreadable TUN unknown after retry refusal: %s', async (retryError) => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mInvoke.mockImplementation(async command => command === 'get_core_instance_revision' ? 1 : null);
        mGetConfig.mockRejectedValueOnce(new Error('unreadable confirmation'));
        const { home, mirror } = mount();
        click(home);
        await settle();
        expect(home.indeterminate).toBe(true);
        expect(mirror.indeterminate).toBe(true);
        expect(mInvoke.mock.calls.some(([command]) => command === 'record_tun_enabled')).toBe(false);
        expect(home.checked).toBe(mirror.checked);
        expect(document.getElementById('tun-status-text').dataset.i18n).toBe('unknown');
        mInvoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'apply_runtime_tun') throw new Error(retryError);
            return null;
        });
        click(mirror);
        await settle();
        expect(mInvoke.mock.calls.filter(([command]) => command === 'apply_runtime_tun')).toHaveLength(2);
        expect(home.indeterminate).toBe(true);
        expect(mirror.indeterminate).toBe(true);
        expect(home.checked).toBe(mirror.checked);
        expect(document.getElementById('tun-status-text').dataset.i18n).toBe('unknown');
    });

    it.each([false, true])('keeps a successful TUN write unknown until the follow-up read succeeds: %s', async (readable) => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mInvoke.mockImplementation(async command => command === 'get_core_instance_revision' ? 1 : null);
        if (readable) mGetConfig.mockResolvedValueOnce({ tun: { enable: true } });
        else mGetConfig.mockRejectedValueOnce(new Error('still unavailable'));
        const { home } = mount();
        click(home);
        await settle();
        expect(home.indeterminate).toBe(!readable);
        expect(home.checked).toBe(readable);
        expect(mConfirm).not.toHaveBeenCalled();
        expect(mInvoke.mock.calls.some(([command]) => command === 'record_tun_enabled')).toBe(readable);
        expect(mNotify.mock.calls.some(([message]) => message === (t.unknown || 'Unknown'))).toBe(!readable);
    });

    it('does not record TUN when the core changes after a successful write', async () => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mInvoke.mockImplementation(async command => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'apply_runtime_tun') vi.mocked(coreReplacements).mockReturnValue(1);
            return true;
        });
        const { home } = mount();
        click(home);
        await settle();
        expect(home.indeterminate).toBe(true);
        expect(mInvoke.mock.calls.some(([command]) => command === 'record_tun_enabled')).toBe(false);
        expect(mInvoke.mock.calls.some(([command]) => command === 'release_tun_toggle')).toBe(false);
        expect(appStore.get('isTunEnabled')).toBe(false);
    });

    it('keeps TUN unknown while a replacement is already running', async () => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        vi.mocked(coreReplacementInProgress).mockReturnValue(true);
        mInvoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'apply_runtime_tun') throw new Error('TUN_UPDATE_UNCONFIRMED');
            return null;
        });
        const { home } = mount();
        click(home);
        await settle();
        expect(home.indeterminate).toBe(true);
        expect(mGetConfig).not.toHaveBeenCalled();
        expect(mInvoke).not.toHaveBeenCalledWith('apply_runtime_tun', expect.anything());
        expect(appStore.get('isTunEnabled')).toBe(false);
    });

    it('discards a TUN observation returned by a replaced core', async () => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mInvoke.mockImplementation(async command => command === 'get_core_instance_revision' ? 1 : null);
        let answer = (/** @type {any} */ _value) => {};
        mGetConfig.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
        const { home } = mount();
        click(home);
        try {
            await vi.waitFor(() => expect(mGetConfig).toHaveBeenCalledOnce());
            vi.mocked(coreReplacements).mockReturnValue(1);
            home.checked = false;
            answer({ tun: { enable: true } });
            await settle();
            expect(home.checked).toBe(false);
            expect(appStore.get('isTunEnabled')).toBe(false);
        } finally { answer({}); }
    });
    it.each(['TUN_UPDATE_BUSY', 'TUN_UPDATE_UNCONFIRMED', 'TUN_UPDATE_POISONED'])('does not request permission for runtime coordination: %s', async (reason) => {
        setPlatform('Mozilla/5.0 (X11; Linux x86_64)', 'Linux x86_64');
        mGetConfig.mockResolvedValue({ tun: { enable: true } });
        mInvoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'apply_runtime_tun') throw new Error(reason);
            return null;
        });
        const { home } = mount();
        click(home);
        await settle();
        expect(mConfirm).not.toHaveBeenCalled();
        expect(mInvoke.mock.calls.some(([command]) => command === 'record_tun_enabled')).toBe(false);
        expect(mGetConfig).not.toHaveBeenCalled();
        expect(home.checked).toBe(false);
        expect(home.indeterminate).toBe(reason === 'TUN_UPDATE_UNCONFIRMED');
        expect(mNotify.mock.calls.some(([message]) => String(message).includes('TUN_UPDATE_'))).toBe(false);
    });
    it('puts itself back when clicked before the home switch is wired', () => {
        document.body.innerHTML = `<input type="checkbox" id="tun-proxy-toggle"><input type="checkbox" id="dz-tun-toggle">`;
        const home = /** @type {HTMLInputElement} */ (document.getElementById('tun-proxy-toggle'));
        const mirror = /** @type {HTMLInputElement} */ (document.getElementById('dz-tun-toggle'));
        const seen = vi.fn();
        home.addEventListener('change', seen);
        detach = mirrorTunToggle(mirror);
        click(mirror);
        expect(mirror.checked).toBe(false);
        expect(home.checked).toBe(false);
        expect(seen).not.toHaveBeenCalled();
    });

    it('rolls back after a failed start, although the store never changed', async () => {
        setPlatform('Mozilla/5.0 (X11; FreeBSD amd64)', 'FreeBSD amd64');
        const { home, mirror } = mount();

        click(mirror);
        expect(home.checked).toBe(true);
        await settle();

        expect(appStore.get('isTunEnabled')).toBe(false);
        expect(home.checked).toBe(false);
        expect(mirror.checked).toBe(false);
        expect(mirror.disabled).toBe(false);
        expect(mNotify).toHaveBeenCalledWith(t.tunFailed, 'error');
    });

    it('starts from the stored state before the home checkbox is bound', async () => {
        // The console is built before startup binds the home checkbox, which
        // reads unchecked until then.
        appStore.set('isTunEnabled', true);
        await settle();
        const { home, mirror } = mount();

        expect(home.checked).toBe(false);
        expect(mirror.checked).toBe(true);
    });

    it.each([null, { session: 'local', instance: 4, apply: 1 }])('refuses TUN for a missing or retired run %j', async run => {
        vi.mocked(bundledWriteRun).mockReturnValueOnce(run);
        const { home } = mount();
        click(home);
        await settle();
        expect(home.indeterminate).toBe(true);
        expect(mInvoke).not.toHaveBeenCalledWith('apply_runtime_tun', expect.anything());
        expect(mConfirm).not.toHaveBeenCalled();
    });

    it('stays on when the core accepts TUN', async () => {
        setPlatform('Mozilla/5.0 (X11; FreeBSD amd64)', 'FreeBSD amd64');
        mInvoke.mockImplementation(async command => command === 'get_core_instance_revision' ? 1 : true);
        const { home, mirror } = mount();

        click(mirror);
        await settle();

        expect(appStore.get('isTunEnabled')).toBe(true);
        expect(home.checked).toBe(true);
        expect(mirror.checked).toBe(true);
        expect(mInvoke).toHaveBeenCalledWith('apply_runtime_tun', { enable: true, run: { session: 'local', instance: 1, apply: 1 } });
        expect(mGetConfig).not.toHaveBeenCalled();
        expect(mInvoke).toHaveBeenCalledWith('record_tun_enabled', { enable: true, alreadyApplied: true, expectedInstance: 1, run: { session: 'local', instance: 1, apply: 1 } });
    });

    it('does not record TUN when the serialized runtime command is refused', async () => {
        setPlatform('Mozilla/5.0 (X11; FreeBSD amd64)', 'FreeBSD amd64');
        mGetConfig.mockResolvedValue({ tun: { enable: true } });
        mInvoke.mockImplementation(async (/** @type {string} */ command) => {
            if (command === 'get_core_instance_revision') return 1;
            if (command === 'apply_runtime_tun') throw new Error('Run config is busy');
            return null;
        });
        const { home, mirror } = mount();
        click(mirror);
        await settle();
        expect(mGetConfig).not.toHaveBeenCalled();
        expect(mInvoke.mock.calls.some(([command]) => command === 'record_tun_enabled')).toBe(false);
        expect(home.checked).toBe(false);
        expect(mirror.checked).toBe(false);
    });

    it('cannot start a second switch while one is in flight', async () => {
        setPlatform('Mozilla/5.0 (X11; FreeBSD amd64)', 'FreeBSD amd64');
        const { mirror } = mount();
        appStore.set('isNetworkUpdating', true);
        await settle();
        expect(mirror.disabled).toBe(true);
        appStore.set('isNetworkUpdating', false);
        await settle();
        expect(mirror.disabled).toBe(false);
    });
});

describe('Windows: TUN without administrator rights', () => {
    const WIN_UA = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Edg/130.0';

    it('offers to relaunch as administrator and asks the backend to do it', async () => {
        setPlatform(WIN_UA, 'Win32');
        mConfirm.mockResolvedValue(true);
        const { home, mirror } = mount();

        click(home);
        await settle();

        expect(mConfirm).toHaveBeenCalledWith('TUN', t.tunWindowsAdminPrompt);
        // Shown first: a tray-started switch may come from a hidden window.
        expect(mShow).toHaveBeenCalled();
        expect(mShow.mock.invocationCallOrder[0]).toBeLessThan(mConfirm.mock.invocationCallOrder[0]);
        expect(mInvoke).toHaveBeenCalledWith('restart_as_admin_cmd', { enableTun: true });
        expect(home.checked).toBe(false);
        expect(mirror.checked).toBe(false);
        expect(mNotify).not.toHaveBeenCalledWith(t.tunFailed, 'error');
    });

    it('reports the original failure when the prompt is declined', async () => {
        setPlatform(WIN_UA, 'Win32');
        mConfirm.mockResolvedValue(false);
        const { home } = mount();

        click(home);
        await settle();

        expect(mInvoke).not.toHaveBeenCalledWith('restart_as_admin_cmd', expect.anything());
        expect(mNotify).toHaveBeenCalledWith(t.tunFailed, 'error');
        expect(mNotify).not.toHaveBeenCalledWith(t.tunAuthCanceled, expect.anything());
    });

    it('still reports the failure when the relaunch prompt itself fails', async () => {
        setPlatform(WIN_UA, 'Win32');
        mConfirm.mockRejectedValue(new Error('modal broke'));
        const { home } = mount();

        click(home);
        await settle();

        expect(mInvoke).not.toHaveBeenCalledWith('restart_as_admin_cmd', expect.anything());
        expect(mNotify).toHaveBeenCalledWith(t.tunFailed, 'error');
        expect(home.checked).toBe(false);
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('reports a cancelled UAC prompt', async () => {
        setPlatform(WIN_UA, 'Win32');
        mConfirm.mockResolvedValue(true);
        mInvoke.mockImplementation(async (/** @type {string} */ cmd) => {
        if (cmd === 'get_core_instance_revision') return 1;
            if (cmd === 'apply_runtime_tun') return false;
            if (cmd === 'is_process_elevated') return false;
            // Tauri rejects with the command's error string, not an Error.
            // eslint-disable-next-line no-throw-literal
            if (cmd === 'restart_as_admin_cmd') throw 'canceled';
            return null;
        });
        const { home } = mount();

        click(home);
        await settle();

        expect(mNotify).toHaveBeenCalledWith(t.tunAuthCanceled, 'error');
        expect(home.checked).toBe(false);
    });

    it.each([
        ['not_admin_user', 'tunWindowsNotAdmin', 'error'],
        ['pref_save_failed: disk full', 'tunPrefSaveFailedNotEnabled', 'warning'],
        ['Elevated relaunch failed (error 5)', 'tunWindowsRelaunchFailed', 'error'],
    ])('reports a relaunch refused with %s', async (reason, key, level) => {
        setPlatform(WIN_UA, 'Win32');
        mConfirm.mockResolvedValue(true);
        mInvoke.mockImplementation(async (/** @type {string} */ cmd) => {
        if (cmd === 'get_core_instance_revision') return 1;
            if (cmd === 'apply_runtime_tun') return false;
            if (cmd === 'is_process_elevated') return false;
            if (cmd === 'restart_as_admin_cmd') throw reason;
            return null;
        });
        const { home } = mount();

        click(home);
        await settle();

        expect(t[key]).toBeTruthy();
        expect(mNotify).toHaveBeenCalledWith(t[key], level);
        expect(home.checked).toBe(false);
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('tells a standard account it is not an administrator instead of offering a restart', async () => {
        setPlatform(WIN_UA, 'Win32');
        mInvoke.mockImplementation(async (/** @type {string} */ cmd) => {
        if (cmd === 'get_core_instance_revision') return 1;
            if (cmd === 'apply_runtime_tun') return false;
            if (cmd === 'is_process_elevated') return false;
            if (cmd === 'can_elevate_as_self') return false;
            return null;
        });
        const { home } = mount();

        click(home);
        await settle();

        expect(mConfirm).not.toHaveBeenCalled();
        expect(mInvoke).not.toHaveBeenCalledWith('restart_as_admin_cmd', expect.anything());
        expect(mNotify).toHaveBeenCalledWith(t.tunWindowsNotAdmin, 'error');
        expect(home.checked).toBe(false);
    });

    it('reports the failure instead of prompting in a window that could not be shown', async () => {
        setPlatform(WIN_UA, 'Win32');
        mShow.mockRejectedValueOnce(new Error('show failed'));
        mIsVisible.mockResolvedValueOnce(false);
        const { home } = mount();

        click(home);
        await settle();

        expect(mConfirm).not.toHaveBeenCalled();
        expect(mNotify).toHaveBeenCalledWith(t.tunFailed, 'error');
        expect(home.checked).toBe(false);
        expect(appStore.get('isNetworkUpdating')).toBe(false);
    });

    it('still prompts when only the show call failed and the window is on screen', async () => {
        setPlatform(WIN_UA, 'Win32');
        mShow.mockRejectedValueOnce(new Error('show failed'));
        mIsVisible.mockResolvedValueOnce(true);
        mConfirm.mockResolvedValue(false);
        const { home } = mount();

        click(home);
        await settle();

        expect(mConfirm).toHaveBeenCalledWith('TUN', t.tunWindowsAdminPrompt);
    });

    it('says TUN failed, without the run-as-administrator advice, when already elevated', async () => {
        setPlatform(WIN_UA, 'Win32');
        mInvoke.mockImplementation(async (/** @type {string} */ cmd) => {
        if (cmd === 'get_core_instance_revision') return 1;
            if (cmd === 'apply_runtime_tun') return false;
            if (cmd === 'is_process_elevated') return true;
            return null;
        });
        const { home } = mount();

        click(home);
        await settle();

        expect(mConfirm).not.toHaveBeenCalled();
        expect(mNotify).toHaveBeenCalledWith(t.tunFailedElevated, 'error');
        expect(mNotify).not.toHaveBeenCalledWith(t.tunFailed, 'error');
    });
});

describe('recovery restart after a failed root TUN start', () => {
    it('keeps the native instance when macOS preference recording becomes unconfirmed', async () => {
        setPlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)', 'MacIntel');
        mInvoke.mockImplementation(async (command) => {
            if (command === 'get_core_instance_revision') return 7;
            if (command === 'restart_core_as_root_cmd') return { run: { session: 'local', instance: 7, apply: 1 } };
            if (command === 'record_tun_enabled') throw new Error('TUN_UPDATE_UNCONFIRMED');
            return null;
        });
        const { home, mirror } = mount();
        click(home);
        await settle();
        expect(mInvoke).toHaveBeenCalledWith('record_tun_enabled', { enable: true, alreadyApplied: true, expectedInstance: 7, run: { session: 'local', instance: 7, apply: 1 } });
        expect(home.dataset.tunUnconfirmedInstance).toBe('7');
        expect(home.indeterminate).toBe(true);
        expect(mirror.indeterminate).toBe(true);
    });
    it.each([false, true])('retains prior uncertainty after a cancelled macOS prompt (unknown=%s)', async (unknown) => {
        setPlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)', 'MacIntel');
        mInvoke.mockImplementation(async (command) => {
            if (command === 'restart_core_as_root_cmd') throw new Error('cancelled');
            return null;
        });
        const { home, mirror } = mount();
        if (unknown) { home.dataset.tunUnknown = '1'; home.indeterminate = true; }
        click(home);
        await settle();
        expect(home.indeterminate).toBe(unknown);
        expect(mirror.indeterminate).toBe(unknown);
        expect(document.getElementById('tun-status-text').dataset.i18n).toBe(unknown ? 'unknown' : 'stateOff');
    });
    it('does not persist a privileged receipt retired before recording the preference', async () => {
        setPlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)', 'MacIntel');
        mInvoke.mockImplementation(async cmd => cmd === 'restart_core_as_root_cmd'
            ? { run: { session: 'local', instance: 2, apply: 1 } } : null);
        vi.mocked(ownsWriteRun).mockReturnValueOnce(false);
        const { home } = mount();
        click(home);
        await settle();
        expect(mInvoke).toHaveBeenCalledWith('restart_core_as_root_cmd', { run: { session: 'local', instance: 1, apply: 1 } });
        expect(mInvoke).not.toHaveBeenCalledWith('record_tun_enabled', expect.anything());
        expect(home.indeterminate).toBe(true);
    });

    it('announces a successful privileged replacement after authorized readback', async () => {
        setPlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)', 'MacIntel');
        mInvoke.mockImplementation(async (cmd) => cmd === 'get_core_instance_revision' ? 1 : cmd === 'restart_core_as_root_cmd' ? { run: { session: 'one', instance: 2, apply: 1 } } : null);
        const replaced = vi.fn(() => vi.mocked(attachStartedCore).mock.calls.at(-1)?.[0]);
        const unsubscribe = Bus.on(Events.CORE_RESTARTED, replaced);
        try {
            const { home } = mount();
            click(home);
            await settle();
            expect(replaced).toHaveBeenCalledOnce();
            expect(replaced).toHaveReturnedWith({ run: { session: 'one', instance: 2, apply: 1 } });
            expect(replaced).toHaveBeenCalledWith({ activeConfig: 'live.yaml', trafficUpdated: true });
        } finally { unsubscribe(); }
    });
    it('keeps the fallback profile and recovers the one the core loaded', async () => {
        setPlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)', 'MacIntel');
        const mRestart = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (restartCore));
        const coreResult = { active_config: 'b.yaml' };
        mRestart.mockResolvedValueOnce(coreResult);
        mInvoke.mockImplementation(async (/** @type {string} */ cmd) => {
        if (cmd === 'get_core_instance_revision') return 1;
            // Tauri rejects with the command's error string.
            // eslint-disable-next-line no-throw-literal
            if (cmd === 'restart_core_as_root_cmd') throw 'root_start_failed: exit 1';
            if (cmd === 'get_settings') return { last_config: 'a.yaml', custom_args: ['-x'] };
            return null;
        });
        const { home } = mount();

        click(home);
        await settle();

        expect(mRestart).toHaveBeenCalledWith('a.yaml', ['-x']);
        expect(keepFallbackProfile).toHaveBeenCalledWith(coreResult, 'a.yaml');
        expect(postRestartRecovery).toHaveBeenCalledWith('b.yaml');
    });

    it('warns when recovery after the restart left something unrestored', async () => {
        setPlatform('Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)', 'MacIntel');
        const mRecovery = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (postRestartRecovery));
        mRecovery.mockResolvedValueOnce({ failed: 1 });
        mInvoke.mockImplementation(async (/** @type {string} */ cmd) => {
        if (cmd === 'get_core_instance_revision') return 1;
            // eslint-disable-next-line no-throw-literal
            if (cmd === 'restart_core_as_root_cmd') throw 'root_start_failed: exit 1';
            if (cmd === 'get_settings') return { last_config: 'a.yaml' };
            return null;
        });
        const { home } = mount();

        click(home);
        await settle();

        expect(mNotify).toHaveBeenCalledWith(t.restartRecoveryWarn, 'warning');
    });
});
