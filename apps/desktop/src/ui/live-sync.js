// @ts-check
/**
 * Keep a view in step with state that changes in the background.
 *
 * mihomo keeps measuring on its own (url-test / fallback / load-balance
 * groups and proxy-provider health checks), and so do Zephyr's scheduled
 * tests. A view that reads only when the user acts shows an old snapshot
 * until the next click, and then everything changes at once. Two small
 * pieces fix that without a timer per view:
 *
 * - createLiveSync: a slow re-read (tens of seconds) that runs only while
 *   its view is on screen and the window is visible. It sleeps while the
 *   window is hidden, never overlaps itself, and stops for good once its
 *   view is gone (the view starts it again when it is shown).
 * - createIdleGate: tells whether the user is busy with an element
 *   (pointer over it or pressed, scrolling, typing, a menu open) and runs a
 *   deferred change once they are not, so a list never reorders or loses a
 *   row under the pointer.
 *
 * A view paints what can change in place (a figure, a colour) on every
 * read, and hands what moves things around (rows that appear, disappear or
 * reorder) to the gate.
 *
 * @module ui/live-sync
 */

/** Every started sync, so one visibilitychange listener serves them all. @type {Set<{ sleep: () => void, wake: () => void }>} */
const _started = new Set();
let _listening = false;

function onVisibilityChange() {
    for (const sync of _started) {
        if (document.hidden) sync.sleep();
        else sync.wake();
    }
}

function listenOnce() {
    if (_listening || typeof document === 'undefined') return;
    _listening = true;
    document.addEventListener('visibilitychange', onVisibilityChange);
}

/**
 * @typedef {object} LiveSync
 * @property {() => void} start  start (or keep) the slow re-read; idempotent
 * @property {() => void} stop   stop it; a read in flight finishes but schedules nothing
 * @property {() => Promise<void>} syncNow  read now; with one in flight, read once more after it
 *   (callers waiting together share that read, and each resolves once it is done)
 * @property {() => boolean} isRunning
 */

/**
 * @param {object} options
 * @param {number} options.intervalMs  gap between the end of one read and the next
 * @param {() => (void | Promise<void>)} options.run  the read; its errors go to onError
 * @param {() => boolean} [options.isActive]  whether the view is on screen; false stops the sync
 * @param {number} [options.wakeDelayMs]  delay of the first read after the window shows again
 *   (default: a full interval, for views that already redraw when they are shown)
 * @param {(error: unknown) => void} [options.onError]
 * @returns {LiveSync}
 */
export function createLiveSync({ intervalMs, run, isActive = () => true, wakeDelayMs = intervalMs, onError = () => {} }) {
    /** @type {ReturnType<typeof setTimeout> | null} */
    let timer = null;
    let started = false;
    let inFlight = false;
    // A start after a stop is a new session: a read begun in the old one
    // does not reschedule over the timer the new one set.
    let session = 0;

    const hidden = () => typeof document !== 'undefined' && document.hidden;
    const clear = () => {
        if (timer !== null) clearTimeout(timer);
        timer = null;
    };
    /** @param {number} ms */
    const schedule = (ms) => {
        clear();
        if (!started || hidden()) return;
        timer = setTimeout(() => { timer = null; void fire(); }, Math.max(0, ms));
    };

    /** The read in flight and the session that started it. @type {{ done: Promise<void>, session: number } | null} */
    let current = null;
    const read = async () => {
        if (inFlight) return;
        inFlight = true;
        // The session this read belongs to, taken before run() starts: a run
        // that stops (and restarts) the sync before its first await must not
        // label this read as the new session's.
        const startedIn = session;
        const done = (async () => {
            try {
                await run();
            } catch (error) {
                try { onError(error); } catch { /* a failing reporter must not stall the loop */ }
            } finally {
                inFlight = false;
                current = null;
            }
        })();
        // A run that threw before its first await has settled already: it is
        // not a read in flight for a later session to wait on.
        if (inFlight) current = { done, session: startedIn };
        await done;
    };

    const fire = async () => {
        if (!started || hidden()) return;
        const mine = session;
        try {
            // The view left the screen: stop rather than tick in the background.
            if (!isActive()) { api.stop(); return; }
            // A read left over from before a restart is not this session's
            // first read: wait for it to settle, then read (never overlapping).
            if (current && current.session !== mine) {
                await current.done;
                // Hidden or gone meanwhile: the wake (or the next start) reads.
                if (mine !== session || !started || hidden()) return;
                if (!isActive()) { api.stop(); return; }
            } else if (current) {
                // A read asked for directly (syncNow) runs: the full interval
                // counts from its end, as it does after a tick's own read.
                await current.done;
                return;
            }
            await read();
        } catch (error) {
            try { onError(error); } catch { /* keep ticking */ }
        } finally {
            // Whatever failed, the next tick stays scheduled (stop() clears `started`).
            if (mine === session) schedule(intervalMs);
        }
    };

    const handle = {
        sleep: clear,
        wake: () => schedule(wakeDelayMs),
    };

    /** @type {LiveSync} */
    const api = {
        start() {
            listenOnce();
            if (started) return;
            started = true;
            _started.add(handle);
            schedule(intervalMs);
        },
        stop() {
            started = false;
            session += 1;
            _started.delete(handle);
            clear();
        },
        // A direct read restarts the interval from its end, as a tick's own read does.
        async syncNow() {
            // Stopped for good, or asleep while hidden: a stale caller reads nothing.
            if (!started || hidden()) return;
            // A stop (and maybe a new start) while this caller waits ends it:
            // the new session reads and schedules on its own.
            const entry = session;
            // A read already running may have started before what this caller
            // waits for (a sort that just settled): read once more after it,
            // rather than drop the request. Callers waiting together share
            // that one read (the first to run it marks it in flight).
            if (inFlight) {
                const running = current;
                if (running) await running.done;
                if (entry !== session || !started || hidden()) return;
                // Another waiter already started the follow-up read: this
                // caller resolves when that read has ended, not before.
                if (inFlight) {
                    const shared = current;
                    if (shared) await shared.done;
                    return;
                }
            }
            await read();
            if (entry === session) schedule(intervalMs);
        },
        isRunning: () => started,
    };
    return api;
}

/**
 * @typedef {object} IdleGate
 * @property {HTMLElement} target
 * @property {() => boolean} isIdle
 * @property {() => boolean} isQuiet  the user's part of isIdle alone (no isBusy), for a check made
 *   from inside the work isBusy counts
 * @property {() => boolean} isPressed  a press on the target has not ended yet
 * @property {(run: () => void) => () => void} whenIdle  run once the user is done with the target
 *   (at once when they already are); a newer call replaces a waiting one. Returns a cancel.
 * @property {() => void} dispose
 */

/** @param {Element} el @param {string} selector */
function safeMatches(el, selector) {
    try { return el.matches(selector); } catch { return false; }
}

/**
 * Whether the user is working with `target`, and a way to wait until they are not.
 * Busy: the pointer is over it or pressed on it, or it was scrolled, typed in,
 * clicked or right-clicked less than `quietMs` ago (so is leaving it), or
 * `isBusy()` says so (a menu open, a test running). Inputs in `watch` count as
 * part of the target (a search box above a list).
 * @param {HTMLElement} target
 * @param {{ quietMs?: number, isBusy?: () => boolean, watch?: Array<Element | null | undefined> }} [options]
 * @returns {IdleGate}
 */
export function createIdleGate(target, { quietMs = 2500, isBusy = () => false, watch = [] } = {}) {
    let pointerInside = false;
    let pointerDown = false;
    let lastActivity = -Infinity;
    /** @type {(() => void) | null} */
    let pending = null;
    /** @type {ReturnType<typeof setTimeout> | null} */
    let timer = null;
    let disposed = false;

    const now = () => Date.now();
    const quietLeft = () => Math.max(0, quietMs - (now() - lastActivity));

    const isQuiet = () => !disposed
        && !pointerInside && !pointerDown
        && !safeMatches(target, ':hover')
        && quietLeft() === 0;
    const isIdle = () => isQuiet() && !isBusy();

    const clearTimer = () => {
        if (timer !== null) clearTimeout(timer);
        timer = null;
    };

    const check = () => {
        clearTimer();
        if (!pending || disposed) return;
        if (isIdle()) {
            const run = pending;
            pending = null;
            run();
            return;
        }
        // Wait out the quiet period; a busy state without an event of its own
        // (a menu, a test) is looked at again after another quiet period.
        timer = setTimeout(check, quietLeft() || quietMs);
    };

    const activity = () => {
        lastActivity = now();
        if (pending) check();
    };
    const onEnter = () => { pointerInside = true; activity(); };
    const onLeave = () => { pointerInside = false; activity(); };
    const onDown = () => { pointerDown = true; activity(); };
    const onUp = () => {
        if (!pointerDown) return;
        pointerDown = false;
        activity();
    };
    // A press that ends outside the window (a drag into another app) may
    // never deliver pointerup or pointercancel here: losing focus ends it.
    const onBlur = () => {
        pointerInside = false;
        onUp();
    };
    // A window hidden and shown again may deliver neither pointerleave nor
    // blur: the pointer is looked for again (:hover) rather than assumed in.
    const onVisibility = () => {
        if (document.hidden) onBlur();
    };

    /** @type {Array<[EventTarget, string, EventListener, AddEventListenerOptions | undefined]>} */
    const listeners = [
        [target, 'pointerenter', onEnter, undefined],
        [target, 'pointerleave', onLeave, undefined],
        [target, 'pointerdown', onDown, undefined],
        [window, 'pointerup', onUp, undefined],
        [window, 'pointercancel', onUp, undefined],
        [window, 'blur', onBlur, undefined],
        [document, 'visibilitychange', onVisibility, undefined],
        [target, 'scroll', activity, { passive: true }],
        [target, 'wheel', activity, { passive: true }],
        [target, 'keydown', activity, undefined],
        [target, 'contextmenu', activity, undefined],
        [target, 'focusin', activity, undefined],
    ];
    for (const el of watch) {
        if (!el) continue;
        listeners.push([el, 'input', activity, undefined], [el, 'keydown', activity, undefined], [el, 'focus', activity, undefined]);
    }
    for (const [el, type, fn, opts] of listeners) el.addEventListener(type, fn, opts);

    return {
        target,
        isIdle,
        isQuiet,
        isPressed: () => !disposed && pointerDown,
        whenIdle(run) {
            pending = run;
            check();
            return () => {
                if (pending === run) { pending = null; clearTimer(); }
            };
        },
        dispose() {
            disposed = true;
            pending = null;
            clearTimer();
            for (const [el, type, fn, opts] of listeners) el.removeEventListener(type, fn, opts);
        },
    };
}
