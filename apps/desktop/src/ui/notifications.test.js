import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';

vi.mock('../utils/frontend-log.js', () => ({ forwardToBackend: vi.fn() }));

// Same pattern as ui-polish.test.js: setLanguage -> applyTranslations calls
// the Tauri invoke bridge, which does not exist under happy-dom. Without
// this mock every setLanguage call (including afterEach) throws
// "[API] Tauri IPC not available" and fails the whole frontend suite.
vi.mock('../api.js', () => ({
    invoke: vi.fn().mockResolvedValue({}),
    isIpcAvailable: vi.fn().mockReturnValue(true),
}));

const { showNotification, showModal } = await import('./notifications.js');
const { setLanguage } = await import('../i18n.js');

describe('showNotification capacity', () => {
    beforeEach(() => {
        document.body.innerHTML = '<div id="notif-container"></div>';
    });

    afterEach(() => setLanguage('en'));

    const types = () => [...document.getElementById('notif-container').children].map((el) => /** @type {HTMLElement} */ (el).dataset.type);

    it('drops a routine toast instead of evicting an error when full of errors', () => {
        for (let i = 0; i < 5; i++) showNotification(`e${i}`, 'error');
        showNotification('saved', 'success');
        expect(types()).toEqual(['error', 'error', 'error', 'error', 'error']);
    });

    it('evicts the least important toast for a more important one', () => {
        for (let i = 0; i < 5; i++) showNotification(`s${i}`, 'success');
        showNotification('broken', 'error');
        const list = types();
        expect(list).toHaveLength(5);
        expect(list[0]).toBe('error');
    });

    it('adds aria-label and title attributes to sticky notification close button', () => {
        showNotification('Sticky error message', 'error');
        const closeBtn = document.querySelector('.toast-close');
        expect(closeBtn).not.toBeNull();
        expect(closeBtn?.querySelector('svg[aria-hidden="true"] path')).not.toBeNull();
        expect(closeBtn?.textContent).toBe('');
        expect(closeBtn?.getAttribute('aria-label')).toBe('Dismiss');
        expect(closeBtn?.getAttribute('title')).toBe('Dismiss');
        expect(closeBtn?.dataset.i18nTitle).toBe('dismiss');
        expect(closeBtn?.dataset.i18nAriaLabel).toBe('dismiss');
        // The existing button must follow language switches, not just carry
        // the initial English values.
        setLanguage('zh');
        expect(closeBtn?.getAttribute('aria-label')).toBe('关闭');
        expect(closeBtn?.getAttribute('title')).toBe('关闭');
    });
});

describe('showModal exit', () => {
    it('stays closed when Enter submits before its first frame', async () => {
        vi.useFakeTimers();
        try {
            document.body.innerHTML = `<div id="modal-bg" class="hidden opacity-0"><div id="modal-container">
                <h3 id="modal-title"></h3><div id="modal-content-area"></div><button id="modal-cancel"></button><button id="modal-confirm"></button>
            </div></div>`;
            const bg = /** @type {HTMLElement} */ (document.getElementById('modal-bg'));
            const opener = document.createElement('button');
            document.body.appendChild(opener);
            opener.focus();
            const result = showModal('Rename', 'Name', 'abc');
            const input = /** @type {HTMLInputElement} */ (document.getElementById('modal-input'));
            expect(input).not.toBeNull();
            input.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
            await vi.advanceTimersByTimeAsync(20);
            // The entrance frame must not bring the fading dialog back.
            expect(bg.classList.contains('opacity-0')).toBe(true);
            // Focus leaves the inert field for the control that opened it.
            expect(document.activeElement).toBe(opener);
            await vi.advanceTimersByTimeAsync(300);
            await expect(result).resolves.toBe('abc');
            expect(bg.classList.contains('hidden')).toBe(true);
        } finally {
            vi.useRealTimers();
        }
    });

    it('takes the dialog out of reach while it fades, and back in when reopened', async () => {
        vi.useFakeTimers();
        try {
            document.body.innerHTML = `<div id="modal-bg" class="hidden opacity-0"><div id="modal-container">
                <h3 id="modal-title"></h3><div id="modal-content-area"></div><button id="modal-cancel"></button><button id="modal-confirm"></button>
            </div></div>`;
            const container = /** @type {HTMLElement} */ (document.getElementById('modal-container'));
            /** @type {(v: null) => void} */
            let closeFn = () => {};
            const first = showModal('Import', '', '', true, '<button id="go">Go</button>', (_area, close) => { closeFn = close; });
            await vi.advanceTimersByTimeAsync(20);
            expect(container.inert).toBe(false);
            closeFn(null);
            // Backdrop / Escape close: the custom content cannot be used during the fade.
            expect(container.inert).toBe(true);
            await vi.advanceTimersByTimeAsync(300);
            await first;
            void showModal('Again');
            expect(container.inert).toBe(false);
            expect(container.classList.contains('is-leaving')).toBe(false);
        } finally {
            vi.useRealTimers();
        }
    });

});
