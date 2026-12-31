// @vitest-environment happy-dom
import { describe, it, expect, vi, beforeEach } from 'vitest';

/** @type {Record<string, any>} */
const responses = {};
const invoke = vi.fn(async (/** @type {string} */ cmd) => {
    const r = responses[cmd];
    if (r instanceof Error) throw r;
    return typeof r === 'function' ? r() : r;
});
let windowVisible = true;
vi.mock('../api.js', () => ({
    invoke: (/** @type {string} */ cmd, /** @type {any} */ args) => invoke(cmd, args),
    listen: vi.fn(async () => () => {}),
    openUrl: vi.fn(async () => {}),
    getCurrentWindow: () => ({ isVisible: async () => windowVisible }),
}));
vi.mock('./notifications.js', () => ({ showNotification: vi.fn() }));

const {
    pickText, noticeLink, parseNotices, noticeApplies, selectNotices,
    checkNotices, startNotices, initNoticesToggle, _resetNoticesForTests,
    FIRST_CHECK_MS, CHECK_INTERVAL_MS,
} = await import('./notices.js');
const { appStore } = await import('./state.js');
const { openUrl } = await import('../api.js');

const flush = () => new Promise((r) => setTimeout(r, 0));
const calls = (/** @type {string} */ cmd) => invoke.mock.calls.filter((c) => c[0] === cmd).length;
const dialogs = () => document.querySelectorAll('#notice-dialog').length;
const click = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id)).click();

/** @param {any[]} notices */
const doc = (notices) => JSON.stringify({ schema: 1, issued_at: '2026-12-31T00:00:00Z', notices });
/** @param {string} id @param {Record<string, any>} [extra] */
const notice = (id, extra = {}) => ({
    id, severity: 'warning',
    title: { en: `Title ${id}`, zh: `标题 ${id}` },
    body: { en: `Body **${id}**` },
    ...extra,
});
/** @param {any[]} notices @param {Record<string, any>} [extra] */
const payload = (notices, extra = {}) => ({ document: doc(notices), official_build: true, install: 'installer', platform: 'windows', ...extra });

const env = { version: '1.2.0', platform: 'windows', install: 'installer', official: true, now: Date.parse('2026-12-31T00:00:00Z') };

beforeEach(() => {
    _resetNoticesForTests();
    document.body.innerHTML = '';
    localStorage.clear();
    invoke.mockClear();
    vi.mocked(openUrl).mockClear();
    windowVisible = true;
    appStore.set('currentLang', 'en');
    for (const k of Object.keys(responses)) delete responses[k];
    Object.assign(responses, {
        get_settings: {},
        fetch_notices: payload([]),
        get_app_version: '1.2.0',
    });
});

describe('pickText', () => {
    const map = { en: 'Hello', zh: '你好', ja: '' };
    it('takes the current language, then its base, then English, then the first', () => {
        expect(pickText(map, 'zh')).toBe('你好');
        expect(pickText(map, 'zh-TW')).toBe('你好');
        expect(pickText(map, 'ja')).toBe('Hello');
        expect(pickText(map, 'ko')).toBe('Hello');
        expect(pickText({ fr: 'Bonjour', de: 'Hallo' }, 'ko')).toBe('Bonjour');
    });
    it('gives nothing for a missing or empty map', () => {
        expect(pickText(undefined, 'en')).toBe('');
        expect(pickText('text', 'en')).toBe('');
        expect(pickText({}, 'en')).toBe('');
    });
});

describe('noticeLink', () => {
    it('allows only the project GitHub account over https', () => {
        expect(noticeLink('https://github.com/Juwan-Hwang/Zephyr/releases')).toBe('https://github.com/Juwan-Hwang/Zephyr/releases');
        expect(noticeLink('https://github.com/someone-else/x')).toBe('');
        expect(noticeLink('http://github.com/Juwan-Hwang/Zephyr')).toBe('');
        expect(noticeLink('https://github.com/Juwan-Hwang.evil.com/')).toBe('');
        expect(noticeLink('https://github.com/Juwan-Hwang/../someone-else/x')).toBe('');
        expect(noticeLink('https://github.com/Juwan-Hwang/%2e%2e/someone-else/x')).toBe('');
        expect(noticeLink(undefined)).toBe('');
    });
});

describe('parseNotices', () => {
    it('keeps only well-formed notices', () => {
        const list = parseNotices(doc([
            notice('a'),
            { id: '', severity: 'info', title: { en: 'x' } },
            { id: 'b', severity: 'urgent', title: { en: 'x' } },
            { id: 'c', severity: 'info', title: {} },
            null,
        ]));
        expect(list.map((n) => n.id)).toEqual(['a']);
    });
    it('reads nothing from an unknown schema or bad JSON', () => {
        expect(parseNotices(JSON.stringify({ schema: 2, notices: [notice('a')] }))).toEqual([]);
        expect(parseNotices('{')).toEqual([]);
        expect(parseNotices(JSON.stringify({ schema: 1 }))).toEqual([]);
    });
});

describe('noticeApplies', () => {
    it('applies to everyone when no field narrows it', () => {
        expect(noticeApplies(/** @type {any} */ (notice('a')), env)).toBe(true);
    });
    it('filters by version range', () => {
        expect(noticeApplies(/** @type {any} */ (notice('a', { versions: '>=1.0.0 <1.2.1' })), env)).toBe(true);
        expect(noticeApplies(/** @type {any} */ (notice('a', { versions: '>=1.2.1' })), env)).toBe(false);
        expect(noticeApplies(/** @type {any} */ (notice('a', { versions: '*' })), env)).toBe(true);
    });
    it('filters by platform', () => {
        expect(noticeApplies(/** @type {any} */ (notice('a', { platforms: ['windows', 'linux'] })), env)).toBe(true);
        expect(noticeApplies(/** @type {any} */ (notice('a', { platforms: ['macos'] })), env)).toBe(false);
        expect(noticeApplies(/** @type {any} */ (notice('a', { platforms: 'windows' })), env)).toBe(false);
    });
    it('filters by install kind', () => {
        expect(noticeApplies(/** @type {any} */ (notice('a', { install: ['installer'] })), env)).toBe(true);
        expect(noticeApplies(/** @type {any} */ (notice('a', { install: ['portable', 'flatpak'] })), env)).toBe(false);
        expect(noticeApplies(/** @type {any} */ (notice('a', { install: ['flatpak'] })), { ...env, install: 'flatpak' })).toBe(true);
    });
    it('filters by build', () => {
        const unofficial = { ...env, official: false };
        expect(noticeApplies(/** @type {any} */ (notice('a', { build: 'official' })), env)).toBe(true);
        expect(noticeApplies(/** @type {any} */ (notice('a', { build: 'official' })), unofficial)).toBe(false);
        expect(noticeApplies(/** @type {any} */ (notice('a', { build: 'unofficial' })), unofficial)).toBe(true);
        expect(noticeApplies(/** @type {any} */ (notice('a', { build: 'unofficial' })), env)).toBe(false);
        expect(noticeApplies(/** @type {any} */ (notice('a', { build: 'any' })), unofficial)).toBe(true);
        expect(noticeApplies(/** @type {any} */ (notice('a', { build: 'something' })), env)).toBe(false);
    });
    it('filters by time window', () => {
        expect(noticeApplies(/** @type {any} */ (notice('a', { starts_at: '2026-12-30T00:00:00Z', expires_at: '2027-01-01T00:00:00Z' })), env)).toBe(true);
        expect(noticeApplies(/** @type {any} */ (notice('a', { starts_at: '2027-01-01T00:00:00Z' })), env)).toBe(false);
        expect(noticeApplies(/** @type {any} */ (notice('a', { expires_at: '2026-12-31T00:00:00Z' })), env)).toBe(false);
        expect(noticeApplies(/** @type {any} */ (notice('a', { expires_at: 'soon' })), env)).toBe(false);
    });
});

describe('selectNotices', () => {
    it('uses the payload platform, install and build, and skips acknowledged ids', () => {
        localStorage.setItem('zephyr.noticesRead', JSON.stringify(['seen']));
        const p = payload([notice('seen'), notice('mac', { platforms: ['macos'] }), notice('custom', { build: 'unofficial' }), notice('new')]);
        expect(selectNotices(/** @type {any} */ (p), '1.2.0', env.now).map((n) => n.id)).toEqual(['new']);
        const q = payload([notice('custom', { build: 'unofficial' })], { official_build: false, platform: 'macos' });
        expect(selectNotices(/** @type {any} */ (q), '1.2.0', env.now).map((n) => n.id)).toEqual(['custom']);
    });
});

describe('checkNotices', () => {
    it('renders nothing when there are no notices', async () => {
        await checkNotices();
        expect(calls('fetch_notices')).toBe(1);
        expect(dialogs()).toBe(0);
        expect(document.body.children.length).toBe(0);
        expect(document.body.style.overflow).toBe('');
    });

    it('renders nothing when every notice was already acknowledged', async () => {
        localStorage.setItem('zephyr.noticesRead', JSON.stringify(['a']));
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(document.body.children.length).toBe(0);
    });

    it('does not fetch while the setting is off', async () => {
        responses.get_settings = { notices_enabled: false };
        await checkNotices();
        expect(calls('fetch_notices')).toBe(0);
        expect(dialogs()).toBe(0);
    });

    it('stays quiet when the fetch or verification fails', async () => {
        responses.fetch_notices = new Error('Minisign signature verification failed');
        await checkNotices();
        expect(document.body.children.length).toBe(0);
    });

    it('shows a notice in the current language and marks it read on Got it', async () => {
        appStore.set('currentLang', 'zh');
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(1);
        const dlg = /** @type {HTMLElement} */ (document.getElementById('notice-dialog'));
        expect(dlg.querySelector('.upd-title')?.textContent).toBe('标题 a');
        // Falls back to English for the body.
        expect(dlg.querySelector('.upd-notes strong')?.textContent).toBe('a');
        expect(dlg.dataset.severity).toBe('warning');
        expect(document.getElementById('ntc-link')).toBeNull();
        click('ntc-ack');
        expect(dialogs()).toBe(0);
        expect(JSON.parse(localStorage.getItem('zephyr.noticesRead') || '[]')).toEqual(['a']);
        await checkNotices();
        expect(dialogs()).toBe(0);
    });

    it('closing without Got it shows the notice again at the next check', async () => {
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        click('ntc-x');
        expect(dialogs()).toBe(0);
        await checkNotices();
        expect(dialogs()).toBe(1);
    });

    it('closing during a check keeps the notice closed until a later check', async () => {
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        /** @type {(v: any) => void} */
        let release = () => {};
        responses.fetch_notices = () => new Promise((r) => { release = r; });
        const pending = checkNotices();
        await flush();
        click('ntc-x');
        release(payload([notice('a')]));
        await pending;
        await flush();
        expect(dialogs()).toBe(0);
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(1);
    });

    it('closing keeps the notice closed for a check still waiting to see the window', async () => {
        responses.fetch_notices = payload([notice('a')]);
        /** @type {((v: boolean) => void)[]} */
        const shown = [];
        windowVisible = /** @type {any} */ (new Promise((r) => { shown.push(r); }));
        const first = checkNotices();
        for (let i = 0; i < 5 && !shown.length; i++) await flush();
        await flush();
        windowVisible = /** @type {any} */ (new Promise((r) => { shown.push(r); }));
        const second = checkNotices();
        for (let i = 0; i < 5; i++) await flush();
        expect(shown).toHaveLength(2);
        shown[0](true);
        await first;
        expect(dialogs()).toBe(1);
        click('ntc-x');
        shown[1](true);
        await second;
        await flush();
        expect(dialogs()).toBe(0);
        windowVisible = true;
        await checkNotices();
        expect(dialogs()).toBe(1);
    });

    it('opens a details link in the system browser', async () => {
        responses.fetch_notices = payload([notice('a', { link: 'https://github.com/Juwan-Hwang/Zephyr/releases' })]);
        await checkNotices();
        click('ntc-link');
        expect(openUrl).toHaveBeenCalledWith('https://github.com/Juwan-Hwang/Zephyr/releases');
    });

    it('never offers a link outside the project account', async () => {
        responses.fetch_notices = payload([notice('a', { link: 'https://example.com/' })]);
        await checkNotices();
        expect(document.getElementById('ntc-link')).toBeNull();
    });

    it('marks critical notices with the danger tone', async () => {
        responses.fetch_notices = payload([notice('a', { severity: 'critical' })]);
        await checkNotices();
        expect(document.querySelector('#notice-dialog .upd-badge')?.getAttribute('data-tone')).toBe('danger');
        expect(/** @type {HTMLElement} */ (document.getElementById('notice-dialog')).dataset.severity).toBe('critical');
    });

    it('keeps one dialog and goes through the notices in turn, including ones that arrive while it is open', async () => {
        responses.fetch_notices = payload([notice('a'), notice('b')]);
        await checkNotices();
        expect(dialogs()).toBe(1);
        responses.fetch_notices = payload([notice('a'), notice('b'), notice('c')]);
        await checkNotices();
        expect(dialogs()).toBe(1);
        const title = () => document.querySelector('#notice-dialog .upd-title')?.textContent;
        expect(title()).toBe('Title a');
        click('ntc-ack');
        expect(title()).toBe('Title b');
        click('ntc-ack');
        expect(title()).toBe('Title c');
        click('ntc-ack');
        expect(dialogs()).toBe(0);
    });

    it('drops withdrawn notices and takes edited text from the latest list', async () => {
        responses.fetch_notices = payload([notice('a'), notice('b')]);
        await checkNotices();
        click('ntc-x');
        responses.fetch_notices = payload([notice('b', { title: { en: 'New b' } })]);
        await checkNotices();
        expect(document.querySelector('#notice-dialog .upd-title')?.textContent).toBe('New b');
        responses.fetch_notices = payload([]);
        await checkNotices();
        expect(dialogs()).toBe(0);
    });

    it('skips a queued notice that expired while the window was hidden', async () => {
        windowVisible = false;
        const t0 = Date.now();
        const now = vi.spyOn(Date, 'now').mockReturnValue(t0);
        try {
            responses.fetch_notices = payload([notice('a', { expires_at: new Date(t0 + 50).toISOString() })]);
            await checkNotices();
            now.mockReturnValue(t0 + 80);
            windowVisible = true;
            window.dispatchEvent(new Event('focus'));
            await flush(); await flush();
            expect(dialogs()).toBe(0);
        } finally {
            now.mockRestore();
        }
    });

    it('waits while another dialog is open', async () => {
        document.body.insertAdjacentHTML('beforeend', '<div id="modal-bg" role="dialog" aria-modal="true"></div>');
        const shared = /** @type {HTMLElement} */ (document.getElementById('modal-bg'));
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(0);
        shared.classList.add('hidden');
        await flush(); await flush();
        expect(dialogs()).toBe(1);
    });

    it('waits while a panel or settings editor is open, and resumes when it hides', async () => {
        document.body.insertAdjacentHTML('beforeend', '<div class="wrap"><div id="plugin-panel" role="dialog" aria-modal="true"></div></div>');
        const panel = /** @type {HTMLElement} */ (document.getElementById('plugin-panel'));
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(0);
        panel.classList.add('hidden');
        await flush(); await flush();
        expect(dialogs()).toBe(1);
    });

    it('waits while a dialog without aria-modal holds a focus trap', async () => {
        const { createFocusTrap } = await import('../utils/focus-trap.js');
        document.body.insertAdjacentHTML('beforeend', '<div id="edit-subscription-modal"><button>Save</button></div>');
        const editor = /** @type {HTMLElement} */ (document.getElementById('edit-subscription-modal'));
        const editorTrap = createFocusTrap(editor);
        editorTrap.activate();
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(0);
        editorTrap.deactivate();
        editor.remove();
        await flush(); await flush();
        expect(dialogs()).toBe(1);
    });

    it('waits for the window to be shown', async () => {
        windowVisible = false;
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(0);
        windowVisible = true;
        window.dispatchEvent(new Event('focus'));
        await flush();
        await flush();
        expect(dialogs()).toBe(1);
    });
});

describe('startNotices', () => {
    it('checks shortly after start and then every 4 hours', async () => {
        vi.useFakeTimers();
        try {
            const stop = startNotices();
            expect(calls('get_settings')).toBe(0);
            await vi.advanceTimersByTimeAsync(FIRST_CHECK_MS);
            expect(calls('fetch_notices')).toBe(1);
            await vi.advanceTimersByTimeAsync(CHECK_INTERVAL_MS);
            expect(calls('fetch_notices')).toBe(2);
            stop();
            await vi.advanceTimersByTimeAsync(CHECK_INTERVAL_MS);
            expect(calls('fetch_notices')).toBe(2);
        } finally {
            vi.useRealTimers();
        }
    });
});

describe('initNoticesToggle', () => {
    it('shows the saved choice, on by default, and saves a change as a patch', async () => {
        document.body.innerHTML = '<input type="checkbox" id="setting-notices-enabled" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-notices-enabled'));
        responses.get_settings = { notices_enabled: null };
        const stop = initNoticesToggle();
        await flush(); await flush();
        expect(toggle.disabled).toBe(false);
        expect(toggle.checked).toBe(true);
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        await flush(); await flush();
        expect(invoke).toHaveBeenCalledWith('patch_settings', { patch: { notices_enabled: false } });
        stop();
    });

    it('turning it off closes the notice and ignores a check under way', async () => {
        document.body.innerHTML = '<input type="checkbox" id="setting-notices-enabled" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-notices-enabled'));
        const stop = initNoticesToggle();
        await flush(); await flush();
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(1);
        /** @type {(v: any) => void} */
        let release = () => {};
        responses.fetch_notices = () => new Promise((r) => { release = r; });
        const pending = checkNotices();
        await flush();
        expect(calls('fetch_notices')).toBe(2);
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        expect(dialogs()).toBe(0);
        await flush();
        release(payload([notice('b')]));
        await pending;
        expect(dialogs()).toBe(0);
        stop();
    });

    it('a check that starts while turning off is still saving shows nothing', async () => {
        document.body.innerHTML = '<input type="checkbox" id="setting-notices-enabled" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-notices-enabled'));
        const stop = initNoticesToggle();
        await flush(); await flush();
        /** @type {(v: any) => void} */
        let saveDone = () => {};
        responses.patch_settings = () => new Promise((r) => { saveDone = r; });
        responses.fetch_notices = payload([notice('a')]);
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        await checkNotices();
        expect(calls('fetch_notices')).toBe(0);
        expect(dialogs()).toBe(0);
        saveDone({});
        await flush(); await flush();
        expect(dialogs()).toBe(0);
        stop();
    });

    it('a failed save of turning off brings the notices back', async () => {
        document.body.innerHTML = '<input type="checkbox" id="setting-notices-enabled" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-notices-enabled'));
        const stop = initNoticesToggle();
        await flush(); await flush();
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(1);
        responses.patch_settings = new Error('disk full');
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        expect(dialogs()).toBe(0);
        for (let i = 0; i < 6; i++) await flush();
        expect(toggle.checked).toBe(true);
        expect(dialogs()).toBe(1);
        stop();
    });

    it('turning it back on checks right away', async () => {
        document.body.innerHTML = '<input type="checkbox" id="setting-notices-enabled" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-notices-enabled'));
        const stop = initNoticesToggle();
        await flush(); await flush();
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        await flush(); await flush();
        expect(dialogs()).toBe(0);
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        for (let i = 0; i < 6; i++) await flush();
        expect(calls('fetch_notices')).toBe(2);
        expect(dialogs()).toBe(1);
        stop();
    });

    it('a failed turn-on that puts the switch back off closes what a check showed meanwhile', async () => {
        document.body.innerHTML = '<input type="checkbox" id="setting-notices-enabled" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-notices-enabled'));
        const stop = initNoticesToggle();
        await flush(); await flush();
        /** @type {(v: any) => void} */
        let offSaved = () => {};
        /** @type {(e: any) => void} */
        let onFailed = () => {};
        let saves = 0;
        responses.patch_settings = () => new Promise((resolve, reject) => {
            if (++saves === 1) offSaved = resolve; else onFailed = reject;
        });
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        toggle.checked = true;
        toggle.dispatchEvent(new Event('change'));
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        expect(dialogs()).toBe(1);
        offSaved({});
        await flush();
        onFailed(new Error('disk full'));
        for (let i = 0; i < 4; i++) await flush();
        expect(toggle.checked).toBe(false);
        expect(dialogs()).toBe(0);
        stop();
    });

    it('a failed turn-off during a check brings the notices back once it settles', async () => {
        document.body.innerHTML = '<input type="checkbox" id="setting-notices-enabled" checked>';
        const toggle = /** @type {HTMLInputElement} */ (document.getElementById('setting-notices-enabled'));
        const stop = initNoticesToggle();
        await flush(); await flush();
        responses.fetch_notices = payload([notice('a')]);
        await checkNotices();
        /** @type {(v: any) => void} */
        let release = () => {};
        responses.fetch_notices = () => new Promise((r) => { release = r; });
        const pending = checkNotices();
        await flush();
        responses.patch_settings = new Error('disk full');
        toggle.checked = false;
        toggle.dispatchEvent(new Event('change'));
        for (let i = 0; i < 4; i++) await flush();
        expect(toggle.checked).toBe(true);
        responses.fetch_notices = payload([notice('a')]);
        release(payload([notice('a')]));
        await pending;
        for (let i = 0; i < 6; i++) await flush();
        expect(calls('fetch_notices')).toBe(3);
        expect(dialogs()).toBe(1);
        stop();
    });
});
