// @ts-check
import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('./notifications.js', () => ({ showModalWhenFree: vi.fn() }));

import { showModalWhenFree as showModal } from './notifications.js';
import { chooseWindowsTunPrivilege, INSTALLABLE_SERVICE_STATES } from './tun-privilege.js';
import { translations } from '../i18n.js';

const mModal = /** @type {import('vitest').Mock} */ (/** @type {unknown} */ (showModal));
const t = /** @type {Record<string, string>} */ (/** @type {unknown} */ (translations.en));

/**
 * Show the dialog for real content and click `buttonId` in it (or nothing).
 * @param {string | null} buttonId
 * @param {{ outdated?: boolean }} [options]
 */
async function choose(buttonId, options) {
    /** @type {HTMLElement | null} */
    let shown = null;
    mModal.mockImplementation((_title, _placeholder, _value, isCustom, _html, onReady) => new Promise((resolve) => {
        expect(isCustom).toBe(true);
        const content = document.createElement('div');
        document.body.replaceChildren(content);
        onReady(content, resolve);
        shown = content;
        if (buttonId) /** @type {HTMLButtonElement} */ (content.querySelector(`#${buttonId}`)).click();
        else resolve(null);
    }));
    const result = await chooseWindowsTunPrivilege(t, options);
    return { result, content: /** @type {HTMLElement} */ (/** @type {unknown} */ (shown)) };
}

beforeEach(() => vi.clearAllMocks());

describe('the Windows TUN privilege choice', () => {
    it('recommends installing the service and offers the relaunch and cancel', async () => {
        const { result, content } = await choose('tun-choice-service');
        expect(result).toBe('service');
        expect(mModal).toHaveBeenCalledWith(t.tunWindowsChoiceTitle, '', '', true, '', expect.any(Function));
        expect(content.textContent).toContain(t.tunWindowsChoicePrompt);
        expect(content.textContent).toContain(t.tunServiceInstallHint);
        const buttons = [...content.querySelectorAll('button')].map((b) => b.textContent);
        expect(buttons).toEqual([t.cancel, t.tunRestartAsAdmin, t.tunServiceInstall]);
        // The recommended action is the primary one.
        expect(content.querySelector('#tun-choice-service')?.className).toBe('btn-primary');
    });

    it('returns the relaunch when chosen', async () => {
        expect((await choose('tun-choice-relaunch')).result).toBe('relaunch');
    });

    it('returns nothing when cancelled or dismissed', async () => {
        expect((await choose('tun-choice-cancel')).result).toBeNull();
        expect((await choose(null)).result).toBeNull();
    });

    it('returns nothing when another dialog kept this one from opening', async () => {
        mModal.mockResolvedValue(null);
        expect(await chooseWindowsTunPrivilege(t)).toBeNull();
    });

    it('speaks of an update for an outdated service', async () => {
        const { content } = await choose('tun-choice-service', { outdated: true });
        expect(content.textContent).toContain(t.tunServiceUpdateHint);
        expect(content.querySelector('#tun-choice-service')?.textContent).toBe(t.tunServiceUpdate);
    });

    it('offers the install for every state an install fixes, and only those', () => {
        expect([...INSTALLABLE_SERVICE_STATES].sort()).toEqual(['not_authorized', 'not_installed', 'outdated', 'unavailable']);
        expect(INSTALLABLE_SERVICE_STATES.has('ready')).toBe(false);
        expect(INSTALLABLE_SERVICE_STATES.has('unsupported')).toBe(false);
    });
});
