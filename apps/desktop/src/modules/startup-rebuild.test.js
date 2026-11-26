import { describe, it, expect, vi, afterEach } from 'vitest';
import { waitForStartupRebuild } from './startup-rebuild.js';

afterEach(() => { vi.useRealTimers(); });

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
