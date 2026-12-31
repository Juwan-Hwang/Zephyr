// @ts-check
import { listen } from '../../api.js';
import { kernelRefresh } from '../../kernel-client.js';
import { validRun, covers } from '../../kernel-client/session.js';
import { t } from '../../i18n.js';
import { formatDuration } from '../../utils/format.js';
import { Bus, Events } from '../events.js';
import { showNotification } from '../notifications.js';
import { appStore } from '../state.js';

/** Events are hints only. Bind buttons to the exact host reply that was shown. */
export function initKernelRefresh() {
    const root = document.getElementById('kernel-refresh');
    const label = root?.querySelector('p');
    const [defer, apply] = root?.querySelectorAll('button') ?? [];
    if (!root || !label || !defer || !apply) return () => {};
    let serial = 0;
    let disposed = false;
    /** @type {ReturnType<typeof setInterval> | undefined} */
    let timer;
    const read = async () => {
        const ticket = ++serial;
        clearInterval(timer);
        root.hidden = true;
        const info = appStore.get('kernelInfo');
        const run = info?.run;
        if (!validRun(run) || info.runtimeUnconfirmed !== false || info.native
            || !['managed_ready', 'routed_ready'].includes(info.evidence?.level)) return;
        const pending = await kernelRefresh(run).catch(() => null);
        if (ticket !== serial || disposed || !Number.isSafeInteger(pending?.operation) || pending.operation <= 0) return;
        const { operation, deferred, warned, seconds } = pending;
        if (!Number.isSafeInteger(seconds) || seconds < 0) return;
        const start = performance.now() - seconds * 1000;
        const message = t(deferred ? 'kernelRefreshDeferred' : warned ? 'kernelRefreshWarning' : 'kernelRefreshPending');
        const render = () => { label.textContent = `${message} · #${operation} · ${formatDuration(performance.now() - start)}`; };
        render();
        timer = setInterval(render, 1000);
        defer.hidden = deferred;
        root.hidden = false;
        /** @param {boolean} now */
        const act = async now => {
            if (ticket !== serial || disposed) return;
            ++serial;
            clearInterval(timer);
            root.hidden = true;
            try {
                await kernelRefresh(run, now ? { apply: operation } : { defer: operation });
            } catch {
                if (!disposed && ticket + 1 === serial) showNotification(t('kernelExtOperationError'), 'error');
            }
            if (!disposed) await read();
        };
        apply.onclick = () => act(true);
        defer.onclick = () => act(false);
    };
    const unwatch = appStore.watchEach('kernelInfo', read);
    const offLocale = Bus.on(Events.I18N_APPLIED, read);
    const listener = listen('kernel-refresh', ({ payload }) => {
        const run = appStore.get('kernelInfo')?.run;
        if (disposed || !validRun(run) || !validRun(payload?.run)
            || !covers(run, payload.run) || !covers(payload.run, run)) return;
        if (payload.state === 'warning') showNotification(t('kernelRefreshWarning'), 'warning');
        if (payload.state === 'reselect') showNotification(t('kernelRefreshReselect'), 'warning');
        if (payload.state === 'failed') showNotification(t('kernelExtOperationError'), 'error');
        void read();
    });
    void listener.catch(() => null).then(() => { if (!disposed) void read(); });
    return () => {
        disposed = true;
        clearInterval(timer);
        unwatch();
        offLocale();
        apply.onclick = defer.onclick = null;
        void listener.then(off => off()).catch(() => {});
    };
}
