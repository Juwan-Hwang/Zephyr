import { describe, it, expect, vi } from 'vitest';

vi.mock('../api.js', async (importOriginal) => ({ ...(await importOriginal()), getConfig: vi.fn(), invoke: vi.fn() }));

import { getConfig, invoke } from '../api.js';
import { isValidIPv6, isValidDns, DEFAULT_DNS_CONFIG, createDnsReapply, dnsShownAfterFailure, buildDnsRewritePayload, applyDnsRewrite, rememberUnsavedDnsChoice, forgetUnsavedDnsChoice } from './dns-shared.js';

describe('isValidIPv6', () => {
    it('full address', () => expect(isValidIPv6('2001:0db8:85a3:0000:0000:8a2e:0370:7334')).toBe(true));
    it('abbreviated with ::', () => expect(isValidIPv6('::1')).toBe(true));
    it('loopback', () => expect(isValidIPv6('::1')).toBe(true));
    it('all zeros', () => expect(isValidIPv6('::')).toBe(true));
    it('mixed case', () => expect(isValidIPv6('2001:DB8::1')).toBe(true));
    it('single group without colon is not valid IPv6', () => expect(isValidIPv6('abcd')).toBe(false));
    it('rejects no colon', () => expect(isValidIPv6('192.168.1.1')).toBe(false));
    it('rejects multiple ::', () => expect(isValidIPv6('::1::2')).toBe(false));
    it('rejects too many groups', () => expect(isValidIPv6('1:2:3:4:5:6:7:8:9')).toBe(false));
    it('rejects invalid hex', () => expect(isValidIPv6('::gggg')).toBe(false));
    it('rejects empty', () => expect(isValidIPv6('')).toBe(false));
    it('rejects spaces', () => expect(isValidIPv6(':: 1')).toBe(false));
    it('rejects double colon with trailing', () => expect(isValidIPv6('::1::')).toBe(false));
    it('accepts 8 full groups', () => {
        expect(isValidIPv6('1:2:3:4:5:6:7:8')).toBe(true);
    });
    it('accepts 7 groups with ::', () => {
        expect(isValidIPv6('1:2:3:4:5:6::8')).toBe(true);
    });
});

describe('isValidDns', () => {
    describe('DoH (https://)', () => {
        it('valid DoH URL', () => expect(isValidDns('https://dns.google/dns-query')).toBe(true));
        it('valid DoH with port', () => expect(isValidDns('https://dns.google:443/dns-query')).toBe(true));
        it('valid Cloudflare', () => expect(isValidDns('https://cloudflare-dns.com/dns-query')).toBe(true));
        it('empty hostname', () => expect(isValidDns('https://')).toBe(false));
        it('invalid URL', () => expect(isValidDns('https://')).toBe(false));
        it('missing protocol', () => expect(isValidDns('dns.google/dns-query')).toBe(false));
    });

    describe('DoT (tls://)', () => {
        it('valid DoT with host', () => expect(isValidDns('tls://dns.google')).toBe(true));
        it('valid DoT with port', () => expect(isValidDns('tls://dns.google:853')).toBe(true));
        it('valid DoT with IPv4', () => expect(isValidDns('tls://8.8.8.8:853')).toBe(true));
        it('valid DoT with IPv6 bracket', () => expect(isValidDns('tls://[::1]:853')).toBe(true));
        it('valid DoT with IPv6 bare', () => expect(isValidDns('tls://[::1]')).toBe(true));
        it('rejects port 0', () => expect(isValidDns('tls://dns.google:0')).toBe(false));
        it('rejects port > 65535', () => expect(isValidDns('tls://dns.google:99999')).toBe(false));
        it('rejects empty host', () => expect(isValidDns('tls://')).toBe(false));
        it('rejects spaces', () => expect(isValidDns('tls://dns google')).toBe(false));
        it('rejects invalid IPv6 in bracket', () => {
            expect(isValidDns('tls://[::gg]:853')).toBe(false);
            expect(isValidDns('tls://[::1]:bad')).toBe(false);
            expect(isValidDns('tls://[::1')).toBe(false);
        });
    });

    describe('IPv4', () => {
        it('valid IPv4', () => expect(isValidDns('8.8.8.8')).toBe(true));
        it('valid IPv4 with port', () => expect(isValidDns('8.8.8.8:53')).toBe(true));
        it('rejects octet > 255', () => expect(isValidDns('256.1.1.1')).toBe(false));
        it('rejects negative', () => expect(isValidDns('-1.1.1.1')).toBe(false));
        it('rejects port 0', () => expect(isValidDns('8.8.8.8:0')).toBe(false));
        it('rejects empty', () => expect(isValidDns('')).toBe(false));
        it('rejects incomplete', () => expect(isValidDns('1.2.3')).toBe(false));
    });

    describe('IPv6', () => {
        it('valid IPv6 in brackets', () => expect(isValidDns('[::1]')).toBe(true));
        it('valid IPv6 with port', () => expect(isValidDns('[::1]:53')).toBe(true));
        it('rejects IPv6 without brackets', () => expect(isValidDns('::1')).toBe(false));
        it('rejects invalid IPv6 in brackets', () => expect(isValidDns('[::gg]')).toBe(false));
    });

    describe('invalid formats', () => {
        it('ftp protocol', () => expect(isValidDns('ftp://dns.google')).toBe(false));
        it('random string', () => expect(isValidDns('not-a-dns')).toBe(false));
        it('just spaces', () => expect(isValidDns('   ')).toBe(false));
    });
});

describe('DEFAULT_DNS_CONFIG', () => {
    it('has nameserver array', () => {
        expect(Array.isArray(DEFAULT_DNS_CONFIG.nameserver)).toBe(true);
        expect(DEFAULT_DNS_CONFIG.nameserver.length).toBeGreaterThan(0);
    });
    it('has fallback array', () => {
        expect(Array.isArray(DEFAULT_DNS_CONFIG.fallback)).toBe(true);
        expect(DEFAULT_DNS_CONFIG.fallback.length).toBeGreaterThan(0);
    });
    it('all nameservers are valid DNS', () => {
        for (const ns of DEFAULT_DNS_CONFIG.nameserver) {
            expect(isValidDns(ns)).toBe(true);
        }
    });
    it('all fallbacks are valid DNS', () => {
        for (const fb of DEFAULT_DNS_CONFIG.fallback) {
            expect(isValidDns(fb)).toBe(true);
        }
    });
});

describe('createDnsReapply', () => {
    const deferred = () => {
        /** @type {(v?: any) => void} */ let resolve = () => {};
        /** @type {(e?: any) => void} */ let reject = () => {};
        const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
        return { promise, resolve, reject };
    };

    it('re-applies and saves the saved choice', async () => {
        const apply = vi.fn(async () => {});
        const persist = vi.fn(async () => {});
        const setChecked = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true, apply, persist, setChecked });
        await r.run();
        expect(apply).toHaveBeenCalledTimes(1);
        expect(setChecked).toHaveBeenCalledWith(true);
        expect(persist).toHaveBeenCalledTimes(1);
    });

    it('a restore cancelled by a newer reload reports the newer restore\'s outcome', async () => {
        const savedRead = deferred();
        const apply = vi.fn(async () => {});
        const r = createDnsReapply({ isSaved: () => savedRead.promise, apply, persist: async () => {}, setChecked: vi.fn() });
        // The restart recovery's restore, still reading the saved choice.
        const recovery = r.run();
        // A reload nobody asked for replaces the config: cancel, then restore again.
        r.cancelRestores();
        const newer = r.run();
        savedRead.resolve(true);
        await expect(recovery).resolves.toBe(true);
        await expect(newer).resolves.toBe(true);
        expect(apply).toHaveBeenCalledTimes(1);
    });

    it('cancelling an active saved-choice read aborts its signal and follows the replacement restore', async () => {
        const firstRead = deferred();
        const firstStarted = deferred();
        /** @type {AbortSignal | null} */
        let firstSignal = null;
        let calls = 0;
        const apply = vi.fn(async () => {});
        const r = createDnsReapply({
            isSaved: (signal) => {
                if (++calls === 1) {
                    firstSignal = signal;
                    firstStarted.resolve(undefined);
                    return firstRead.promise;
                }
                return Promise.resolve(true);
            },
            apply,
            persist: async () => {},
            setChecked: vi.fn(),
        });
        const recovery = r.run();
        await firstStarted.promise;
        expect(firstSignal?.aborted).toBe(false);
        r.cancelRestores();
        expect(firstSignal?.aborted).toBe(true);
        const newer = r.run();
        firstRead.resolve(true);
        await expect(recovery).resolves.toBe(true);
        await expect(newer).resolves.toBe(true);
        expect(apply).toHaveBeenCalledTimes(1);
    });

    it('a restore cancelled with no newer restore still reports failure', async () => {
        const savedRead = deferred();
        const r = createDnsReapply({ isSaved: () => savedRead.promise, apply: vi.fn(async () => {}), persist: async () => {}, setChecked: vi.fn() });
        const restore = r.run();
        // An unconfirmed reload cancels restoration without queueing another.
        r.cancelRestores();
        savedRead.resolve(true);
        await expect(restore).resolves.toBe(false);
    });

    it('a cancelled restore follows a newer one that fails', async () => {
        const savedRead = deferred();
        const r = createDnsReapply({
            isSaved: () => savedRead.promise,
            apply: async () => { throw new Error('DNS update outcome is unconfirmed; restart the core, then retry'); },
            persist: async () => {},
            setChecked: vi.fn(),
        });
        const restore = r.run();
        r.cancelRestores();
        const newer = r.run();
        savedRead.resolve(true);
        await expect(newer).resolves.toBe(false);
        await expect(restore).resolves.toBe(false);
    });

    it('reports a saved rewrite it could not apply', async () => {
        const onError = vi.fn();
        const setChecked = vi.fn();
        const r = createDnsReapply({
            isSaved: async () => true,
            apply: async () => { throw new Error('core down'); },
            persist: async () => {},
            setChecked,
            onError,
            wait: async () => {},
        });
        await expect(r.run()).resolves.toBe(false);
        expect(setChecked).toHaveBeenCalledWith(false);
        expect(onError).toHaveBeenCalledTimes(1);
        const off = createDnsReapply({ isSaved: async () => false, apply: vi.fn(), persist: vi.fn(), setChecked: vi.fn() });
        await expect(off.run()).resolves.toBe(true);
    });

    it('keeps a prior confirmed overlay when a later queued restore is refused', async () => {
        let confirmed = false;
        const apply = vi.fn().mockResolvedValueOnce(undefined).mockRejectedValue(new Error('refused'));
        const setChecked = vi.fn((checked) => { confirmed = checked; });
        const r = createDnsReapply({ isSaved: async () => true, apply, persist: vi.fn(),
            setChecked, confirmedState: () => confirmed, wait: async () => {} });
        const first = r.run();
        const second = r.run();
        await expect(first).resolves.toBe(true);
        await expect(second).resolves.toBe(false);
        expect(setChecked.mock.calls).toEqual([[true], [true]]);
    });

    it('a user toggle waits for a dispatched restore write before sending its own change', async () => {
        const pending = deferred();
        const order = /** @type {string[]} */ ([]);
        const persist = vi.fn(async () => {});
        const setChecked = vi.fn();
        const r = createDnsReapply({
            isSaved: async () => true,
            apply: async (signal, beforeDispatch) => {
                beforeDispatch();
                order.push('apply');
                signal.addEventListener('abort', () => order.push('aborted'), { once: true });
                await pending.promise;
                order.push('applied');
            },
            persist,
            setChecked,
        });
        const run = r.run();
        await new Promise((res) => setTimeout(res, 0));
        const off = r.userChange(async () => { order.push('disable'); });
        try {
            await Promise.resolve(); await Promise.resolve();
            expect(order).toEqual(['apply']);
        } finally { pending.resolve(); }
        await expect(run).resolves.toBe(false);
        await off;
        expect(order).toEqual(['apply', 'applied', 'disable']);
        expect(setChecked).not.toHaveBeenCalled();
        expect(persist).not.toHaveBeenCalled();
    });

    it('keeps the rewrite off when the saved choice does not request restoration', async () => {
        const setChecked = vi.fn();
        const apply = vi.fn();
        const persist = vi.fn();
        const r = createDnsReapply({ isSaved: async () => false, apply, persist, setChecked });
        await expect(r.run()).resolves.toBe(true);
        expect(setChecked).toHaveBeenCalledExactlyOnceWith(false);
        expect(apply).not.toHaveBeenCalled();
        expect(persist).not.toHaveBeenCalled();
    });

    it('adopts a dispatched restore success after the preparation deadline', async () => {
        vi.useFakeTimers();
        const pending = deferred();
        const persist = vi.fn();
        const setChecked = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true,
            apply: async (_signal, dispatch) => { dispatch(); await pending.promise; },
            persist, setChecked });
        const restoring = r.run();
        try {
            await vi.advanceTimersByTimeAsync(26_000);
            expect(setChecked).not.toHaveBeenCalled();
            pending.resolve();
            await expect(restoring).resolves.toBe(true);
            expect(setChecked).toHaveBeenCalledExactlyOnceWith(true);
            expect(persist).toHaveBeenCalledOnce();
            expect(persist.mock.calls[0][0].aborted).toBe(false);
        } finally {
            pending.resolve();
            try { await restoring; }
            finally { vi.useRealTimers(); }
        }
    });

    it.each(['retry', 'superseded', 'expired'])('handles definite contention returned after preparation expires: %s', async (caseName) => {
        vi.useFakeTimers();
        const pending = deferred();
        const apply = vi.fn(async (_signal, dispatch) => { dispatch(); });
        apply.mockImplementationOnce(async (_signal, dispatch) => { dispatch(); await pending.promise; });
        const setChecked = vi.fn();
        const persist = vi.fn(async () => {});
        const onError = vi.fn();
        const r = createDnsReapply({
            isSaved: async () => { await new Promise((resolve) => setTimeout(resolve, 24_000)); return true; },
            apply, persist, setChecked, onError,
        });
        const restoring = r.run();
        let newer;
        try {
            await vi.advanceTimersByTimeAsync(caseName === 'expired' ? 61_000 : 26_000);
            expect(apply).toHaveBeenCalledOnce();
            if (caseName === 'superseded') newer = r.userChange(async () => {});
            pending.reject(new Error('Proxy mode is changing; retry the runtime update'));
            await vi.advanceTimersByTimeAsync(2000);
            await expect(restoring).resolves.toBe(caseName === 'retry');
            await newer;
            expect(apply).toHaveBeenCalledTimes(caseName === 'retry' ? 2 : 1);
            if (caseName === 'retry') {
                expect(setChecked).toHaveBeenCalledExactlyOnceWith(true);
                expect(persist).toHaveBeenCalledOnce();
                expect(onError).not.toHaveBeenCalled();
            } else expect(persist).not.toHaveBeenCalled();
        } finally {
            r.cancelRestores();
            pending.resolve();
            try {
                await vi.advanceTimersByTimeAsync(2000);
                await restoring;
                await newer;
            } finally {
                vi.clearAllTimers();
                vi.useRealTimers();
            }
        }
    });

    it('keeps a dispatched write serialized past the preparation deadline', async () => {
        vi.useFakeTimers();
        const pending = deferred();
        const next = vi.fn(async () => {});
        const r = createDnsReapply({ isSaved: async () => true,
            apply: async (_signal, dispatch) => { dispatch(); await pending.promise; },
            persist: vi.fn(), setChecked: vi.fn() });
        const restoring = r.run();
        let queued;
        try {
            await vi.advanceTimersByTimeAsync(0);
            queued = r.userChange(next);
            await vi.advanceTimersByTimeAsync(25_001);
            expect(next).not.toHaveBeenCalled();
        } finally {
            pending.resolve();
            try { await restoring; await queued; }
            finally { vi.useRealTimers(); }
        }
        expect(next).toHaveBeenCalledOnce();
    });

    it('stops retrying once the user changes the toggle', async () => {
        const apply = vi.fn(async () => { throw new Error('core down'); });
        const setChecked = vi.fn();
        /** @type {() => void} */ let tick = () => {};
        const wait = () => new Promise((res) => { tick = () => res(undefined); });
        const r = createDnsReapply({ isSaved: async () => true, apply, persist: async () => {}, setChecked, wait });
        const run = r.run();
        await new Promise((res) => setTimeout(res, 0));
        const change = r.userChange(async () => {});
        tick();
        await run; await change;
        expect(apply).toHaveBeenCalledTimes(1);
        expect(setChecked).not.toHaveBeenCalled();
    });

    it('tells a toggle whether a newer one has been queued since', async () => {
        const r = createDnsReapply({ isSaved: async () => false, apply: async () => {}, persist: async () => {}, setChecked: vi.fn() });
        const first = deferred();
        /** @type {boolean[]} */ const seen = [];
        const a = r.userChange(async (isLatest) => { await first.promise; seen.push(isLatest()); });
        const b = r.userChange(async (isLatest) => { seen.push(isLatest()); });
        first.resolve();
        await a; await b;
        expect(seen).toEqual([false, true]);
    });

    it('cancels automatic restoration without superseding pending user feedback', async () => {
        const gate = deferred();
        const apply = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true, apply, persist: vi.fn(), setChecked: vi.fn() });
        let stillLatest = false;
        const user = r.userChange(async (isLatest) => { await gate.promise; stillLatest = isLatest(); });
        const restore = r.run();
        r.cancelRestores();
        gate.resolve();
        await user;
        await expect(restore).resolves.toBe(false);
        expect(stillLatest).toBe(true);
        expect(apply).not.toHaveBeenCalled();
    });

    it('does not retry an unconfirmed native write as a missing-base failure', async () => {
        const error = new Error('DNS update outcome is unconfirmed; reload or restart the core, then retry');
        const apply = vi.fn(async (_signal, beforeDispatch) => { beforeDispatch(); throw error; });
        const onError = vi.fn();
        const setChecked = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true, apply, persist: vi.fn(), setChecked, onError });
        await expect(r.run()).resolves.toBe(false);
        expect(apply).toHaveBeenCalledOnce();
        expect(onError).toHaveBeenCalledWith(error);
        expect(setChecked).not.toHaveBeenCalled();
    });

    it('keeps a toggle the latest when saved servers are applied after it', async () => {
        const r = createDnsReapply({ isSaved: async () => false, apply: async () => {}, persist: async () => {}, setChecked: vi.fn() });
        const first = deferred();
        /** @type {boolean[]} */ const seen = [];
        const off = r.userChange(async (isLatest) => { await first.promise; seen.push(isLatest()); });
        /** @type {string[]} */ const order = [];
        const servers = r.serversChange(async () => { order.push('servers'); });
        first.resolve();
        await off; await servers;
        expect(seen).toEqual([true]);
        expect(order).toEqual(['servers']);
    });

    it('supersedes server-edit feedback only when a newer toggle is queued', async () => {
        const gate = deferred();
        const seen = [];
        const r = createDnsReapply({ isSaved: async () => false, apply: vi.fn(), persist: vi.fn(), setChecked: vi.fn() });
        const edit = r.serversChange(async (isLatest) => {
            seen.push(isLatest());
            await gate.promise;
            seen.push(isLatest());
        });
        await Promise.resolve(); await Promise.resolve();
        const change = r.userChange(async () => {});
        gate.resolve();
        await edit; await change;
        expect(seen).toEqual([true, false]);
    });

    it('reports a failed settings read instead of rejecting, and applies nothing', async () => {
        const apply = vi.fn(async () => {});
        const onError = vi.fn();
        const r = createDnsReapply({ isSaved: async () => { throw new Error('ipc'); }, apply, persist: async () => {}, setChecked: vi.fn(), onError });
        await expect(r.run()).resolves.toBe(false);
        expect(apply).not.toHaveBeenCalled();
        expect(onError).toHaveBeenCalledTimes(1);
    });

    it('does not confirm an unapplied saved choice when a newer toggle supersedes the read', async () => {
        const saved = deferred();
        const reading = deferred();
        const apply = vi.fn();
        const setChecked = vi.fn();
        const r = createDnsReapply({ isSaved: () => { reading.resolve(); return saved.promise; }, apply, persist: vi.fn(), setChecked });
        const restore = r.run();
        await reading.promise;
        const change = r.userChange(async () => false);
        saved.resolve(true);
        await expect(restore).resolves.toBe(false);
        await change;
        expect(apply).not.toHaveBeenCalled();
        expect(setChecked).not.toHaveBeenCalled();
    });

    it.each(['read', 'apply'])('releases the restore queue after a stuck preparation %s and ignores late completion', async (stalled) => {
        vi.useFakeTimers();
        const pending = deferred();
        const apply = vi.fn((signal) => stalled === 'apply' ? pending.promise : Promise.resolve(signal));
        const persist = vi.fn();
        const setChecked = vi.fn();
        const next = vi.fn(async () => {});
        const r = createDnsReapply({ isSaved: () => stalled === 'read' ? pending.promise : Promise.resolve(true), apply, persist, setChecked });
        try {
            const restore = r.run();
            await vi.advanceTimersByTimeAsync(0);
            const queued = r.serversChange(next);
            await vi.advanceTimersByTimeAsync(25_000);
            await expect(restore).resolves.toBe(false);
            await queued;
            expect(next).toHaveBeenCalledOnce();
            if (stalled === 'apply') expect(apply.mock.calls[0][0].aborted).toBe(true);
            pending.resolve(true);
            await vi.advanceTimersByTimeAsync(0);
            if (stalled === 'read') expect(apply).not.toHaveBeenCalled();
            expect(persist).not.toHaveBeenCalled();
            expect(setChecked).toHaveBeenCalledExactlyOnceWith(false);
        } finally { vi.useRealTimers(); }
    });

    it('reconciles a dispatched restore refusal after its deadline', async () => {
        vi.useFakeTimers();
        const pending = deferred();
        const setChecked = vi.fn();
        const persist = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true,
            apply: async (_signal, dispatch) => { dispatch(); await pending.promise; },
            persist, setChecked, confirmedState: () => false });
        const restore = r.run();
        try {
            await vi.advanceTimersByTimeAsync(26_000);
            pending.reject(new Error('refused'));
            await expect(restore).resolves.toBe(false);
            expect(setChecked).toHaveBeenCalledExactlyOnceWith(false);
            expect(persist).not.toHaveBeenCalled();
        } finally { vi.useRealTimers(); }
    });

    it.each(['Subscription fallback is active; retry the runtime update', 'Subscription mode restoration is pending; retry the runtime update'])('restores after mode contention outlasts the ordinary retry window: %s', async (message) => {
        vi.useFakeTimers();
        const started = Date.now();
        const apply = vi.fn(async (_signal, dispatch) => {
            dispatch();
            if (Date.now() - started < 30_000) throw new Error(message);
        });
        const setChecked = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true, apply, persist: vi.fn(), setChecked });
        const restore = r.run();
        try {
            await vi.advanceTimersByTimeAsync(30_000);
            await expect(restore).resolves.toBe(true);
            expect(setChecked).toHaveBeenCalledExactlyOnceWith(true);
        } finally { vi.useRealTimers(); }
    });

    it('bounds subscription fallback contention and returns to the confirmed state', async () => {
        vi.useFakeTimers();
        const apply = vi.fn(async (_signal, beforeDispatch) => { beforeDispatch(); throw new Error('Subscription fallback is active; retry the runtime update'); });
        const setChecked = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true, apply, persist: vi.fn(), setChecked });
        const restore = r.run();
        try {
            await vi.advanceTimersByTimeAsync(60_000);
            await expect(restore).resolves.toBe(false);
            expect(setChecked).toHaveBeenCalledExactlyOnceWith(false);
        } finally { vi.useRealTimers(); }
    });

    it('keeps the contention bound when the wall clock moves backwards', async () => {
        vi.useFakeTimers();
        const apply = vi.fn(async (_signal, beforeDispatch) => { beforeDispatch(); throw new Error('Subscription fallback is active; retry the runtime update'); });
        const setChecked = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true, apply, persist: vi.fn(), setChecked });
        const restore = r.run();
        try {
            await vi.advanceTimersByTimeAsync(2000);
            vi.setSystemTime(Date.now() - 3_600_000);
            await vi.advanceTimersByTimeAsync(58_000);
            await expect(restore).resolves.toBe(false);
            expect(setChecked).toHaveBeenCalledExactlyOnceWith(false);
        } finally { vi.useRealTimers(); }
    });

    it('releases the restore wait while a dispatched preference save retains its separate write queue', async () => {
        vi.useFakeTimers();
        const pending = deferred();
        const onError = vi.fn();
        const next = vi.fn(async () => {});
        const persist = vi.fn((/** @type {AbortSignal} */ _signal) => pending.promise);
        const r = createDnsReapply({ isSaved: async () => true, apply: async () => {}, persist, setChecked: vi.fn(), onError });
        const restore = r.run();
        const queued = r.serversChange(next);
        try {
            await vi.advanceTimersByTimeAsync(5000);
            await expect(restore).resolves.toBe(true);
            await queued;
            expect(next).toHaveBeenCalledOnce();
            expect(persist.mock.calls[0][0].aborted).toBe(true);
            expect(onError).toHaveBeenCalledWith(expect.objectContaining({ message: expect.stringContaining('saving its preference timed out') }));
        } finally {
            pending.resolve();
            try { await restore; await queued; }
            finally { vi.useRealTimers(); }
        }
    });

    it('keeps the switch on when only saving the choice fails', async () => {
        const apply = vi.fn(async () => {});
        const setChecked = vi.fn();
        const onError = vi.fn();
        const r = createDnsReapply({ isSaved: async () => true, apply, persist: async () => { throw new Error('disk'); }, setChecked, onError, wait: async () => {} });
        await r.run();
        expect(apply).toHaveBeenCalledTimes(1);
        expect(setChecked.mock.calls).toEqual([[true]]);
        expect(onError).toHaveBeenCalledTimes(1);
    });
    it('runs the startup sync in turn with restart re-applies', async () => {
        const order = [];
        const gate = deferred();
        const r = createDnsReapply({
            isSaved: async () => true,
            apply: async () => { await gate.promise; order.push('reapply'); },
            persist: async () => {},
            setChecked: (v) => order.push(`checked:${v}`),
        });
        const restart = r.run();
        const startup = r.initial(async () => { order.push('startup'); });
        await Promise.resolve();
        expect(order).toEqual([]);
        gate.resolve();
        await Promise.all([restart, startup]);
        expect(order).toEqual(['reapply', 'checked:true', 'startup']);
    });
});

describe('dnsShownAfterFailure', () => {
    it('keeps the earlier rewrite choice without interpreting profile DNS', async () => {
        forgetUnsavedDnsChoice();
        vi.mocked(getConfig).mockClear();
        vi.mocked(getConfig).mockResolvedValue({ dns: { enable: true } });
        expect(await dnsShownAfterFailure(true, false)).toBe(false);
        expect(await dnsShownAfterFailure(false, true)).toBe(true);
        expect(getConfig).not.toHaveBeenCalled();
    });

    it('falls back to the state before the toggle', async () => {
        forgetUnsavedDnsChoice();
        expect(await dnsShownAfterFailure(false)).toBe(true);
        expect(await dnsShownAfterFailure(true)).toBe(false);
    });

    it('preserves an earlier applied choice that could not be saved', async () => {
        rememberUnsavedDnsChoice(false);
        try {
            expect(await dnsShownAfterFailure(true, true)).toBe(false);
        } finally {
            forgetUnsavedDnsChoice();
        }
    });
});

describe('buildDnsRewritePayload', () => {
    it('applies DNS through the native runtime overlay command', async () => {
        vi.mocked(invoke).mockClear();
        vi.mocked(invoke).mockImplementation(async (command) => command === 'speed_test_ready_generation' ? 7 : undefined);
        await applyDnsRewrite(DEFAULT_DNS_CONFIG);
        expect(vi.mocked(invoke).mock.calls.map(([command]) => command)).toEqual(['speed_test_ready_generation', 'apply_runtime_dns']);
        expect(invoke).toHaveBeenCalledWith('apply_runtime_dns', {
            enabled: true,
            generation: 7,
            dns: expect.objectContaining({ enable: true, nameserver: DEFAULT_DNS_CONFIG.nameserver }),
        });
    });
    it('uses the servers it is given instead of the saved ones', async () => {
        vi.mocked(invoke).mockResolvedValue({ dns_nameservers: ['https://custom/dns-query'], dns_fallbacks: ['1.1.1.1'] });
        const payload = /** @type {any} */ (await buildDnsRewritePayload(DEFAULT_DNS_CONFIG));
        expect(payload.dns.nameserver).toEqual(DEFAULT_DNS_CONFIG.nameserver);
        expect(payload.dns.fallback).toEqual(DEFAULT_DNS_CONFIG.fallback);
        const saved = /** @type {any} */ (await buildDnsRewritePayload());
        expect(saved.dns.nameserver).toEqual(['https://custom/dns-query']);
    });

    it('fails rather than applying the defaults when the saved servers cannot be read', async () => {
        vi.mocked(invoke).mockRejectedValueOnce(new Error('ipc down'));
        await expect(buildDnsRewritePayload()).rejects.toThrow('ipc down');
    });
});
