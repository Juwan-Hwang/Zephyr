import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { createLiveSync, createIdleGate } from './live-sync.js';

let hidden = false;

function setHidden(value) {
    hidden = value;
    document.dispatchEvent(new Event('visibilitychange'));
}

beforeEach(() => {
    hidden = false;
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden });
    vi.useFakeTimers();
});

afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
    document.body.replaceChildren();
});

describe('createLiveSync', () => {
    it('reads once per interval while started and visible, and never before the first interval', async () => {
        const run = vi.fn();
        const sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        sync.start(); // idempotent
        expect(run).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(1000);
        expect(run).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(2000);
        expect(run).toHaveBeenCalledTimes(3);
        sync.stop();
        await vi.advanceTimersByTimeAsync(5000);
        expect(run).toHaveBeenCalledTimes(3);
        expect(sync.isRunning()).toBe(false);
    });

    it('keeps ticking when the error reporter or the active check throws', async () => {
        let activeThrows = false;
        const run = vi.fn().mockRejectedValue(new Error('read failed'));
        const sync = createLiveSync({
            intervalMs: 1000,
            run,
            isActive: () => { if (activeThrows) throw new Error('gone'); return true; },
            onError: () => { throw new Error('reporter failed'); },
        });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        await vi.advanceTimersByTimeAsync(1000);
        expect(run).toHaveBeenCalledTimes(2);
        activeThrows = true;
        await vi.advanceTimersByTimeAsync(1000);
        activeThrows = false;
        await vi.advanceTimersByTimeAsync(1000);
        expect(run).toHaveBeenCalledTimes(3);
        sync.stop();
    });

    it('does not let a read from before a restart move the new session\'s first tick', async () => {
        /** @type {() => void} */
        let finish = () => {};
        const run = vi.fn().mockImplementationOnce(() => new Promise((resolve) => { finish = () => resolve(undefined); }));
        const sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        expect(run).toHaveBeenCalledTimes(1);
        sync.stop();
        sync.start();
        await vi.advanceTimersByTimeAsync(600);
        finish();
        await vi.advanceTimersByTimeAsync(400);
        // The new session ticks 1000 ms after its start, not 1000 ms after the old read ended.
        expect(run).toHaveBeenCalledTimes(2);
        sync.stop();
    });

    it('drops a direct read asked for before a restart, so it neither reads nor moves the new first tick', async () => {
        /** @type {() => void} */
        let finish = () => {};
        const run = vi.fn().mockImplementationOnce(() => new Promise((resolve) => { finish = () => resolve(undefined); }));
        const sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        expect(run).toHaveBeenCalledTimes(1);
        // Asked for while the read runs, then the view is left and shown again.
        const asked = sync.syncNow();
        sync.stop();
        sync.start();
        await vi.advanceTimersByTimeAsync(600);
        finish();
        await asked;
        await vi.advanceTimersByTimeAsync(0);
        expect(run).toHaveBeenCalledTimes(1);
        // The new session still ticks 1000 ms after its start.
        await vi.advanceTimersByTimeAsync(400);
        expect(run).toHaveBeenCalledTimes(2);
        sync.stop();
    });

    it('reads as soon as an old read still running at the new session\'s first tick settles', async () => {
        /** @type {() => void} */
        let finish = () => {};
        const run = vi.fn().mockImplementationOnce(() => new Promise((resolve) => { finish = () => resolve(undefined); }));
        const sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        sync.stop();
        sync.start();
        // The new session's first tick: the old read is still running, so it waits, not overlapping.
        await vi.advanceTimersByTimeAsync(1000);
        expect(run).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(300);
        finish();
        await vi.advanceTimersByTimeAsync(0);
        // It reads right after, not a whole interval later.
        expect(run).toHaveBeenCalledTimes(2);
        sync.stop();
    });

    it('counts a read whose run restarts the sync before its first await as the old session\'s', async () => {
        /** @type {() => void} */
        let finish = () => {};
        /** @type {ReturnType<typeof createLiveSync>} */
        let sync;
        const run = vi.fn().mockImplementationOnce(() => {
            // The view is left and shown again from inside the read, before it awaits.
            sync.stop();
            sync.start();
            return new Promise((resolve) => { finish = () => resolve(undefined); });
        });
        sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        expect(run).toHaveBeenCalledTimes(1);
        // The new session's first tick finds the old read running and waits for it.
        await vi.advanceTimersByTimeAsync(1000);
        expect(run).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(300);
        finish();
        await vi.advanceTimersByTimeAsync(0);
        // Then it reads at once, rather than skipping to the tick after.
        expect(run).toHaveBeenCalledTimes(2);
        sync.stop();
    });

    it('sleeps while the window is hidden and reads again after it shows', async () => {
        const run = vi.fn();
        const sync = createLiveSync({ intervalMs: 1000, wakeDelayMs: 200, run });
        sync.start();
        setHidden(true);
        await vi.advanceTimersByTimeAsync(10_000);
        expect(run).not.toHaveBeenCalled();
        setHidden(false);
        await vi.advanceTimersByTimeAsync(200);
        expect(run).toHaveBeenCalledTimes(1);
        sync.stop();
    });

    it('stops for good once its view is gone', async () => {
        let active = true;
        const run = vi.fn();
        const sync = createLiveSync({ intervalMs: 1000, run, isActive: () => active });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        active = false;
        await vi.advanceTimersByTimeAsync(1000);
        active = true;
        await vi.advanceTimersByTimeAsync(5000);
        expect(run).toHaveBeenCalledTimes(1);
        expect(sync.isRunning()).toBe(false);
        // A hidden → visible flip does not bring a stopped sync back either.
        setHidden(true); setHidden(false);
        await vi.advanceTimersByTimeAsync(5000);
        expect(run).toHaveBeenCalledTimes(1);
    });

    it('never overlaps a slow read and waits a full interval after it', async () => {
        /** @type {() => void} */
        let finish = () => {};
        const run = vi.fn(() => new Promise((resolve) => { finish = () => resolve(undefined); }));
        const sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        // Asked while one is in flight: waits for it, then reads once more
        // (the running read may predate what the caller waits for).
        const asked = sync.syncNow();
        const askedAgain = sync.syncNow();
        expect(run).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(5000);
        expect(run).toHaveBeenCalledTimes(1);
        finish();
        await vi.advanceTimersByTimeAsync(0);
        // Both callers share that one follow-up read.
        expect(run).toHaveBeenCalledTimes(2);
        finish();
        await asked;
        await askedAgain;
        await vi.advanceTimersByTimeAsync(999);
        expect(run).toHaveBeenCalledTimes(2);
        await vi.advanceTimersByTimeAsync(1);
        expect(run).toHaveBeenCalledTimes(3);
        sync.stop();
    });

    it('resolves every waiting caller only once the shared follow-up read has ended', async () => {
        /** @type {Array<() => void>} */
        const reads = [];
        const run = vi.fn(() => new Promise((resolve) => { reads.push(() => resolve(undefined)); }));
        const sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        let firstDone = false;
        let secondDone = false;
        const first = sync.syncNow().then(() => { firstDone = true; });
        const second = sync.syncNow().then(() => { secondDone = true; });
        reads[0]();
        await vi.advanceTimersByTimeAsync(0);
        expect(run).toHaveBeenCalledTimes(2);
        // The follow-up read is still running: neither caller is done yet.
        expect(firstDone).toBe(false);
        expect(secondDone).toBe(false);
        reads[1]();
        await first;
        await second;
        expect(firstDone && secondDone).toBe(true);
        sync.stop();
    });

    it('counts the full interval from the end of a read asked for directly', async () => {
        const reads = [];
        const run = vi.fn(() => new Promise((resolve) => { reads.push(resolve); }));
        const sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(900);
        void sync.syncNow();
        // The tick at 1000 finds that read running and waits for it.
        await vi.advanceTimersByTimeAsync(600);
        reads[0](undefined);
        await vi.advanceTimersByTimeAsync(999);
        expect(run).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(1);
        expect(run).toHaveBeenCalledTimes(2);
        sync.stop();
    });

    it('does not read when asked directly after a stop or while hidden', async () => {
        const run = vi.fn();
        const sync = createLiveSync({ intervalMs: 1000, run });
        await sync.syncNow();
        sync.start();
        setHidden(true);
        await sync.syncNow();
        setHidden(false);
        sync.stop();
        await sync.syncNow();
        expect(run).not.toHaveBeenCalled();
    });

    it('restarts the interval when a direct read finishes before the tick', async () => {
        const run = vi.fn();
        const sync = createLiveSync({ intervalMs: 1000, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(900);
        await sync.syncNow();
        await vi.advanceTimersByTimeAsync(999);
        expect(run).toHaveBeenCalledTimes(1);
        await vi.advanceTimersByTimeAsync(1);
        expect(run).toHaveBeenCalledTimes(2);
        sync.stop();
    });

    it('does not read while hidden when an old read it waited on settles after the window hid', async () => {
        const reads = [];
        const run = vi.fn(() => new Promise((resolve) => { reads.push(resolve); }));
        const sync = createLiveSync({ intervalMs: 1000, wakeDelayMs: 100, run });
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        sync.stop();
        sync.start();
        await vi.advanceTimersByTimeAsync(1000);
        hidden = true; // no event yet: the waiting tick must look for itself
        reads[0](undefined);
        await vi.advanceTimersByTimeAsync(5000);
        expect(run).toHaveBeenCalledTimes(1);
        setHidden(false);
        await vi.advanceTimersByTimeAsync(100);
        expect(run).toHaveBeenCalledTimes(2);
        sync.stop();
    });

    it('hands a failed read to onError and keeps going', async () => {
        const onError = vi.fn();
        const run = vi.fn().mockRejectedValueOnce(new Error('core down')).mockResolvedValue(undefined);
        const sync = createLiveSync({ intervalMs: 1000, run, onError });
        sync.start();
        await vi.advanceTimersByTimeAsync(2000);
        expect(onError).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ message: 'core down' }));
        expect(run).toHaveBeenCalledTimes(2);
        sync.stop();
    });
});

describe('createIdleGate', () => {
    /** @returns {HTMLElement} */
    function list() {
        const el = document.createElement('div');
        document.body.appendChild(el);
        return el;
    }

    it('runs at once when nobody is using the element', () => {
        const gate = createIdleGate(list(), { quietMs: 500 });
        const run = vi.fn();
        gate.whenIdle(run);
        expect(gate.isIdle()).toBe(true);
        expect(run).toHaveBeenCalledTimes(1);
        gate.dispose();
    });

    it('tells the user\'s part (isQuiet) apart from other work (isBusy)', () => {
        const el = list();
        let busy = true;
        const gate = createIdleGate(el, { quietMs: 500, isBusy: () => busy });
        expect(gate.isQuiet()).toBe(true);
        expect(gate.isIdle()).toBe(false);
        busy = false;
        el.dispatchEvent(new Event('pointerenter'));
        expect(gate.isQuiet()).toBe(false);
        expect(gate.isPressed()).toBe(false);
        el.dispatchEvent(new Event('pointerdown'));
        expect(gate.isPressed()).toBe(true);
        window.dispatchEvent(new Event('pointerup'));
        expect(gate.isPressed()).toBe(false);
        gate.dispose();
    });

    it('waits while the pointer is over the element, then a quiet period after it leaves', async () => {
        const el = list();
        const gate = createIdleGate(el, { quietMs: 500 });
        const run = vi.fn();
        el.dispatchEvent(new Event('pointerenter'));
        gate.whenIdle(run);
        await vi.advanceTimersByTimeAsync(5000);
        expect(run).not.toHaveBeenCalled();
        el.dispatchEvent(new Event('pointerleave'));
        await vi.advanceTimersByTimeAsync(499);
        expect(run).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(1);
        expect(run).toHaveBeenCalledTimes(1);
        gate.dispose();
    });

    /**
     * A press on the element holds a deferred run; `release` ends the press
     * and lets the quiet period pass, after which it has run.
     * @param {(el: HTMLElement, run: import('vitest').Mock) => Promise<void>} release
     */
    async function heldByPress(release) {
        const el = list();
        const gate = createIdleGate(el, { quietMs: 500 });
        const run = vi.fn();
        el.dispatchEvent(new Event('pointerdown'));
        gate.whenIdle(run);
        await vi.advanceTimersByTimeAsync(2000);
        expect(run).not.toHaveBeenCalled();
        await release(el, run);
        expect(run).toHaveBeenCalledTimes(1);
        gate.dispose();
    }

    it('waits while a press lasts (a scrollbar drag) and while the element scrolls', async () => {
        await heldByPress(async (el, run) => {
            window.dispatchEvent(new Event('pointerup'));
            await vi.advanceTimersByTimeAsync(300);
            el.dispatchEvent(new Event('scroll'));
            await vi.advanceTimersByTimeAsync(300);
            expect(run).not.toHaveBeenCalled();
            await vi.advanceTimersByTimeAsync(200);
        });
    });

    it('ends a press when the window loses focus (a release outside the window never arrives)', async () => {
        await heldByPress(async () => {
            window.dispatchEvent(new Event('blur'));
            await vi.advanceTimersByTimeAsync(500);
        });
    });

    it('does not stay held by a pointer the window lost track of while hidden', async () => {
        const el = list();
        const gate = createIdleGate(el, { quietMs: 500 });
        const run = vi.fn();
        el.dispatchEvent(new Event('pointerenter'));
        gate.whenIdle(run);
        const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
        try {
            document.dispatchEvent(new Event('visibilitychange'));
        } finally {
            hidden.mockRestore();
        }
        await vi.advanceTimersByTimeAsync(500);
        expect(run).toHaveBeenCalledTimes(1);
        gate.dispose();
    });

    it('counts typing in a watched input (the search box) as use', async () => {
        const el = list();
        const input = document.createElement('input');
        document.body.appendChild(input);
        const gate = createIdleGate(el, { quietMs: 500, watch: [input, null] });
        input.dispatchEvent(new Event('input'));
        const run = vi.fn();
        gate.whenIdle(run);
        expect(run).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(500);
        expect(run).toHaveBeenCalledTimes(1);
        gate.dispose();
    });

    it('looks at a busy state without events of its own again after each quiet period', async () => {
        let busy = true;
        const gate = createIdleGate(list(), { quietMs: 500, isBusy: () => busy });
        const run = vi.fn();
        gate.whenIdle(run);
        await vi.advanceTimersByTimeAsync(1500);
        expect(run).not.toHaveBeenCalled();
        busy = false;
        await vi.advanceTimersByTimeAsync(500);
        expect(run).toHaveBeenCalledTimes(1);
        gate.dispose();
    });

    it('keeps only the newest deferred change, and a cancelled or disposed one never runs', async () => {
        const el = list();
        const gate = createIdleGate(el, { quietMs: 500 });
        el.dispatchEvent(new Event('pointerenter'));
        const older = vi.fn();
        const newer = vi.fn();
        gate.whenIdle(older);
        const cancel = gate.whenIdle(newer);
        el.dispatchEvent(new Event('pointerleave'));
        await vi.advanceTimersByTimeAsync(500);
        expect(older).not.toHaveBeenCalled();
        expect(newer).toHaveBeenCalledTimes(1);

        el.dispatchEvent(new Event('pointerenter'));
        const cancelled = vi.fn();
        gate.whenIdle(cancelled)();
        const disposed = vi.fn();
        gate.whenIdle(disposed);
        gate.dispose();
        el.dispatchEvent(new Event('pointerleave'));
        await vi.advanceTimersByTimeAsync(5000);
        expect(cancelled).not.toHaveBeenCalled();
        expect(disposed).not.toHaveBeenCalled();
        expect(gate.isIdle()).toBe(false);
        cancel(); // a cancel after it ran is a no-op
    });
});
