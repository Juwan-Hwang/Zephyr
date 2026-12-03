import { describe, it, expect, vi, afterEach } from 'vitest';
import {
    waitForStartupRebuild,
    shouldSkipStartupRebuild,
    shouldSkipStartupAutoApply,
} from './startup-rebuild.js';

afterEach(() => { vi.useRealTimers(); });

describe('startup rebuild skip predicates', () => {
    it('skips startup rebuild only when core is already running and Prism is confirmed for it', () => {
        expect(shouldSkipStartupRebuild({ already_running: true, prism_already_applied: true })).toBe(true);
        expect(shouldSkipStartupRebuild({ already_running: true, prism_already_applied: false })).toBe(false);
        expect(shouldSkipStartupRebuild({ already_running: false, prism_already_applied: true })).toBe(false);
        expect(shouldSkipStartupRebuild({ already_running: false, prism_already_applied: false })).toBe(false);
        expect(shouldSkipStartupRebuild({})).toBe(false);
        expect(shouldSkipStartupRebuild(null)).toBe(false);
        expect(shouldSkipStartupRebuild(undefined)).toBe(false);
    });

    it('skips one-shot startup auto-apply only when reattaching to an already-running core', () => {
        expect(shouldSkipStartupAutoApply({ already_running: true })).toBe(true);
        expect(shouldSkipStartupAutoApply({ already_running: false })).toBe(false);
        expect(shouldSkipStartupAutoApply({})).toBe(false);
        expect(shouldSkipStartupAutoApply(null)).toBe(false);
    });
});

describe('startup rebuild UI wait', () => {
    it('releases UI startup while preserving the original late recovery', async () => {
        vi.useFakeTimers();
        let finish;
        const restore = vi.fn();
        const rebuilding = new Promise((resolve) => { finish = resolve; }).then(restore);
        const waiting = waitForStartupRebuild(rebuilding);
        await vi.advanceTimersByTimeAsync(10_000);
        expect(await waiting).toBe(false);
        expect(restore).not.toHaveBeenCalled();
        finish({ hot_reload_success: true });
        await rebuilding;
        expect(restore).toHaveBeenCalledExactlyOnceWith({ hot_reload_success: true });
    });

    it('keeps the original late rejection handler after the UI deadline', async () => {
        vi.useFakeTimers();
        let reject;
        const report = vi.fn();
        const rebuilding = new Promise((_resolve, fail) => { reject = fail; }).catch(report);
        const waiting = waitForStartupRebuild(rebuilding);
        await vi.advanceTimersByTimeAsync(10_000);
        expect(await waiting).toBe(false);
        const error = new Error('late rebuild rejection');
        reject(error);
        await rebuilding;
        expect(report).toHaveBeenCalledExactlyOnceWith(error);
    });

    it('clears its deadline after a promptly completed rebuild', async () => {
        vi.useFakeTimers();
        expect(await waitForStartupRebuild(Promise.resolve())).toBe(true);
        expect(vi.getTimerCount()).toBe(0);
    });
});
