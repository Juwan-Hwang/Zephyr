// @ts-check
import { describe, it, expect, vi, beforeEach } from 'vitest';

const {
    closeAllConnectionsMock,
    showConfirmModalMock,
    showNotificationMock,
    saveSettingCheckedMock,
    invalidateSettingsCacheMock,
    rebuildWithOverridesMock,
    queueSmartConfigWriteMock,
    storeState,
    busHandlers,
} = vi.hoisted(() => ({
    closeAllConnectionsMock: vi.fn().mockResolvedValue(undefined),
    showConfirmModalMock: vi.fn(),
    showNotificationMock: vi.fn(),
    saveSettingCheckedMock: vi.fn().mockResolvedValue(undefined),
    invalidateSettingsCacheMock: vi.fn(),
    rebuildWithOverridesMock: vi.fn(),
    queueSmartConfigWriteMock: vi.fn((/** @type {() => Promise<unknown>} */ fn) => fn()),
    storeState: { isTunEnabled: true, currentOutboundMode: 'rule', isNetworkUpdating: false },
    /** @type {Map<string, Array<(payload?: any) => void>>} */
    busHandlers: new Map(),
}));

vi.mock('../../api.js', () => ({
    closeAllConnections: closeAllConnectionsMock,
}));

vi.mock('../../i18n.js', () => ({
    t: (/** @type {string} */ key) => key,
}));

vi.mock('../../utils/logger.js', () => ({
    settingsLogger: { warn: vi.fn(), error: vi.fn(), info: vi.fn(), debug: vi.fn() },
}));

vi.mock('../cache.js', () => ({
    invalidateSettingsCache: invalidateSettingsCacheMock,
}));

vi.mock('../events.js', () => ({
    Events: { CORE_RESTARTED: 'core-restarted', CONFIG_UPDATED: 'config-updated' },
    Bus: {
        on: (/** @type {string} */ event, /** @type {(payload?: any) => void} */ handler) => {
            const list = busHandlers.get(event) || [];
            list.push(handler);
            busHandlers.set(event, list);
        },
        emit: (/** @type {string} */ event, /** @type {any} */ payload) => {
            for (const handler of busHandlers.get(event) || []) handler(payload);
        },
    },
}));

vi.mock('../state.js', () => ({
    appStore: {
        get: (/** @type {'isTunEnabled' | 'currentOutboundMode' | 'isNetworkUpdating'} */ key) => storeState[key],
        set: (/** @type {'isTunEnabled' | 'currentOutboundMode' | 'isNetworkUpdating'} */ key, /** @type {any} */ value) => {
            storeState[key] = value;
        },
    },
}));

vi.mock('../notifications.js', () => ({
    showConfirmModal: showConfirmModalMock,
    showNotification: showNotificationMock,
}));

vi.mock('../settings-helpers.js', () => ({
    saveSettingChecked: saveSettingCheckedMock,
}));

vi.mock('../prism.js', () => ({
    rebuildWithOverrides: rebuildWithOverridesMock,
}));

vi.mock('./auto-switch.js', () => ({
    queueSmartConfigWrite: queueSmartConfigWriteMock,
}));

import { Bus, Events } from '../events.js';
import { initWebrtcLeakProtection, resetWebrtcLeakProtection } from './webrtc-protection.js';

/** @returns {HTMLInputElement} */
function mountToggle() {
    document.body.innerHTML = '<input type="checkbox" id="webrtc-leak-toggle">';
    return /** @type {HTMLInputElement} */ (document.getElementById('webrtc-leak-toggle'));
}

/** @param {HTMLInputElement} toggle @param {boolean} next */
async function flipToggle(toggle, next) {
    toggle.checked = next;
    await toggle.onchange?.(new Event('change'));
}

function flushAsync() {
    return new Promise((resolve) => setTimeout(resolve, 0));
}

beforeEach(() => {
    vi.clearAllMocks();
    storeState.isTunEnabled = true;
    storeState.currentOutboundMode = 'rule';
    storeState.isNetworkUpdating = false;
    closeAllConnectionsMock.mockResolvedValue(undefined);
    saveSettingCheckedMock.mockResolvedValue(undefined);
    rebuildWithOverridesMock.mockResolvedValue({ status: { hot_reload_success: true } });
});

describe('WebRTC leak protection toggle', () => {
    it('initializes unchecked by default and respects saved true state', () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        expect(toggle.checked).toBe(false);

        initWebrtcLeakProtection(true);
        expect(toggle.checked).toBe(true);
    });

    it('shows the trade-off confirmation dialog on enable and does nothing when cancelled', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(false);

        await flipToggle(toggle, true);

        expect(showConfirmModalMock).toHaveBeenCalledTimes(1);
        const [title, lead, options] = showConfirmModalMock.mock.calls[0];
        expect(title).toBe('webrtcConfirmTitle');
        expect(lead).toBe('webrtcConfirmLead');
        expect(options.points).toHaveLength(3);
        expect(options.points.map((/** @type {{ tone: string }} */ p) => p.tone)).toEqual([
            'success',
            'danger',
            'danger',
        ]);
        expect(toggle.checked).toBe(false);
        expect(saveSettingCheckedMock).not.toHaveBeenCalled();
        expect(rebuildWithOverridesMock).not.toHaveBeenCalled();
    });

    it('saves, rebuilds, sets aria-busy, restores focus, and notifies success when TUN+Rule active', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        toggle.focus();
        showConfirmModalMock.mockResolvedValueOnce(true);

        let busyDuringRebuild = null;
        rebuildWithOverridesMock.mockImplementationOnce(async () => {
            busyDuringRebuild = toggle.getAttribute('aria-busy');
            return { status: { hot_reload_success: true } };
        });

        await flipToggle(toggle, true);

        expect(busyDuringRebuild).toBe('true');
        expect(toggle.getAttribute('aria-busy')).toBeNull();
        expect(document.activeElement).toBe(toggle);
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', true);
        expect(invalidateSettingsCacheMock).toHaveBeenCalledTimes(1);
        expect(rebuildWithOverridesMock).toHaveBeenCalledTimes(1);
        expect(closeAllConnectionsMock).toHaveBeenCalledTimes(1);
        expect(toggle.checked).toBe(true);
        expect(toggle.disabled).toBe(false);
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcEnabled', 'success');
    });

    it('notes TUN/Rule prerequisite in toast and skips connection drain when toggling while TUN is off', async () => {
        storeState.isTunEnabled = false;
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);

        await flipToggle(toggle, true);

        expect(toggle.checked).toBe(true);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcEnabledNeedsTun', 'info');

        // Disabling while TUN is still off should also skip draining active connections.
        await flipToggle(toggle, false);

        expect(toggle.checked).toBe(false);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcDisabled', 'info');
    });

    it('warns and skips connection drain when backend reports no active protection after enable', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            status: { hot_reload_success: true },
            webrtc_protection_active: false,
        });

        await flipToggle(toggle, true);

        expect(toggle.checked).toBe(true);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcSavedNoProxy', 'warning');
    });

    it('marks toggle indeterminate and warns when closing connections fails on immediate or delayed confirmation', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        closeAllConnectionsMock.mockRejectedValueOnce(new Error('controller down'));

        await flipToggle(toggle, true);

        expect(toggle.checked).toBe(true);
        expect(toggle.indeterminate).toBe(true);
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcCloseConnectionsFailed', 'warning');

        // Re-initializing on the same DOM toggle preserves pending uncertainty.
        initWebrtcLeakProtection(true);
        expect(toggle.indeterminate).toBe(true);

        // Delayed confirmation keeps indeterminate if closing connections fails again.
        showNotificationMock.mockClear();
        closeAllConnectionsMock.mockRejectedValueOnce(new Error('still down'));
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        await flushAsync();
        expect(toggle.indeterminate).toBe(true);
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcCloseConnectionsFailed', 'warning');

        // Succeeding clears indeterminate.
        closeAllConnectionsMock.mockResolvedValueOnce(undefined);
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        await flushAsync();
        expect(toggle.indeterminate).toBe(false);
    });

    it('marks toggle indeterminate and reports mismatch when rollback write fails', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockRejectedValueOnce(new Error('reload rejected'));
        saveSettingCheckedMock
            .mockResolvedValueOnce(undefined)
            .mockRejectedValueOnce(new Error('disk full'));

        await flipToggle(toggle, true);

        expect(toggle.checked).toBe(true);
        expect(toggle.indeterminate).toBe(true);
        expect(showNotificationMock).toHaveBeenCalledWith(
            'webrtcEnableFailed: reload rejected\nnotifWebrtcRollbackFailed',
            'error',
        );

        // An unrelated reload (e.g. port edit) must NOT clear rollback mismatch.
        closeAllConnectionsMock.mockClear();
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        await flushAsync();
        expect(toggle.indeterminate).toBe(true);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();

        // Retrying enable while mismatched must NOT short-circuit; a confirmed rebuild recovers cleanly.
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({ status: { hot_reload_success: true } });
        saveSettingCheckedMock.mockResolvedValueOnce(undefined);
        await flipToggle(toggle, true);
        expect(toggle.checked).toBe(true);
        expect(toggle.indeterminate).toBe(false);
    });

    it('preserves indeterminate state if a subsequent toggle fails before reload after an uncertain reload', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            hot_reload_success: false,
            hot_reload_uncertain: true,
            hot_reload_error: 'timeout',
        });

        await flipToggle(toggle, true);
        expect(toggle.indeterminate).toBe(true);

        // Subsequent disable fails and rolls back — indeterminate must stay true
        // because the previous uncertain reload was never confirmed or cleared.
        rebuildWithOverridesMock.mockRejectedValueOnce(new Error('core busy'));
        await flipToggle(toggle, false);
        expect(toggle.checked).toBe(true);
        expect(toggle.indeterminate).toBe(true);
    });

    it('disables immediately without a confirmation dialog', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(true);

        await flipToggle(toggle, false);

        expect(showConfirmModalMock).not.toHaveBeenCalled();
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(rebuildWithOverridesMock).toHaveBeenCalledTimes(1);
        expect(closeAllConnectionsMock).toHaveBeenCalledTimes(1);
        expect(toggle.checked).toBe(false);
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcDisabled', 'info');
    });

    it('rolls back persisted preference and toggle when rebuild rejects', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockRejectedValueOnce(new Error('core busy'));

        await flipToggle(toggle, true);

        expect(saveSettingCheckedMock).toHaveBeenNthCalledWith(1, 'webrtc_leak_protection', true);
        expect(saveSettingCheckedMock).toHaveBeenNthCalledWith(2, 'webrtc_leak_protection', false);
        expect(toggle.checked).toBe(false);
        expect(toggle.disabled).toBe(false);
        expect(showNotificationMock).toHaveBeenCalledWith(
            'webrtcEnableFailed: core busy',
            'error',
        );
    });

    it('marks toggle indeterminate on uncertain reload and clears on confirmed reload', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            hot_reload_success: false,
            hot_reload_uncertain: true,
            hot_reload_error: 'timeout',
        });

        await flipToggle(toggle, true);

        expect(saveSettingCheckedMock).toHaveBeenCalledTimes(1);
        expect(toggle.indeterminate).toBe(true);
        expect(showNotificationMock).toHaveBeenCalledWith('timeout', 'warning');

        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        await flushAsync();
        expect(toggle.indeterminate).toBe(false);
        expect(toggle.checked).toBe(true);
        expect(closeAllConnectionsMock).toHaveBeenCalledTimes(1);
    });

    it('preserves indeterminate state on native click cancellation after an uncertain disable and skips connection close on CORE_RESTARTED', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            hot_reload_success: false,
            hot_reload_uncertain: true,
            hot_reload_error: 'timeout',
        });

        await flipToggle(toggle, false);
        expect(toggle.checked).toBe(false);
        expect(toggle.indeterminate).toBe(true);

        // Native click clears `indeterminate` before firing `change`; cancelling
        // confirmation must restore both `checked` and `indeterminate`.
        showConfirmModalMock.mockResolvedValueOnce(false);
        toggle.click();
        await Promise.resolve();
        await Promise.resolve();
        expect(toggle.checked).toBe(false);
        expect(toggle.indeterminate).toBe(true);

        closeAllConnectionsMock.mockClear();
        Bus.emit(Events.CORE_RESTARTED);
        expect(toggle.indeterminate).toBe(false);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();
    });

    it('throws without rolling back persisted setting when silent reset hits uncertain reload', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            hot_reload_success: false,
            hot_reload_uncertain: true,
            hot_reload_error: 'reload uncertain',
        });

        await expect(resetWebrtcLeakProtection()).rejects.toThrow('reload uncertain');
        expect(saveSettingCheckedMock).toHaveBeenCalledTimes(1);
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(toggle.indeterminate).toBe(true);
    });

    it('propagates close-connection and runtime-restore failures during silent reset without rolling back', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(true);
        closeAllConnectionsMock.mockRejectedValueOnce(new Error('close failed'));

        await expect(resetWebrtcLeakProtection()).rejects.toThrow('notifWebrtcCloseConnectionsFailed');
        expect(saveSettingCheckedMock).toHaveBeenCalledTimes(1);
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(toggle.indeterminate).toBe(true);

        vi.clearAllMocks();
        closeAllConnectionsMock.mockResolvedValue(undefined);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            core_reload_confirmed: true,
            runtime_restore_success: false,
        });
        initWebrtcLeakProtection(true);

        await expect(resetWebrtcLeakProtection()).rejects.toThrow('dnsRestoreFailed');
        expect(saveSettingCheckedMock).toHaveBeenCalledTimes(1);
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(toggle.indeterminate).toBe(true);
    });

    it('serializes and ignores stale delayed connection drain from an older operation generation', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        closeAllConnectionsMock.mockRejectedValueOnce(new Error('transient'));
        await flipToggle(toggle, true);
        expect(toggle.indeterminate).toBe(true);

        // Start a newer disable operation whose rebuild is still pending, then
        // deliver a delayed CONFIG_UPDATED while it is in flight.
        /** @type {() => void} */
        let markRebuildStarted = () => {};
        const rebuildStarted = new Promise((resolve) => { markRebuildStarted = () => resolve(undefined); });
        /** @type {(val: any) => void} */
        let resolveDisableRebuild = () => {};
        rebuildWithOverridesMock.mockImplementationOnce(
            () => {
                markRebuildStarted();
                return new Promise((resolve) => { resolveDisableRebuild = resolve; });
            },
        );
        closeAllConnectionsMock.mockClear();
        const disablePromise = flipToggle(toggle, false);
        await rebuildStarted;
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });

        // Resolve the newer disable as uncertain; the queued stale CONFIG_UPDATED
        // drain must neither call closeAllConnections nor clear indeterminate.
        resolveDisableRebuild({
            hot_reload_success: false,
            hot_reload_uncertain: true,
            hot_reload_error: 'timeout',
        });
        await disablePromise;
        await flushAsync();
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();
        expect(toggle.indeterminate).toBe(true);
    });

    it('keeps saved state when core is stopped and reload was not sent', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({ status: { hot_reload_success: false } });

        await flipToggle(toggle, true);

        expect(saveSettingCheckedMock).toHaveBeenCalledTimes(1);
        expect(toggle.checked).toBe(true);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcSaved', 'info');
    });

    it('resets without rebuilding when already off, and rebuilds when previously on', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        await resetWebrtcLeakProtection();
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(rebuildWithOverridesMock).not.toHaveBeenCalled();

        vi.clearAllMocks();
        rebuildWithOverridesMock.mockResolvedValue({ status: { hot_reload_success: true } });
        initWebrtcLeakProtection(true);
        await resetWebrtcLeakProtection();
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(rebuildWithOverridesMock).toHaveBeenCalledTimes(1);
        expect(toggle.checked).toBe(false);
    });

    it('persists false and defers reset rebuild when global overrides failed to save, while allowing no-op reset when already off', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(true);
        await expect(resetWebrtcLeakProtection({ allowRebuild: false })).rejects.toThrow(
            'Deferred WebRTC reset rebuild',
        );
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(rebuildWithOverridesMock).not.toHaveBeenCalled();
        expect(toggle.checked).toBe(false);
        expect(toggle.indeterminate).toBe(true);

        // Subsequent core restart (e.g. disabling TUN) clears the deferred mismatch.
        Bus.emit(Events.CORE_RESTARTED);
        expect(toggle.indeterminate).toBe(false);

        // If the user instead re-enables before any restart and the rebuild reports
        // inactive, existing connections must still be drained because the deferred
        // reset left old STUN rules running on the core.
        vi.clearAllMocks();
        const toggle2 = mountToggle();
        initWebrtcLeakProtection(true);
        await expect(resetWebrtcLeakProtection({ allowRebuild: false })).rejects.toThrow(
            'Deferred WebRTC reset rebuild',
        );
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            status: { hot_reload_success: true },
            webrtc_protection_active: false,
        });
        await flipToggle(toggle2, true);
        expect(closeAllConnectionsMock).toHaveBeenCalledTimes(1);

        vi.clearAllMocks();
        mountToggle();
        initWebrtcLeakProtection(false);
        await resetWebrtcLeakProtection({ allowRebuild: false });
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(rebuildWithOverridesMock).not.toHaveBeenCalled();
    });

    it('ignores a stale enable confirmation that resolves after resetWebrtcLeakProtection', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);

        /** @type {(v: boolean) => void} */
        let resolveConfirm = () => {};
        showConfirmModalMock.mockImplementationOnce(
            () => new Promise((resolve) => { resolveConfirm = resolve; }),
        );
        const enablePromise = flipToggle(toggle, true);
        await resetWebrtcLeakProtection();
        resolveConfirm(true);
        await enablePromise;

        expect(saveSettingCheckedMock).toHaveBeenCalledTimes(1);
        expect(saveSettingCheckedMock).toHaveBeenCalledWith('webrtc_leak_protection', false);
        expect(rebuildWithOverridesMock).not.toHaveBeenCalled();
        expect(toggle.checked).toBe(false);
    });

    it('does not re-drain connections on unrelated CONFIG_UPDATED after silent DNS restore failure', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            hot_reload_success: false,
            core_reload_confirmed: true,
            runtime_restore_success: false,
        });

        await expect(resetWebrtcLeakProtection()).rejects.toThrow('dnsRestoreFailed');
        expect(closeAllConnectionsMock).toHaveBeenCalledTimes(1);
        expect(toggle.indeterminate).toBe(true);

        closeAllConnectionsMock.mockClear();
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        await flushAsync();
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();
        expect(toggle.indeterminate).toBe(true);
    });

    it('skips connection drain when disabling never-active protection, unless config updated in between', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockImplementationOnce(async () => {
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
            return { status: { hot_reload_success: true }, webrtc_protection_active: false };
        });

        await flipToggle(toggle, true);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();

        // Immediate disable on the same inactive profile skips draining.
        rebuildWithOverridesMock.mockImplementationOnce(async () => {
            Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
            return { status: { hot_reload_success: true }, webrtc_protection_active: false };
        });
        await flipToggle(toggle, false);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();

        // Re-enable inactive, then simulate an external profile reload before disabling:
        // disabling must drain because the new profile may have activated STUN rules.
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            status: { hot_reload_success: true },
            webrtc_protection_active: false,
        });
        await flipToggle(toggle, true);
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        rebuildWithOverridesMock.mockResolvedValueOnce({
            status: { hot_reload_success: true },
            webrtc_protection_active: false,
        });
        await flipToggle(toggle, false);
        expect(closeAllConnectionsMock).toHaveBeenCalledTimes(1);

        // Failed drain on disable must still retry on an inactive re-enable
        // instead of clearing the pending uncertainty without closing connections.
        vi.clearAllMocks();
        const toggle3 = mountToggle();
        initWebrtcLeakProtection(true);
        closeAllConnectionsMock.mockRejectedValueOnce(new Error('transient close error'));
        await flipToggle(toggle3, false);
        expect(toggle3.indeterminate).toBe(true);

        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            status: { hot_reload_success: true },
            webrtc_protection_active: false,
        });
        closeAllConnectionsMock.mockResolvedValueOnce(undefined);
        await flipToggle(toggle3, true);
        expect(closeAllConnectionsMock).toHaveBeenCalledTimes(2);
        expect(toggle3.indeterminate).toBe(false);
    });

    it('rejects toggle while isNetworkUpdating is held, skips drain if core restarted mid-rebuild, and preserves moved focus', async () => {
        const toggle = mountToggle();
        const other = document.createElement('button');
        document.body.appendChild(other);
        initWebrtcLeakProtection(true);

        // Concurrent network operation blocks WebRTC mutation.
        storeState.isNetworkUpdating = true;
        await flipToggle(toggle, false);
        expect(toggle.checked).toBe(true);
        expect(saveSettingCheckedMock).not.toHaveBeenCalled();
        expect(showNotificationMock).toHaveBeenCalledWith('updNetworkBusy', 'warning');

        // Core restart mid-rebuild skips closing connections on the successor core,
        // and moving focus to another control prevents focus stealing.
        storeState.isNetworkUpdating = false;
        vi.clearAllMocks();
        toggle.focus();
        rebuildWithOverridesMock.mockImplementationOnce(async () => {
            other.focus();
            Bus.emit(Events.CORE_RESTARTED);
            return { status: { hot_reload_success: true } };
        });
        await flipToggle(toggle, false);
        expect(storeState.isNetworkUpdating).toBe(false);
        expect(closeAllConnectionsMock).not.toHaveBeenCalled();
        expect(document.activeElement).toBe(other);
    });

    it('keeps failed connection close pending across mode switch until close succeeds', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        closeAllConnectionsMock.mockRejectedValueOnce(new Error('transient'));
        await flipToggle(toggle, true);
        expect(toggle.indeterminate).toBe(true);

        // Switching to Global must not let CONFIG_UPDATED clear indeterminate without closing connections.
        storeState.currentOutboundMode = 'global';
        closeAllConnectionsMock.mockRejectedValueOnce(new Error('still failing'));
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        await flushAsync();
        expect(toggle.indeterminate).toBe(true);

        closeAllConnectionsMock.mockResolvedValueOnce(undefined);
        Bus.emit(Events.CONFIG_UPDATED, { reloaded: true });
        await flushAsync();
        expect(toggle.indeterminate).toBe(false);
    });

    it('handles status-nested hot_reload_uncertain and ignores stale close rejection after CORE_RESTARTED', async () => {
        const toggle = mountToggle();
        initWebrtcLeakProtection(false);
        showConfirmModalMock.mockResolvedValueOnce(true);
        rebuildWithOverridesMock.mockResolvedValueOnce({
            status: {
                hot_reload_success: false,
                hot_reload_uncertain: true,
                hot_reload_error: 'nested timeout',
            },
        });
        await flipToggle(toggle, true);
        expect(toggle.indeterminate).toBe(true);
        expect(showNotificationMock).toHaveBeenCalledWith('nested timeout', 'warning');

        // Stale closeAllConnections rejection after core restart must not mark replacement core uncertain.
        vi.clearAllMocks();
        initWebrtcLeakProtection(true);
        closeAllConnectionsMock.mockImplementationOnce(async () => {
            Bus.emit(Events.CORE_RESTARTED);
            throw new Error('old core gone');
        });
        await flipToggle(toggle, false);
        expect(toggle.indeterminate).toBe(false);
        expect(showNotificationMock).toHaveBeenCalledWith('notifWebrtcDisabled', 'info');
    });
});
