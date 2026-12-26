import { afterEach, expect, it, vi } from 'vitest';
import { COMMANDS } from '@zephyr/shared';

afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    vi.resetModules();
});

it('keeps exception details out of IPC and console and deduplicates by category', async () => {
    const invoke = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal('window', { __TAURI_INTERNALS__: { invoke } });
    const sink = vi.spyOn(console, 'error').mockImplementation(() => {});
    const { apiLogger } = await import('./logger.js');
    const serialize = vi.fn();
    apiLogger.error(new Error('https://secret.invalid/'), { toJSON: serialize });
    apiLogger.error('password');
    expect(serialize).not.toHaveBeenCalled();
    expect(JSON.stringify(sink.mock.calls)).not.toMatch(/secret|password/);
    expect(invoke.mock.calls).toEqual([[COMMANDS.WRITE_FRONTEND_LOG, { level: 'error', source: 'console' }]]);
});
