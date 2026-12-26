import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import {
    ConnectionState,
    setWsSecret,
    setWsBaseUrl,
    replaceTrafficSession,
    onConnectionLost,
    forceReconnect,
    isTrafficConnected,
    getConnectionState,
    connectTraffic,
} from './websocket.js';

// ═══════════════════════════════════════════════════════════════════════════════
//  ConnectionState enum
// ═══════════════════════════════════════════════════════════════════════════════

describe('ConnectionState', () => {
    it('has correct values', () => {
        expect(ConnectionState.DISCONNECTED).toBe(0);
        expect(ConnectionState.CONNECTING).toBe(1);
        expect(ConnectionState.CONNECTED).toBe(2);
        expect(ConnectionState.RECONNECTING).toBe(3);
    });

    it('is frozen', () => {
        expect(Object.isFrozen(ConnectionState)).toBe(true);
    });

    it('has exactly 4 states', () => {
        expect(Object.keys(ConnectionState)).toHaveLength(4);
    });

    it('values are sequential integers', () => {
        const values = Object.values(ConnectionState).sort((a, b) => a - b);
        expect(values).toEqual([0, 1, 2, 3]);
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  setWsSecret
// ═══════════════════════════════════════════════════════════════════════════════

describe('setWsSecret', () => {
    it('sets secret without error', () => {
        expect(() => setWsSecret('test-secret')).not.toThrow();
    });

    it('handles empty string', () => {
        expect(() => setWsSecret('')).not.toThrow();
    });

    it('handles falsy values', () => {
        expect(() => setWsSecret(/** @type {any} */ (null))).not.toThrow();
        expect(() => setWsSecret(/** @type {any} */ (undefined))).not.toThrow();
    });

    it('is a function', () => {
        expect(typeof setWsSecret).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  setWsBaseUrl
// ═══════════════════════════════════════════════════════════════════════════════

describe('setWsBaseUrl', () => {
    it('sets URL without error', () => {
        expect(() => setWsBaseUrl('ws://127.0.0.1:9090')).not.toThrow();
    });

    it('handles wss:// URLs', () => {
        expect(() => setWsBaseUrl('wss://example.com:9090')).not.toThrow();
    });

    it('is a function', () => {
        expect(typeof setWsBaseUrl).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  onConnectionLost
// ═══════════════════════════════════════════════════════════════════════════════

describe('onConnectionLost', () => {
    it('accepts a callback without error', () => {
        expect(() => onConnectionLost(() => {})).not.toThrow();
    });

    it('accepts null without error', () => {
        expect(() => onConnectionLost(/** @type {any} */ (null))).not.toThrow();
    });

    it('is a function', () => {
        expect(typeof onConnectionLost).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  getConnectionState
// ═══════════════════════════════════════════════════════════════════════════════

describe('getConnectionState', () => {
    it('returns DISCONNECTED initially', () => {
        expect(getConnectionState()).toBe(ConnectionState.DISCONNECTED);
    });

    it('returns a ConnectionState value', () => {
        const state = getConnectionState();
        expect(Object.values(ConnectionState)).toContain(state);
    });

    it('is a function', () => {
        expect(typeof getConnectionState).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  isTrafficConnected
// ═══════════════════════════════════════════════════════════════════════════════

describe('isTrafficConnected', () => {
    it('returns false when no connection handle exists', () => {
        expect(isTrafficConnected()).toBe(false);
    });

    it('returns a boolean', () => {
        expect(typeof isTrafficConnected()).toBe('boolean');
    });

    it('is a function', () => {
        expect(typeof isTrafficConnected).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  forceReconnect
// ═══════════════════════════════════════════════════════════════════════════════

describe('forceReconnect', () => {
    it('does not throw when no connection handle exists', () => {
        expect(() => forceReconnect()).not.toThrow();
    });

    it('is a function', () => {
        expect(typeof forceReconnect).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  connectTraffic
// ═══════════════════════════════════════════════════════════════════════════════

describe('connectTraffic', () => {
    /** @type {any} */
    let handle;

    beforeEach(() => {
        vi.stubGlobal('fetch', vi.fn(() => new Promise(() => {})));
    });

    afterEach(() => {
        vi.unstubAllGlobals();
        if (handle) {
            handle.close();
            handle = null;
        }
    });

    it('returns a handle object', () => {
        handle = connectTraffic(() => {});
        expect(handle).toBeDefined();
        expect(typeof handle).toBe('object');
    });

    it('handle has close method', () => {
        handle = connectTraffic(() => {});
        expect(typeof handle.close).toBe('function');
    });

    it('handle has reconnect method', () => {
        handle = connectTraffic(() => {});
        expect(typeof handle.reconnect).toBe('function');
    });

    it('handle has isMaxRetriesReached method', () => {
        handle = connectTraffic(() => {});
        expect(typeof handle.isMaxRetriesReached).toBe('function');
    });

    it('close can be called without error', () => {
        handle = connectTraffic(() => {});
        expect(() => handle.close()).not.toThrow();
    });

    it('isMaxRetriesReached returns false initially', () => {
        handle = connectTraffic(() => {});
        expect(handle.isMaxRetriesReached()).toBe(false);
    });

    it('after close, isTrafficConnected returns false', () => {
        handle = connectTraffic(() => {});
        handle.close();
        expect(isTrafficConnected()).toBe(false);
    });

    it('is a function', () => {
        expect(typeof connectTraffic).toBe('function');
    });
});

// ═══════════════════════════════════════════════════════════════════════════════
//  Module exports
// ═══════════════════════════════════════════════════════════════════════════════

describe('websocket exports', () => {
    it('exports ConnectionState as frozen object', () => {
        expect(ConnectionState).toBeDefined();
        expect(Object.isFrozen(ConnectionState)).toBe(true);
    });

    it('exports setWsSecret', () => {
        expect(typeof setWsSecret).toBe('function');
    });

    it('exports setWsBaseUrl', () => {
        expect(typeof setWsBaseUrl).toBe('function');
    });

    it('exports onConnectionLost', () => {
        expect(typeof onConnectionLost).toBe('function');
    });

    it('exports forceReconnect', () => {
        expect(typeof forceReconnect).toBe('function');
    });

    it('exports isTrafficConnected', () => {
        expect(typeof isTrafficConnected).toBe('function');
    });

    it('exports getConnectionState', () => {
        expect(typeof getConnectionState).toBe('function');
    });

    it('exports connectTraffic', () => {
        expect(typeof connectTraffic).toBe('function');
    });
});

describe('traffic session isolation', () => {
    let handle;
    beforeEach(() => vi.useFakeTimers());
    afterEach(() => {
        handle?.close();
        vi.restoreAllMocks();
        vi.useRealTimers();
        vi.unstubAllGlobals();
        setWsSecret('');
        setWsBaseUrl('ws://127.0.0.1:9090');
    });

    it('ignores already queued retries and heartbeats when credentials change', async () => {
        const timers = vi.spyOn(globalThis, 'setTimeout');
        const pending = () => new Promise(() => {});
        const fetcher = vi.fn().mockRejectedValueOnce(new Error('offline'))
            .mockResolvedValue({ ok: true, body: { getReader: () => ({ read: pending }) } });
        vi.stubGlobal('fetch', fetcher);
        handle = connectTraffic(vi.fn());
        await vi.advanceTimersByTimeAsync(0);
        const [retry] = timers.mock.calls.find(([, delay]) => delay === 1000);
        handle.reconnect();
        await vi.advanceTimersByTimeAsync(0);
        const [heartbeat] = timers.mock.calls.find(([, delay]) => delay === 30_000);
        setWsBaseUrl('ws://127.0.0.1:9002');
        setWsSecret('second');
        handle.reconnect();
        await vi.advanceTimersByTimeAsync(0);
        retry();
        heartbeat();
        expect(fetcher).toHaveBeenCalledTimes(3);
        const [url, request] = fetcher.mock.calls.at(-1);
        expect(url).toBe('http://127.0.0.1:9002/traffic');
        expect(request.headers.Authorization).toBe('Bearer second');
        expect(request.signal.aborted).toBe(false);
        expect(getConnectionState()).toBe(ConnectionState.CONNECTED);
    });

    it('parks a subscription without a controller and resumes only on the replacement', async () => {
        const pending = Promise.withResolvers();
        const fetcher = vi.fn().mockResolvedValue({ ok: true, body: { getReader: () => ({ read: () => pending.promise }) } });
        vi.stubGlobal('fetch', fetcher);
        handle = connectTraffic(vi.fn());
        await vi.advanceTimersByTimeAsync(0);
        replaceTrafficSession(null);
        handle.reconnect();
        forceReconnect();
        await vi.advanceTimersByTimeAsync(60_000);
        expect(fetcher).toHaveBeenCalledTimes(1);
        expect(fetcher.mock.calls[0][1].signal.aborted).toBe(true);
        expect(isTrafficConnected()).toBe(false);
        expect(getConnectionState()).toBe(ConnectionState.DISCONNECTED);
        replaceTrafficSession({ port: 9105, secret: 'rotated' });
        await vi.advanceTimersByTimeAsync(0);
        expect(fetcher).toHaveBeenCalledTimes(2);
        const [url, request] = fetcher.mock.calls.at(-1);
        expect(url).toBe('http://127.0.0.1:9105/traffic');
        expect(request.headers.Authorization).toBe('Bearer rotated');
        expect(isTrafficConnected()).toBe(true);
    });

    it('retires a late read and a stale handle without closing the new session', async () => {
        let finish;
        const read = () => new Promise(resolve => { finish = resolve; });
        const fetcher = vi.fn().mockResolvedValue({ ok: true, body: { getReader: () => ({ read }) } });
        vi.stubGlobal('fetch', fetcher);
        const old = vi.fn();
        const stale = connectTraffic(old);
        await vi.advanceTimersByTimeAsync(0);
        const late = finish;
        handle = connectTraffic(vi.fn());
        await vi.advanceTimersByTimeAsync(0);
        stale.close();
        stale.reconnect();
        late({ done: false, value: new TextEncoder().encode('{"up":1,"down":1}\n') });
        await vi.advanceTimersByTimeAsync(0);
        expect(old).not.toHaveBeenCalled();
        expect(fetcher).toHaveBeenCalledTimes(2);
        expect(getConnectionState()).toBe(ConnectionState.CONNECTED);
    });
});
