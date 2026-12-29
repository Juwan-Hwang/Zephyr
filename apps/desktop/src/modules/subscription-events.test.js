import { describe, it, expect, vi, beforeEach } from 'vitest';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const { listen, invalidateConfigsCache, emit, reloadScheduledProfile } = vi.hoisted(() => ({
    listen: vi.fn(), invalidateConfigsCache: vi.fn(), emit: vi.fn(), reloadScheduledProfile: vi.fn(async () => true),
}));
vi.mock('../api.js', () => ({ listen }));
vi.mock('../ui/settings/subscriptions.js', () => ({ reloadScheduledProfile }));
vi.mock('../utils/logger.js', () => ({ createLogger: () => ({ info: vi.fn(), warn: vi.fn(), error: vi.fn(), debug: vi.fn() }) }));
vi.mock('../ui/cache.js', () => ({ invalidateConfigsCache }));
vi.mock('../ui/events.js', () => ({ Bus: { emit, on: vi.fn() }, Events: { SUBSCRIPTION_UPDATED: 'subscription-updated', CORE_RESTARTED: 'core-restarted' } }));

/** @returns {Promise<typeof import('./subscription-events.js')>} */
const load = () => import('./subscription-events.js');

describe('scheduled subscription update listener', () => {
    beforeEach(() => { vi.resetModules(); vi.clearAllMocks(); });

    it('uses the event name the scheduler sends', async () => {
        const { SUBSCRIPTION_UPDATED_EVENT } = await load();
        const here = path.dirname(fileURLToPath(import.meta.url));
        const rust = readFileSync(path.resolve(here, '../../src-tauri/src/core/subscription_scheduler.rs'), 'utf8');
        const declared = rust.match(/pub const SUBSCRIPTION_UPDATED_EVENT: &str = "([^"]+)";/);
        expect(declared?.[1]).toBe(SUBSCRIPTION_UPDATED_EVENT);
    });

    it('drops the cached profile list before telling the views', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        await events.initSubscriptionEventListener();
        expect(listen).toHaveBeenCalledWith(events.SUBSCRIPTION_UPDATED_EVENT, expect.any(Function));

        const order = /** @type {string[]} */ ([]);
        invalidateConfigsCache.mockImplementation(() => { order.push('invalidate'); });
        emit.mockImplementation(() => { order.push('emit'); });
        dispatch({ payload: { name: 'airport.yaml', profileChanged: false } });
        expect(order).toEqual(['invalidate', 'emit']);
        expect(emit).toHaveBeenCalledWith('subscription-updated', { name: 'airport.yaml' });

        dispatch({ payload: 42 });
        expect(emit).toHaveBeenLastCalledWith('subscription-updated', { name: null });
    });

    it('has the running core reload a profile only when its content changed', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        await events.initSubscriptionEventListener();
        events.subscriptionCoreReady();

        // Only the usage figures changed: the core is left alone.
        dispatch({ payload: { name: 'airport.yaml', profileChanged: false } });
        await vi.waitFor(() => expect(emit).toHaveBeenCalled());
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(reloadScheduledProfile).not.toHaveBeenCalled();

        dispatch({ payload: { name: 'airport.yaml', profileChanged: true } });
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledWith('airport.yaml', expect.any(Function), expect.any(Function)));
        expect(reloadScheduledProfile).toHaveBeenCalledTimes(1);
    });

    it('announces a host-managed refresh without queuing a second Prism delivery', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        await events.initSubscriptionEventListener();
        const payload = { name: 'a.yaml', profileChanged: true, hostManaged: true };
        dispatch({ payload });
        events.subscriptionCoreReady();
        dispatch({ payload });
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(invalidateConfigsCache).toHaveBeenCalledTimes(2);
        expect(emit).toHaveBeenCalledWith('subscription-updated', { name: 'a.yaml' });
        expect(reloadScheduledProfile).not.toHaveBeenCalled();
    });

    it('tells a reload already under way that the window shut down', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        await events.initSubscriptionEventListener();
        events.subscriptionCoreReady();
        dispatch({ payload: { name: 'airport.yaml', profileChanged: true } });
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledTimes(1));
        const stillWanted = /** @type {() => boolean} */ (/** @type {any[]} */ (reloadScheduledProfile.mock.calls[0])[2]);
        expect(stillWanted()).toBe(true);
        await events.cleanupSubscriptionEventListener();
        expect(stillWanted()).toBe(false);
    });

    it('holds a reload that lands while the core starts until it can be reached', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        await events.initSubscriptionEventListener();

        dispatch({ payload: { name: 'airport.yaml', profileChanged: true } });
        dispatch({ payload: { name: 'airport.yaml', profileChanged: true } });
        // The views still hear of it at once.
        expect(emit).toHaveBeenCalledTimes(2);
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(reloadScheduledProfile).not.toHaveBeenCalled();

        events.subscriptionCoreReady();
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledWith('airport.yaml', expect.any(Function), expect.any(Function)));
        expect(reloadScheduledProfile).toHaveBeenCalledTimes(1);

        // Once ready, a later change reloads at once.
        dispatch({ payload: { name: 'work.yaml', profileChanged: true } });
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledWith('work.yaml', expect.any(Function), expect.any(Function)));
    });

    it('follows a waiting profile through a rename made before its reload runs', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        const { noteProfileRenamed } = await import('../ui/active-profile.js');
        await events.initSubscriptionEventListener();

        dispatch({ payload: { name: 'a.yaml', profileChanged: true } });
        // Renamed while the core starts, then the new name is updated too.
        noteProfileRenamed('a.yaml', 'c.yaml');
        dispatch({ payload: { name: 'c.yaml', profileChanged: true } });
        events.subscriptionCoreReady();

        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalled());
        await new Promise((resolve) => setTimeout(resolve, 0));
        // One file, one reload, which knows its name now.
        expect(reloadScheduledProfile).toHaveBeenCalledTimes(1);
        const [name, savedAs] = /** @type {any[]} */ (reloadScheduledProfile.mock.calls[0]);
        expect(name).toBe('a.yaml');
        expect(savedAs()).toBe('c.yaml');
    });

    it('follows a rename noted just before the notice, and also tries a new profile saved under the old name', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        const { noteProfileRenamed } = await import('../ui/active-profile.js');
        await events.initSubscriptionEventListener();
        events.subscriptionCoreReady();

        // Saved as a.yaml, renamed to c.yaml, then the notice naming a.yaml
        // lands. Or a new subscription was saved as a.yaml meanwhile (no
        // rename names it): the notice may be of either file.
        noteProfileRenamed('a.yaml', 'c.yaml');
        dispatch({ payload: { name: 'a.yaml', profileChanged: true } });

        expect(emit).toHaveBeenCalledWith('subscription-updated', { name: 'c.yaml' });
        expect(emit).toHaveBeenCalledWith('subscription-updated', { name: 'a.yaml' });
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledTimes(2));
        const calls = /** @type {any[][]} */ (reloadScheduledProfile.mock.calls);
        expect(calls.every(([name]) => name === 'a.yaml')).toBe(true);
        expect(calls.map(([, savedAs]) => savedAs()).sort()).toEqual(['a.yaml', 'c.yaml']);
    });

    it('also tries the profile that took a renamed one\'s name just before the notice', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        const { noteProfileRenamed } = await import('../ui/active-profile.js');
        await events.initSubscriptionEventListener();
        events.subscriptionCoreReady();

        // a.yaml becomes c.yaml, then b.yaml becomes a.yaml: the notice for
        // a.yaml may be of either file.
        noteProfileRenamed('a.yaml', 'c.yaml');
        noteProfileRenamed('b.yaml', 'a.yaml');
        dispatch({ payload: { name: 'a.yaml', profileChanged: true } });

        expect(emit).toHaveBeenCalledWith('subscription-updated', { name: 'c.yaml' });
        expect(emit).toHaveBeenCalledWith('subscription-updated', { name: 'a.yaml' });
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledTimes(2));
        const now = reloadScheduledProfile.mock.calls.map((/** @type {any[]} */ [, savedAs]) => savedAs()).sort();
        expect(now).toEqual(['a.yaml', 'c.yaml']);
    });

    it('keeps a new profile saved under a renamed one\'s old name apart while the core starts', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        const { noteProfileRenamed } = await import('../ui/active-profile.js');
        await events.initSubscriptionEventListener();

        dispatch({ payload: { name: 'a.yaml', profileChanged: true } });
        // a.yaml becomes c.yaml; later a new subscription takes the name a.yaml.
        noteProfileRenamed('a.yaml', 'c.yaml');
        const later = vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 60_000);
        try {
            dispatch({ payload: { name: 'a.yaml', profileChanged: true } });
        } finally {
            later.mockRestore();
        }
        events.subscriptionCoreReady();

        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledTimes(2));
        const now = reloadScheduledProfile.mock.calls.map((/** @type {any[]} */ [, savedAs]) => savedAs()).sort();
        expect(now).toEqual(['a.yaml', 'c.yaml']);
    });

    it('registers once, and again only after a failed registration', async () => {
        listen.mockRejectedValueOnce(new Error('IPC unavailable')).mockResolvedValue(async () => {});
        const events = await load();
        await expect(events.initSubscriptionEventListener()).rejects.toThrow('IPC unavailable');
        await events.initSubscriptionEventListener();
        await events.initSubscriptionEventListener();
        expect(listen).toHaveBeenCalledTimes(2);
    });

    it('stops listening on cleanup', async () => {
        const unlisten = vi.fn(async () => {});
        listen.mockResolvedValue(unlisten);
        const events = await load();
        await events.initSubscriptionEventListener();
        await events.cleanupSubscriptionEventListener();
        expect(unlisten).toHaveBeenCalledTimes(1);
        await events.cleanupSubscriptionEventListener();
        expect(unlisten).toHaveBeenCalledTimes(1);
    });

    it('does not wait on a stalled registration at cleanup, and unlistens when it lands', async () => {
        /** @type {(value: () => Promise<void>) => void} */
        let land = () => {};
        listen.mockReturnValueOnce(new Promise((resolve) => { land = resolve; }));
        const events = await load();
        void events.initSubscriptionEventListener();
        // Settles after its bounded wait even though listen never answered.
        await events.cleanupSubscriptionEventListener();
        const unlisten = vi.fn(async () => {});
        land(unlisten);
        await vi.waitFor(() => expect(unlisten).toHaveBeenCalledTimes(1));
    });

    it('starts no reload once cleanup has run while the reload was loading', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        await events.initSubscriptionEventListener();
        events.subscriptionCoreReady();
        dispatch({ payload: { name: 'airport.yaml', profileChanged: true } });
        // Shutdown begins before the reload module has loaded.
        void events.cleanupSubscriptionEventListener();
        await new Promise((resolve) => setTimeout(resolve, 20));
        expect(reloadScheduledProfile).not.toHaveBeenCalled();
    });

    it('ignores an event that arrives while cleanup waits for the unlisten', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        /** @type {() => void} */
        let unlistened = () => {};
        listen.mockImplementation(async (_event, handler) => {
            dispatch = handler;
            return () => new Promise((resolve) => { unlistened = () => resolve(undefined); });
        });
        const events = await load();
        await events.initSubscriptionEventListener();
        const cleanup = events.cleanupSubscriptionEventListener();
        // Still registered: the event lands before the unlisten completes.
        dispatch({ payload: { name: 'airport.yaml', profileChanged: true } });
        // The startup rebuild finishes after shutdown began.
        events.subscriptionCoreReady();
        // Let the registration settle so the pending unlisten is the one completed.
        await new Promise((resolve) => setTimeout(resolve, 0));
        unlistened();
        await cleanup;
        await new Promise((resolve) => setTimeout(resolve, 20));
        expect(emit).not.toHaveBeenCalled();
        expect(reloadScheduledProfile).not.toHaveBeenCalled();
    });

    it('re-reads and reloads the current profile after a late registration', async () => {
        listen.mockImplementation(async () => async () => {});
        const events = await load();
        await events.initSubscriptionEventListener();
        events.reconcileLateSubscriptionListener();
        expect(invalidateConfigsCache).toHaveBeenCalled();
        expect(emit).toHaveBeenCalledWith('subscription-updated', { name: null });
        // The core is not up yet: the reload waits for it.
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(reloadScheduledProfile).not.toHaveBeenCalled();
        events.subscriptionCoreReady();
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledWith(null, null, expect.any(Function)));
    });

    it('rebuilds the running profile once when a late registration and its save both wait', async () => {
        /** @type {(event: { payload?: unknown }) => void} */
        let dispatch = () => {};
        listen.mockImplementation(async (_event, handler) => { dispatch = handler; return async () => {}; });
        const events = await load();
        await events.initSubscriptionEventListener();
        events.reconcileLateSubscriptionListener();
        dispatch({ payload: { name: 'airport.yaml', profileChanged: true } });
        events.subscriptionCoreReady();
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledWith(null, null, expect.any(Function)));
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(reloadScheduledProfile).toHaveBeenCalledTimes(1);
    });

    it('retries a failed registration a bounded number of times', async () => {
        listen.mockRejectedValueOnce(new Error('IPC unavailable')).mockResolvedValueOnce(async () => {});
        const events = await load();
        await expect(events.registerSubscriptionEventListener({ attempts: 3, delayMs: 1 })).resolves.toBe(true);
        expect(listen).toHaveBeenCalledTimes(2);

        vi.resetModules();
        listen.mockReset();
        listen.mockRejectedValue(new Error('IPC unavailable'));
        const again = await load();
        await expect(again.registerSubscriptionEventListener({ attempts: 3, delayMs: 1 })).resolves.toBe(false);
        expect(listen).toHaveBeenCalledTimes(3);
    });
    it('waits only for the first startup attempt and reconciles a later one', async () => {
        listen.mockRejectedValueOnce(new Error('IPC unavailable')).mockResolvedValueOnce(async () => {});
        const events = await load();
        // The failure returns at once: the retry pauses do not hold the start.
        await expect(events.startSubscriptionEventListener({ timeoutMs: 1000, delayMs: 1 })).resolves.toBe(false);
        await vi.waitFor(() => expect(listen).toHaveBeenCalledTimes(2));
        // Registered after a gap: the saves meanwhile are re-read.
        await vi.waitFor(() => expect(emit).toHaveBeenCalledWith('subscription-updated', { name: null }));
        events.subscriptionCoreReady();
        await vi.waitFor(() => expect(reloadScheduledProfile).toHaveBeenCalledWith(null, null, expect.any(Function)));
    });

    it('stops retrying and reconciles nothing once the app shuts down', async () => {
        listen.mockRejectedValueOnce(new Error('IPC unavailable'))
            .mockRejectedValueOnce(new Error('IPC unavailable'))
            .mockResolvedValue(async () => {});
        const events = await load();
        await expect(events.startSubscriptionEventListener({ timeoutMs: 1000, delayMs: 20 })).resolves.toBe(false);
        // The background retry failed once too; shut down during its pause.
        await vi.waitFor(() => expect(listen).toHaveBeenCalledTimes(2));
        await events.cleanupSubscriptionEventListener();
        await new Promise((resolve) => setTimeout(resolve, 80));
        expect(listen).toHaveBeenCalledTimes(2);
        expect(emit).not.toHaveBeenCalled();
    });

    it('reconciles nothing when the first startup attempt registers in time', async () => {
        listen.mockResolvedValue(async () => {});
        const events = await load();
        await expect(events.startSubscriptionEventListener({ timeoutMs: 1000 })).resolves.toBe(true);
        events.subscriptionCoreReady();
        await new Promise((resolve) => setTimeout(resolve, 5));
        expect(emit).not.toHaveBeenCalled();
        expect(reloadScheduledProfile).not.toHaveBeenCalled();
    });

    it('registers nothing more when shut down while waiting for the first attempt', async () => {
        /** @type {(value: () => Promise<void>) => void} */
        let land = () => {};
        const unlisten = vi.fn(async () => {});
        listen.mockReturnValueOnce(new Promise((resolve) => { land = resolve; })).mockResolvedValue(async () => {});
        const events = await load();
        const started = events.startSubscriptionEventListener({ timeoutMs: 20, delayMs: 1 });
        await events.cleanupSubscriptionEventListener();
        await expect(started).resolves.toBe(false);
        land(unlisten);
        await new Promise((resolve) => setTimeout(resolve, 20));
        // No second registration for the ended session, and nothing reconciled.
        expect(listen).toHaveBeenCalledTimes(1);
        expect(emit).not.toHaveBeenCalled();
        expect(unlisten).toHaveBeenCalledTimes(1);
    });

    it('stops waiting for a stalled first attempt and reconciles when it lands', async () => {
        /** @type {(value: () => Promise<void>) => void} */
        let land = () => {};
        listen.mockReturnValueOnce(new Promise((resolve) => { land = resolve; }));
        const events = await load();
        await expect(events.startSubscriptionEventListener({ timeoutMs: 5 })).resolves.toBe(false);
        expect(emit).not.toHaveBeenCalled();
        land(async () => {});
        await vi.waitFor(() => expect(emit).toHaveBeenCalledWith('subscription-updated', { name: null }));
        expect(listen).toHaveBeenCalledTimes(1);
    });
});
