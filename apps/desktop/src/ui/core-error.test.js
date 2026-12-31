import { describe, it, expect, vi, beforeEach } from 'vitest';

const state = { isSysProxyEnabled: false, noSubscription: false };
vi.mock('../api.js', () => ({ readCoreLog: vi.fn() }));
vi.mock('../i18n.js', () => ({ t: (/** @type {string} */ key) => key }));
vi.mock('./state.js', () => ({ appStore: { get: (/** @type {string} */ key) => /** @type {any} */ (state)[key] } }));

const { showCoreStartError, hideCoreStartError, relocateCoreStartError, startupDecision } = await import('./core-error.js');

describe('core startup banner', () => {
    beforeEach(() => {
        hideCoreStartError();
        state.isSysProxyEnabled = false;
        document.body.innerHTML = '<main id="app-main-container"><section data-page="home"><button id="home-control">Home</button></section><section data-page="console"></section></main><span id="proxy-status-text"></span>';
    });

    it('keeps a blocked startup frozen until the host confirms and persists release', async () => {
        const release = vi.fn().mockResolvedValueOnce(false).mockRejectedValueOnce(new Error('private')).mockResolvedValueOnce(true);
        const resumed = vi.fn();
        const done = showCoreStartError('KERNEL_PROTECTION_UNAVAILABLE', release).then(resumed);
        const card = document.getElementById('core-error-state');
        expect(card?.textContent).toContain('kernelProtectionBlocked');
        expect(card?.textContent).not.toContain('KERNEL_PROTECTION_UNAVAILABLE');
        const action = /** @type {HTMLButtonElement} */ (card?.querySelector('.is-secondary'));
        expect(action.textContent).toBe('kernelProtectionRelease');
        action.click();
        action.click();
        expect(release).toHaveBeenCalledOnce();
        await vi.waitFor(() => expect(action.disabled).toBe(false));
        action.click();
        await vi.waitFor(() => expect(action.disabled).toBe(false));
        expect(card?.textContent).not.toContain('private');
        expect(resumed).not.toHaveBeenCalled();
        action.click();
        await done;
        expect(resumed).toHaveBeenCalledOnce();
    });

    it.each(['KERNEL_TUN_CHOICE_REQUIRED', 'missing executable'])('offers guard release first for %s', async message => {
        const release = vi.fn().mockResolvedValueOnce(false).mockResolvedValueOnce(true);
        const done = showCoreStartError(message, release, true);
        const action = /** @type {HTMLButtonElement} */ (document.querySelector('.core-error-actions .is-secondary'));
        expect(action.textContent).toBe('kernelProtectionRelease');
        action.click();
        await vi.waitFor(() => expect(action.disabled).toBe(false));
        action.click();
        await done;
        expect(release).toHaveBeenCalledTimes(2);
    });

    it.each(['KERNEL_FEDERATION_HELPER_REQUIRED', 'KERNEL_FEDERATION_PROFILE_UNSUPPORTED'])('mounts repair before retrying %s', async message => {
        expect(startupDecision(message)).toBe(true);
        const dispose = vi.fn();
        const repair = vi.fn(() => dispose);
        const done = showCoreStartError(message, undefined, false, repair);
        expect(repair).toHaveBeenCalledOnce();
        expect(document.body.textContent).not.toContain(message);
        /** @type {HTMLButtonElement} */ (document.querySelector('.core-error-actions .btn-accent')).click();
        await done;
        expect(dispose).toHaveBeenCalledOnce();
    });

    it('keeps the saved TUN choice until the host confirms ordinary mode', async () => {
        const accept = vi.fn().mockResolvedValueOnce(false).mockResolvedValueOnce(true);
        const resumed = vi.fn();
        const done = showCoreStartError('KERNEL_TUN_CHOICE_REQUIRED', accept).then(resumed);
        const card = document.getElementById('core-error-state');
        expect(card?.textContent).toContain('kernelTunChoice');
        const action = /** @type {HTMLButtonElement} */ (card?.querySelector('.is-secondary'));
        expect(action.textContent).toBe('kernelTunOff');
        action.click();
        await vi.waitFor(() => expect(action.disabled).toBe(false));
        expect(resumed).not.toHaveBeenCalled();
        action.click();
        await done;
        expect(resumed).toHaveBeenCalledOnce();
    });

    it.each([
        ['KERNEL_PUBLICATION_BLOCKED', 'kernelPublicationBlocked'],
        ['KERNEL_TUN_AUTH_REQUIRED', 'kernelTunRecovery'],
        ['KERNEL_TUN_CHOICE_REQUIRED', 'kernelTunChoice'],
    ])('retries %s without changing protection or showing a raw code', async (code, text) => {
        const release = vi.fn();
        const retry = showCoreStartError(code, release);
        const card = document.getElementById('core-error-state');
        expect(card?.textContent).toContain(text);
        expect(card?.textContent).not.toContain(code);
        const button = /** @type {HTMLButtonElement} */ (card?.querySelector('.btn-accent'));
        if (code === 'KERNEL_TUN_AUTH_REQUIRED') expect(button.textContent).toContain('kernelAuthorizeTun');
        button.click();
        await retry;
        expect(release).not.toHaveBeenCalled();
    });

    it('makes a lazily created console inert while leaving its retry action accessible', async () => {
        const home = /** @type {HTMLElement} */ (document.querySelector('[data-page="home"]'));
        vi.spyOn(home, 'getClientRects').mockReturnValue(/** @type {any} */ ([{}]));
        const retry = showCoreStartError('start failed');
        /** @type {HTMLButtonElement} */ (document.querySelector('.core-error-actions .is-secondary')).click();
        expect(document.getElementById('core-error-state')?.classList.contains('has-log')).toBe(true);
        home.getClientRects = () => /** @type {any} */ ([]);
        const consolePage = /** @type {HTMLElement} */ (document.querySelector('[data-page="console"]'));
        relocateCoreStartError();
        expect(consolePage.hasAttribute('inert')).toBe(true);
        expect(document.getElementById('core-error-state')?.closest('[inert]')).toBeNull();
        consolePage.innerHTML = '<div class="dz-content"><button id="console-control">Console</button><div id="already-inert" inert></div></div>';
        const content = /** @type {HTMLElement} */ (consolePage.firstElementChild);
        vi.spyOn(content, 'getClientRects').mockReturnValue(/** @type {any} */ ([{}]));
        const retryButton = /** @type {HTMLButtonElement} */ (document.querySelector('.core-error-retry:not(.is-secondary)'));
        retryButton.focus();
        relocateCoreStartError();
        expect(consolePage.hasAttribute('inert')).toBe(false);
        expect(document.activeElement).toBe(retryButton);
        expect(content.firstElementChild).toBe(document.getElementById('core-error-state'));
        expect(content.firstElementChild?.classList.contains('is-banner')).toBe(true);
        expect(document.getElementById('core-error-state')?.classList.contains('has-log')).toBe(true);
        expect(document.getElementById('console-control')?.hasAttribute('inert')).toBe(true);
        expect(document.getElementById('core-error-state')?.closest('[inert]')).toBeNull();
        /** @type {HTMLButtonElement} */ (document.querySelector('.core-error-retry:not(.is-secondary)')).click();
        await retry;
        hideCoreStartError();
        expect(document.getElementById('console-control')?.hasAttribute('inert')).toBe(false);
        expect(document.getElementById('already-inert')?.hasAttribute('inert')).toBe(true);
    });

    it('restores the active system proxy label after retry succeeds', () => {
        state.isSysProxyEnabled = true;
        document.body.insertAdjacentHTML('beforeend', '<span id="dz-node-lat" class="is-text">Timeout</span><span id="dz-node-lat-badge">Fast</span>');
        void showCoreStartError('start failed');
        expect(document.getElementById('dz-node-lat-badge')?.hidden).toBe(true);
        expect(document.getElementById('dz-node-lat-badge')?.textContent).toBe('');
        expect(document.getElementById('dz-node-lat')?.classList.contains('is-text')).toBe(false);
        hideCoreStartError();
        const status = document.getElementById('proxy-status-text');
        expect(status?.textContent).toBe('stateOn');
        expect(status?.dataset.i18n).toBe('stateOn');
    });

    it('reveals the relocated Console banner without taking focus from navigation', () => {
        const home = document.querySelector('[data-page="home"]');
        vi.spyOn(home, 'getClientRects').mockReturnValue([{}]);
        void showCoreStartError('start failed');
        const card = document.getElementById('core-error-state');
        const scroll = vi.fn();
        Object.defineProperty(card, 'scrollIntoView', { configurable: true, value: scroll });
        home.getClientRects = () => [];
        const consolePage = document.querySelector('[data-page="console"]');
        consolePage.innerHTML = '<div class="dz-content"><button>Console</button></div>';
        const content = consolePage.firstElementChild;
        vi.spyOn(content, 'getClientRects').mockReturnValue([{}]);
        const navigation = document.createElement('button');
        document.body.appendChild(navigation);
        navigation.focus();
        try {
            relocateCoreStartError();
            expect(content.firstElementChild).toBe(card);
            expect(scroll).toHaveBeenCalledExactlyOnceWith({ block: 'nearest' });
            expect(document.activeElement).toBe(navigation);
        } finally { hideCoreStartError(); }
    });
});
