// @ts-check
/**
 * Shared DNS logic — single source of truth for DNS configuration,
 * validation, rewrite payload construction, and toggle UI initialization.
 *
 * Consumed by both settings.js and dns.js to eliminate code duplication.
 *
 * @module ui/dns-shared
 */

import { invoke } from '../api.js';
import { closeAllConnections, getConfig } from '../kernel-client.js';
import { dnsLogger } from '../utils/logger.js';
import { showNotification } from './notifications.js';
import { invalidateSettingsCache } from './cache.js';
import { translations, currentLang } from '../i18n.js';
import { COMMANDS } from '@zephyr/shared';
import { createFocusTrap } from '../utils/focus-trap.js';
import { Bus, Events } from './events.js';
import { appStore } from './state.js';
import { getSetting, saveSettingChecked, saveSettingsChecked } from './settings-helpers.js';
import { pasteWithFeedback } from '../utils/clipboard.js';
import { queueSmartConfigWrite } from './settings/auto-switch.js';
import { createSerialQueue } from '../utils/sequential.js';
import { dialogEnter, dialogLeave } from './dialog-motion.js';

// ---------------------------------------------------------------------------
//  DNS bootstrap constants
// ---------------------------------------------------------------------------
//
//  These IP addresses MUST be raw IPs (not hostnames).  mihomo uses them as
//  "default-nameserver" to resolve DoH/DoT server domains (e.g. dns.google).
//  Using a hostname here would create a circular dependency: you need DNS to
//  reach the DoH server, but you need the DoH server to resolve its own name.
//
//  All four are well-known public DNS resolvers with decades of stable service.

/** @type {readonly string[]} */
const BOOTSTRAP_DNS_SERVERS = Object.freeze([
    '223.5.5.5',    // NOSONAR — AliDNS (Alibaba), bootstrap resolver must be raw IP
    '119.29.29.29', // NOSONAR — DNSPod (Tencent), bootstrap resolver must be raw IP
    '1.1.1.1',      // NOSONAR — Cloudflare DNS, bootstrap resolver must be raw IP
    '8.8.8.8',      // NOSONAR — Google Public DNS, bootstrap resolver must be raw IP
]);

/**
 * RFC 2544 benchmarking range subnet (198.18.0.0/16) — non-routable on the
 * public internet.  mihomo uses it for fake-ip mode: real queries get
 * synthetic IPs from this range, which are intercepted and resolved
 * internally.
 */
const FAKE_IP_RANGE = '198.18.0.0/16'; // NOSONAR — RFC 2544 benchmark range, non-routable


// ---------------------------------------------------------------------------
//  Helper: DNS rewrite enabled state (default true for new users)
// ---------------------------------------------------------------------------

/**
 * Check if DNS rewrite is saved as enabled in settings.json.
 * Default to true for new users (security feature).
 * @param {AbortSignal} [signal]
 * @returns {Promise<boolean>}
 */
async function isDnsRewriteSavedEnabled(signal) {
    const revision = dnsChoiceRevision;
    const saved = await getSetting('dns_rewrite_enabled', null);
    if (saved !== null) {
        return saved;
    }
    // Migrate from legacy localStorage.dnsRewrite
    const legacy = localStorage.getItem('dnsRewrite');
    if (legacy !== null) {
        const enabled = legacy === 'true';
        let eligible = false;
        const current = () => {
            eligible = !signal?.aborted && revision === dnsChoiceRevision;
            return eligible;
        };
        if (current()) {
            try {
                await saveSettingChecked('dns_rewrite_enabled', enabled, current);
                if (eligible && current() && localStorage.getItem('dnsRewrite') === legacy) localStorage.removeItem('dnsRewrite');
            } catch (error) { dnsLogger.warn('Could not migrate the DNS preference', error); }
        }
        return enabled;
    }
    return true; // Default
}

/**
 * Re-applies the saved DNS rewrite after the running config was replaced.
 * Runs and user toggles share one queue, so their patches never interleave,
 * and a toggle cancels a re-apply that has not finished: it never turns the
 * rewrite back on, or saves it as on, after the user turned it off.
 * @param {{
 *   isSaved: (signal: AbortSignal) => Promise<boolean>,
 *   apply: (signal: AbortSignal, beforeDispatch: () => void) => Promise<unknown>,
 *   persist: (signal: AbortSignal) => Promise<unknown>,
 *   setChecked: (checked: boolean) => void,
 *   confirmedState?: () => boolean | null,
 *   onError?: (err: unknown) => void,
 *   wait?: (ms: number) => Promise<unknown>,
 * }} deps
 */
export function createDnsReapply({ isSaved, apply, persist, setChecked, confirmedState = () => false, onError = () => {}, wait = (ms) => new Promise((r) => setTimeout(r, ms)) }) {
    const queue = createSerialQueue();
    let generation = 0;
    let restoreGeneration = 0;
    /** @type {AbortController | null} */
    let activeRestore = null;
    let restoreWriting = false;
    /** Restores started so far, and the newest one's outcome. */
    let restoresStarted = 0;
    /** @type {Promise<boolean> | null} */
    let newestRestore = null;
    return {
        /**
         * Run a user toggle: cancels pending re-applies, then waits its turn.
         * `fn` gets `isLatest`, false once a newer toggle has been queued, so
         * a failed older toggle does not overwrite the newer choice.
         * @template T
         * @param {(isLatest: () => boolean) => Promise<T>} fn
         * @returns {Promise<T>}
         */
        userChange(fn) {
            generation += 1;
            restoreGeneration += 1;
            // Cancel reads/retries promptly. A dispatched runtime write must
            // finish before the user's write; native admission and HTTP are bounded.
            if (!restoreWriting) activeRestore?.abort();
            const gen = generation;
            return /** @type {Promise<T>} */ (queue.run(() => fn(() => gen === generation)));
        },
        /** Cancel automatic restoration without superseding user-toggle feedback. */
        cancelRestores() {
            restoreGeneration += 1;
            if (!restoreWriting) activeRestore?.abort();
        },
        /**
         * Run the startup sync in the same queue: a restart re-apply that
         * finishes meanwhile is not overwritten by a state read before it,
         * and one queued after it reads the state the sync left.
         * @param {() => Promise<void>} fn
         * @returns {Promise<void>}
         */
        initial(fn) {
            return /** @type {Promise<void>} */ (queue.run(fn));
        },
        /**
         * Apply newly saved servers in the same queue. Not a toggle: it
         * cancels nothing, and a toggle queued before it is still the
         * latest, so that toggle still rolls its switch back if it fails.
         * @template T
         * @param {(isLatest: () => boolean) => Promise<T>} fn
         * @returns {Promise<T>}
         */
        serversChange(fn) {
            const gen = generation;
            return /** @type {Promise<T>} */ (queue.run(() => fn(() => gen === generation)));
        },
        /**
         * Re-apply the saved rewrite. Resolves to false when it is saved but
         * could not be applied (or the saved choice could not be read),
         * true otherwise; never rejects.
         * @returns {Promise<boolean>}
         */
        run() {
            const gen = generation;
            const restoreGen = restoreGeneration;
            const started = ++restoresStarted;
            const own = /** @type {Promise<boolean>} */ (queue.run(async () => {
                const controller = new AbortController();
                activeRestore = controller;
                let deadlineExpired = false;
                const ownsRestore = () => gen === generation && restoreGen === restoreGeneration;
                const current = () => ownsRestore() && !controller.signal.aborted && !deadlineExpired;
                const restoreConfirmed = () => {
                    if (!ownsRestore()) return;
                    const confirmed = confirmedState();
                    if (confirmed !== null) setChecked(confirmed);
                };
                const cancelled = new Promise((resolve) => {
                    controller.signal.addEventListener('abort', () => { if (!restoreWriting) resolve(false); }, { once: true });
                });
                /** @type {ReturnType<typeof setTimeout> | undefined} */
                let timer;
                const startedAt = performance.now();
                let extendForContention = () => {};
                const deadline = new Promise((resolve) => {
                    const expire = () => {
                        deadlineExpired = true;
                        if (restoreWriting) return;
                        controller.abort();
                        restoreConfirmed();
                        onError(new Error('DNS restoration timed out'));
                        if (!restoreWriting) resolve(false);
                    };
                    timer = setTimeout(expire, 25_000);
                    extendForContention = () => {
                        if (!ownsRestore() || controller.signal.aborted || performance.now() >= startedAt + 60_000) return;
                        deadlineExpired = false;
                        clearTimeout(timer);
                        timer = setTimeout(expire, Math.max(0, startedAt + 60_000 - performance.now()));
                    };
                });
                const restoring = (async () => {
                    if (!current()) return false;
                    let saved;
                    try {
                        saved = await isSaved(controller.signal);
                    } catch (err) {
                        // Without the saved choice there is nothing to re-apply;
                        // the next restart or reload tries again.
                        if (!controller.signal.aborted) onError(err);
                        return false;
                    }
                    if (!current()) return false;
                    if (!saved) {
                        setChecked(false);
                        return true;
                    }
                    let lastErr;
                    for (let failures = 0; failures < 5;) {
                        try {
                            try { await apply(controller.signal, () => { restoreWriting = true; }); }
                            finally { if (activeRestore === controller) restoreWriting = false; }
                        } catch (err) {
                            lastErr = err;
                            if (err instanceof SupersededDnsWrite) return false;
                            if (isDnsRecoveryError(err)) { onError(err); return false; }
                            const contention = /Proxy mode is changing; retry the runtime update|Subscription fallback is active; retry the runtime update|Subscription mode restoration is pending; retry the runtime update|DNS update unavailable during core startup or reload|the running config is being updated by another change; nothing was saved, try again/.test(String(err));
                            if (contention) extendForContention();
                            if (deadlineExpired && ownsRestore()) {
                                restoreConfirmed();
                                onError(err);
                            }
                            if (!current()) return false;
                            // Admission rejections made no runtime write. Give a
                            // temporary subscription route the same bounded window
                            // as native background restoration, without bypassing it.
                            if (!contention) failures += 1;
                            await wait(contention ? 2000 : 500);
                            if (!current()) return false;
                            continue;
                        }
                        // A dispatched write may finish after the preparation
                        // deadline. Only a newer user choice supersedes it.
                        if (!ownsRestore() || controller.signal.aborted) return false;
                        clearTimeout(timer);
                        setChecked(true);
                        // The rewrite is live; a failed preference save is logged.
                        const saving = new AbortController();
                        const cancelSave = () => saving.abort();
                        controller.signal.addEventListener('abort', cancelSave, { once: true });
                        let saveTimer;
                        try {
                            await Promise.race([persist(saving.signal), new Promise((_, reject) => {
                                saveTimer = setTimeout(() => {
                                    saving.abort();
                                    reject(new Error('DNS rewrite is active, but saving its preference timed out'));
                                }, 5000);
                            })]);
                        } catch (err) {
                            if (!controller.signal.aborted) onError(err);
                        } finally {
                            clearTimeout(saveTimer);
                            controller.signal.removeEventListener('abort', cancelSave);
                        }
                        return true;
                    }
                    const confirmed = confirmedState();
                    if (confirmed !== null) setChecked(confirmed);
                    onError(lastErr);
                    return false;
                })();
                try { return await Promise.race([restoring, deadline, cancelled]); }
                finally {
                    clearTimeout(timer);
                    if (activeRestore === controller) {
                        activeRestore = null;
                        restoreWriting = false;
                    }
                }
            }).catch((/** @type {unknown} */ err) => { onError(err); return false; }));
            // A newer reload cancels this restore and queues its own: that one
            // now restores the rewrite, so its outcome is this one's. Waiting
            // on it here, outside the queue, cannot block it. Without this, a
            // reload nobody asked for (the network coordinator's) cancelling
            // the restart recovery's restore was reported as a failed recovery.
            /** @type {Promise<boolean>} */
            const outcome = own.then(async (ok) => {
                if (ok !== false || gen !== generation || restoreGen === restoreGeneration) return ok;
                if (started < restoresStarted && newestRestore !== null) return await newestRestore;
                return false;
            });
            newestRestore = outcome;
            return outcome;
        },
    };
}

// ---------------------------------------------------------------------------
//  Default DNS configuration
// ---------------------------------------------------------------------------

export const DEFAULT_DNS_CONFIG = {
    nameserver: [
        'https://doh.pub/dns-query',
        'https://dns.alidns.com/dns-query',
    ],
    fallback: [
        'https://dns.cloudflare.com/dns-query',
        'https://dns.google/dns-query',
    ],
};

// ---------------------------------------------------------------------------
//  DNS config helpers
// ---------------------------------------------------------------------------

// The DNS change is already live; connections opened before it just
// keep the old resolver until they end, so a failure here is logged
// instead of rolling the switch back over a change the core runs.
async function closeConnectionsAfterDnsChange() {
    try {
        await closeAllConnections();
    } catch (err) {
        dnsLogger.warn('Closing connections after the DNS change failed', err);
    }
}

/**
 * Fetch the current DNS configuration from the backend,
 * falling back to DEFAULT_DNS_CONFIG on failure.
 *
 * @returns {Promise<{ nameserver: string[], fallback: string[] }>}
 */
export async function getDnsConfig() {
    try {
        const settings = await invoke(COMMANDS.GET_SETTINGS);
        return {
            nameserver: settings.dns_nameservers || DEFAULT_DNS_CONFIG.nameserver,
            fallback: settings.dns_fallbacks || DEFAULT_DNS_CONFIG.fallback,
        };
    } catch (e) {
        dnsLogger.warn('Failed to get DNS settings, using defaults', e);
        return DEFAULT_DNS_CONFIG;
    }
}

// ---------------------------------------------------------------------------
//  DNS validation helpers
// ---------------------------------------------------------------------------

/**
 * Validate an IPv6 address string.
 *
 * @param {string} ipv6
 * @returns {boolean}
 */
export function isValidIPv6(ipv6) {
    if (!ipv6.includes(':')) return false;
    if ((ipv6.match(/::/g) || []).length > 1) return false;
    const groups = ipv6.split(':');
    if (groups.length > 8) return false;
    return groups.every(g => g === '' || /^[0-9a-fA-F]{1,4}$/.test(g));
}

/**
 * Validate a DNS server address.
 * Supports DoH (https://), DoT (tls://), IPv4, and IPv6 formats.
 *
 * @param {string} url
 * @returns {boolean}
 */
export function isValidDns(url) {
    // DoH (DNS over HTTPS)
    if (url.startsWith('https://')) {
        try {
            const parsed = new URL(url);
            return parsed.hostname.length > 0;
        } catch {
            return false;
        }
    }

    // DoT (DNS over TLS)
    if (url.startsWith('tls://')) {
        const host = url.slice(6);
        if (!host || host.includes(' ')) return false;

        const ipv6WithPortMatch = host.match(/^\[([0-9a-fA-F:]+)\]:(\d+)$/);
        if (ipv6WithPortMatch) {
            const port = parseInt(ipv6WithPortMatch[2], 10);
            return isValidIPv6(ipv6WithPortMatch[1]) && port > 0 && port <= 65535;
        }

        const ipv6BareMatch = host.match(/^\[([0-9a-fA-F:]+)\]$/);
        if (ipv6BareMatch) {
            return isValidIPv6(ipv6BareMatch[1]);
        }
        if (host.includes('[') || host.includes(']')) return false;

        const portMatch = host.match(/^([^:]+):(\d+)$/);
        if (portMatch) {
            const port = parseInt(portMatch[2], 10);
            return port > 0 && port <= 65535;
        }

        return host.length > 0;
    }

    // IPv4 with optional port
    const ipv4Match = url.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})(?::(\d+))?$/);
    if (ipv4Match) {
        const octets = [ipv4Match[1], ipv4Match[2], ipv4Match[3], ipv4Match[4]];
        const validOctets = octets.every(octet => {
            const num = parseInt(octet, 10);
            return num >= 0 && num <= 255;
        });
        const port = ipv4Match[5];
        const validPort = !port || (parseInt(port, 10) > 0 && parseInt(port, 10) <= 65535);
        return validOctets && validPort;
    }

    // IPv6 with optional port
    const ipv6Match = url.match(/^\[([0-9a-fA-F:]+)\](?::(\d+))?$/);
    if (ipv6Match) {
        const ipv6 = ipv6Match[1];
        const port = ipv6Match[2];
        const validPort = !port || (parseInt(port, 10) > 0 && parseInt(port, 10) <= 65535);
        return isValidIPv6(ipv6) && validPort;
    }

    return false;
}

// ---------------------------------------------------------------------------
//  DNS rewrite payload & apply
// ---------------------------------------------------------------------------

/**
 * The saved DNS servers, for applying them. Unlike `getDnsConfig` a failed
 * settings read throws: applying the defaults instead would replace the
 * user's servers in the core and count as done.
 *
 * @returns {Promise<{ nameserver: string[], fallback: string[] }>}
 */
async function readSavedDnsServers() {
    if (unsavedDnsReset) return DEFAULT_DNS_CONFIG;
    const settings = await invoke(COMMANDS.GET_SETTINGS);
    return {
        nameserver: settings?.dns_nameservers || DEFAULT_DNS_CONFIG.nameserver,
        fallback: settings?.dns_fallbacks || DEFAULT_DNS_CONFIG.fallback,
    };
}

/**
 * Build the DNS rewrite configuration payload.
 *
 * @returns {Promise<Object>}
 * @param {{ nameserver: string[], fallback: string[] }} [servers] the servers to
 *   apply; the saved ones when left out (a failed read of them throws)
 */
export async function buildDnsRewritePayload(servers) {
    const dnsConfig = servers || await readSavedDnsServers();
    return {
        sniffing: true,
        dns: {
            enable: true,
            listen: '127.0.0.1:1053',
            ipv6: false,
            'enhanced-mode': 'fake-ip',
            'fake-ip-range': FAKE_IP_RANGE,
            // Domains that must resolve to real IPs (not fake-ip).
            // These are services that break or behave incorrectly with fake IPs,
            // such as captive portals, game consoles, and LAN discovery.
            'fake-ip-filter': [
                '*.lan',
                '*.local',
                '*.localhost',
                '*.localdomain',
                'localhost.ptlogin2.qq.com',
                '*.msftncsi.com',
                '*.srv.nintendo.net',
                '*.stun.playstation.net',
                'xbox.*.microsoft.com',
                '*.xboxlive.com',
                '*.stun.steamwire.com',
                'stun.*',
            ],
            // Base DNS servers used to resolve DoH/DoT hostnames themselves.
            // Without this, mihomo cannot resolve the DoH server domain (e.g. dns.google)
            // because it needs DNS to reach the DoH server — a circular dependency.
            'default-nameserver': [...BOOTSTRAP_DNS_SERVERS],
            nameserver: dnsConfig.nameserver,
            fallback: dnsConfig.fallback,
        },
    };
}

/**
 * Apply the DNS overlay through the native full-configuration reload.
 * Does NOT persist to the original profile file — DNS rewrite is a runtime
 * overlay that must not corrupt subscription-specific DNS configurations.
 *
 * @returns {Promise<boolean>}
 * @param {{ nameserver: string[], fallback: string[] }} [servers] the servers to
 *   apply; the saved ones when left out
 * @param {AbortSignal} [signal]
 * @param {() => void} [beforeDispatch]
 */
export async function applyDnsRewrite(servers, signal, beforeDispatch) {
    try {
        const dnsRewritePayload = await readDnsPreparation(() => buildDnsRewritePayload(servers));
        if (signal?.aborted) throw new Error('DNS restoration cancelled');
        beforeDispatch?.();
        await writeDnsOverlay(true, /** @type {any} */ (dnsRewritePayload).dns);
        return true;
    } catch (err) {
        dnsLogger.error('Failed to apply DNS rewrite', err);
        throw err;
    }
}

// ---------------------------------------------------------------------------
//  DNS Rewrite Toggle UI
// ---------------------------------------------------------------------------

/**
 * The latest choice while saving or runtime confirmation has failed.
 * Re-applies after a confirmed restart or reload follow this pending intent
 * rather than the stale setting, until a later save succeeds.
 * @type {boolean | null}
 */
let unsavedDnsChoice = null;
let dnsChoiceRevision = 0;
let dnsResetRevision = 0;
/** Restore Defaults requested these servers but could not confirm/save them yet. */
let unsavedDnsReset = false;
/** Last confirmed Zephyr overlay value; profile-owned DNS is independent. @type {boolean|null} */
let confirmedDnsRewrite = null;
let dnsConfirmationRevision = 0;
/** A newer confirmed reload owns the runtime before an older IPC reply arrives. */
class SupersededDnsWrite extends Error {}
let dnsNeedsRecovery = false;
let dnsRecoveryGeneration = 0;
function enterDnsRecovery() {
    dnsRecoveryGeneration++;
    dnsNeedsRecovery = true;
    confirmedDnsRewrite = null;
}
/** @type {(() => Promise<void>) | null} */
let resetDnsDefaultsAction = null;

/** @param {unknown} error */
export function isDnsRecoveryError(error) {
    return /DNS update outcome is unconfirmed|DNS update requires a confirmed core configuration/i.test(String(error));
}

/** @param {unknown} error */
function showDnsRecovery(error) {
    enterDnsRecovery();
    const toggle = /** @type {HTMLInputElement|null} */ (document.getElementById('dns-rewrite-toggle'));
    if (toggle) { toggle.indeterminate = true; toggle.disabled = true; }
    const text = /** @type {any} */ (translations)[currentLang] || {};
    showNotification([String(error), text.requireRestart || 'Restart the core, then retry.'].join('\n'), 'warning');
}

function ownsDnsOverlay() {
    return appStore.get('kernelControl') === 'ClashMihomo';
}

/** @param {boolean} enabled @param {any} dns */
async function writeDnsOverlay(enabled, dns) {
    if (!ownsDnsOverlay()) throw new SupersededDnsWrite('DNS overlay unavailable');
    if (dnsNeedsRecovery) throw new Error('DNS update requires a confirmed core configuration; reload or restart first');
    const revision = dnsConfirmationRevision;
    try {
        const generation = await readDnsPreparation(() => invoke(COMMANDS.SPEED_TEST_READY_GENERATION));
        if (!ownsDnsOverlay() || revision !== dnsConfirmationRevision) throw new SupersededDnsWrite('DNS write superseded by a confirmed reload');
        if (!Number.isSafeInteger(generation) || generation < 0) throw new Error('DNS update requires a confirmed core configuration; reload or restart first');
        await invoke(COMMANDS.APPLY_RUNTIME_DNS, { enabled, dns, generation });
    } catch (error) {
        if (String(error).includes('DNS_UPDATE_RETIRED')) throw new SupersededDnsWrite('DNS update belonged to a replaced core');
        if (revision !== dnsConfirmationRevision) throw new SupersededDnsWrite('DNS write superseded by a confirmed reload');
        if (isDnsRecoveryError(error)) {
            enterDnsRecovery();
            throw error;
        }
        throw error;
    }
    if (revision !== dnsConfirmationRevision) {
        // Native generation admission prevents this write entering after a
        // newer reload. Its late reply cannot invalidate that confirmation.
        throw new SupersededDnsWrite('DNS write superseded by a confirmed reload');
    }
    confirmedDnsRewrite = enabled;
    void import('./lifecycle.js').then(({ retryPendingAutoTestAfterDnsRecovery }) => retryPendingAutoTestAfterDnsRecovery())
        .catch((error) => dnsLogger.debug('Deferred automatic tests are not ready to resume', error));
}

/** Reset the overlay and its preferences in the same queue as DNS user changes. */
export async function resetDnsDefaults() {
    if (!resetDnsDefaultsAction) throw new Error('DNS controls are not initialized');
    dnsChoiceRevision++;
    dnsResetRevision++;
    try { await resetDnsDefaultsAction(); }
    finally { dnsResetRevision++; }
}

/** The DNS rewrite choice has been saved since: re-applies read the setting again. */
export function forgetUnsavedDnsChoice() {
    dnsChoiceRevision++;
    unsavedDnsChoice = null;
    unsavedDnsReset = false;
}

/** @param {boolean} enabled */
function dnsPreferencePatch(enabled) {
    return unsavedDnsReset
        ? { dns_rewrite_enabled: enabled, dns_nameservers: null, dns_fallbacks: null }
        : { dns_rewrite_enabled: enabled };
}

/**
 * The core runs this choice but saving it failed elsewhere (Restore
 * Defaults): re-applies follow it until a later save succeeds.
 * @param {boolean} enabled
 */
export function rememberUnsavedDnsChoice(enabled) {
    dnsChoiceRevision++;
    unsavedDnsChoice = enabled;
}

/**
 * Whether restart and reload re-applies should turn the rewrite on: the
 * switch's unsaved choice when there is one, otherwise the saved setting.
 * @returns {Promise<boolean>}
 */
/** @param {AbortSignal} [signal] */
export async function dnsRewriteWanted(signal) {
    if (unsavedDnsChoice !== null) return unsavedDnsChoice;
    return isDnsRewriteSavedEnabled(signal);
}

/** Bound preparation reads; a timed-out read cannot later migrate a preference.
 * @template T
 * @param {(signal: AbortSignal) => Promise<T>} read
 * @returns {Promise<T>}
 */
async function readDnsPreparation(read) {
    const controller = new AbortController();
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    /** @type {Promise<never>} */
    const expired = new Promise((_, reject) => {
        timer = setTimeout(() => {
            controller.abort();
            reject(new Error('DNS settings read timed out'));
        }, 10_000);
    });
    try { return await Promise.race([read(controller.signal), expired]); }
    finally { clearTimeout(timer); }
}

/**
 * Saves the toggle's choice in the settings write queue, so a full-settings
 * save that read the old value cannot land after it and undo it. The core
 * already runs the choice, so a failed save is reported, not rolled back,
 * and kept in memory so a later re-apply does not undo it.
 * @param {boolean} enabled
 * @param {AbortSignal} [signal]
 * @returns {Promise<boolean>} whether it was saved
 */
export async function persistDnsChoice(enabled, signal) {
    const choiceRevision = dnsChoiceRevision;
    let dispatched = false;
    let skipped = false;
    const stillCurrent = () => {
        const current = !signal?.aborted && choiceRevision === dnsChoiceRevision;
        if (!current) skipped = true;
        return current;
    };
    try {
        await queueSmartConfigWrite(async () => {
            if (choiceRevision !== dnsChoiceRevision) return;
            dispatched = true;
            return signal || unsavedDnsReset
                ? saveSettingsChecked(dnsPreferencePatch(enabled), stillCurrent)
                : saveSettingChecked('dns_rewrite_enabled', enabled, stillCurrent);
        });
        if (!dispatched || skipped || signal?.aborted) return false;
        if (choiceRevision === dnsChoiceRevision) forgetUnsavedDnsChoice();
        return true;
    } catch (err) {
        dnsLogger.error('Failed to save the DNS rewrite choice', err);
        if (!signal?.aborted && choiceRevision === dnsChoiceRevision) rememberUnsavedDnsChoice(enabled);
        return false;
    }
}

/**
 * Keep the known rewrite choice after a failed change. The profile's own
 * dns.enable field does not say whether Zephyr's overlay is active.
 * @param {boolean} enabled what the failed toggle asked for
 * @param {boolean} [before] the state before it, when known
 * @returns {Promise<boolean>}
 */
export async function dnsShownAfterFailure(enabled, before = !enabled) {
    return confirmedDnsRewrite ?? unsavedDnsChoice ?? before;
}

/**
 * Turn the DNS rewrite on or off in the core, then save the choice. A core
 * that refuses puts the switch back, unless a newer toggle has been queued.
 * @param {HTMLInputElement} box
 * @param {boolean} enabled
 * @param {() => boolean} isLatest
 */
async function setDnsRewrite(box, enabled, isLatest) {
    const before = confirmedDnsRewrite ?? !enabled;
    /** @type {Record<string, string>} */
    const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[currentLang]) || {};
    const text = enabled
        ? {
            failed: t.dnsEnableFailed || 'Failed to enable DNS Rewrite',
            done: t.notifDnsEnabled,
            doneType: /** @type {'success'} */ ('success'),
            unsaved: t.dnsPrefSaveFailed || 'DNS Rewrite is on, but the choice could not be saved',
        }
        : {
            failed: t.dnsDisableFailed || 'Failed to disable DNS Rewrite',
            done: t.notifDnsDisabled,
            doneType: /** @type {'info'} */ ('info'),
            unsaved: t.dnsPrefSaveFailedOff || 'DNS Rewrite is off, but the choice could not be saved',
        };
    try {
        if (enabled) await applyDnsRewrite();
        else await writeDnsOverlay(false, null);
        // Keep the last applied choice even if a newer click retires its
        // queued preference save and that newer runtime write then fails.
        unsavedDnsChoice = enabled;
        await closeConnectionsAfterDnsChange();
    } catch (err) {
        if (err instanceof SupersededDnsWrite) {
            if (isLatest()) showNotification(text.failed, 'warning');
            return;
        }
        if (isDnsRecoveryError(err) && isLatest()) rememberUnsavedDnsChoice(enabled);
        if (!enabled) dnsLogger.error('Failed to disable DNS rewrite', err);
        if (isDnsRecoveryError(err)) { showDnsRecovery(err); return; }
        showNotification(text.failed, 'error');
        const rollbackRevision = dnsConfirmationRevision;
        const shown = isLatest() ? await dnsShownAfterFailure(enabled, before) : null;
        if (shown !== null && isLatest() && rollbackRevision === dnsConfirmationRevision) box.checked = shown;
        return;
    }
    const confirmation = dnsConfirmationRevision;
    if (await persistDnsChoice(enabled)) {
        if (isLatest() && confirmation === dnsConfirmationRevision && confirmedDnsRewrite === enabled && !dnsNeedsRecovery) showNotification(text.done, text.doneType);
        else showNotification(/** @type {any} */ (translations)[currentLang]?.notifSettingsSaved || 'Settings saved', 'info');
    } else if (isLatest()) showNotification(text.unsaved, 'warning');
    if (isLatest() && confirmation === dnsConfirmationRevision && confirmedDnsRewrite === enabled && !dnsNeedsRecovery) {
        box.checked = enabled;
        box.indeterminate = false;
    }
}

/** Startup reads of the core's DNS state retried after a failure (1 s, 2 s, … apart). */
const STARTUP_SYNC_RETRIES = 5;

/**
 * Initialize the DNS Rewrite toggle, config modal, and save logic.
 */
export async function initDnsRewriteToggle() {
    const toggle = /** @type {HTMLInputElement|null} */ (document.getElementById('dns-rewrite-toggle'));
    const configBtn = document.getElementById('dns-config-btn');
    const modal = document.getElementById('dns-config-modal');
    const cancelBtn = document.getElementById('dns-config-cancel');
    const saveBtn = document.getElementById('dns-config-save');
    const nameserversInput = /** @type {HTMLTextAreaElement|null} */ (document.getElementById('dns-nameservers-input'));
    const fallbacksInput = /** @type {HTMLTextAreaElement|null} */ (document.getElementById('dns-fallbacks-input'));

    if (!toggle) return;

    // Re-apply DNS rewrite after core restart (e.g. config switch, TUN toggle),
    // and again once the restart recovery has reloaded the config: its Prism
    // and override reloads replace the running config, rewrite included.
    // Other CONFIG_UPDATED emits (settings changes) leave the config alone.
    // Subscribed before the startup reads below, so a restart during them is
    // not missed.
    const reapply = createDnsReapply({
        // A choice the switch could not save wins over the stale setting.
        isSaved: async (signal) => {
            // A queued saved-off restore must not claim the overlay is absent
            // after a successful write whose order against reload is unknown.
            if (dnsNeedsRecovery) throw new Error('DNS update requires a confirmed core configuration; reload or restart first');
            const wanted = await dnsRewriteWanted(signal);
            if (!wanted && unsavedDnsChoice === false) {
                if (!await persistDnsChoice(false, signal)) throw new Error('Saving the pending DNS choice failed');
            }
            return wanted;
        },
        apply: (signal, beforeDispatch) => applyDnsRewrite(undefined, signal, beforeDispatch),
        // Through the settings write queue, as the switch saves it: a whole
        // settings snapshot read before this write must not land after it.
        persist: async (signal) => {
            await queueSmartConfigWrite(() => saveSettingsChecked(dnsPreferencePatch(true), () => !signal.aborted));
            if (!signal.aborted) forgetUnsavedDnsChoice();
        },
        setChecked: (checked) => { confirmedDnsRewrite = checked; toggle.checked = checked; toggle.indeterminate = false; },
        confirmedState: () => confirmedDnsRewrite,
        onError: (/** @type {unknown} */ err) => {
            if (isDnsRecoveryError(err)) showDnsRecovery(err);
            else dnsLogger.warn('DNS rewrite re-apply could not finish', err);
        },
    });
    resetDnsDefaultsAction = () => reapply.userChange(async (isLatest) => {
        const before = confirmedDnsRewrite ?? toggle.checked;
        try {
            await applyDnsRewrite(DEFAULT_DNS_CONFIG);
        } catch (error) {
            if (error instanceof SupersededDnsWrite) throw error;
            if (isDnsRecoveryError(error) && isLatest()) {
                rememberUnsavedDnsChoice(true);
                unsavedDnsReset = true;
            }
            if (isDnsRecoveryError(error)) showDnsRecovery(error);
            else if (isLatest()) toggle.checked = before;
            throw error;
        }
        if (isLatest()) { toggle.checked = true; toggle.indeterminate = false; }
        try {
            await queueSmartConfigWrite(() => saveSettingsChecked({
                dns_rewrite_enabled: true, dns_nameservers: null, dns_fallbacks: null,
            }));
            forgetUnsavedDnsChoice();
        } catch (error) {
            rememberUnsavedDnsChoice(true);
            unsavedDnsReset = true;
            throw error;
        }
    });
    // Until the startup sync has read the core, the switch stays disabled;
    // a failed read is retried a few times with growing delays, and a
    // restart retries it after its re-apply, so a startup read that failed
    // does not leave the switch locked until the app restarts.
    let startupSynced = false;
    let startupRetries = 0;
    let recoveryRevision = 0;
    const confirmedReload = () => {
        reapply.cancelRestores();
        dnsConfirmationRevision++;
        recoveryRevision++;
        dnsNeedsRecovery = false;
        confirmedDnsRewrite = false;
        toggle.checked = false;
        toggle.indeterminate = false;
        if (startupSynced) toggle.disabled = false;
    };
    let restartSeq = 0;
    const park = () => {
        reapply.cancelRestores();
        restartSeq++;
        recoveryRevision++;
        dnsConfirmationRevision++;
        confirmedDnsRewrite = null;
        toggle.indeterminate = true;
        toggle.disabled = true;
    };
    appStore.watchEach('kernelControl', () => {
        if (!ownsDnsOverlay()) park();
    });
    Bus.on(Events.CORE_RESTARTED, (/** @type {any} */ event) => {
        if (!ownsDnsOverlay()) { park(); return; }
        confirmedReload();
        const restart = ++restartSeq;
        if (event?.prepared) {
            // Recovery already verified the delivered bytes. Replaying the
            // current preference would silently change the restored routes.
            startupSynced = true;
            confirmedDnsRewrite = typeof event.dnsOverlay === 'boolean' ? event.dnsOverlay : null;
            toggle.checked = confirmedDnsRewrite === true;
            toggle.indeterminate = confirmedDnsRewrite === null;
            toggle.disabled = toggle.indeterminate;
            return;
        }
        const revision = dnsConfirmationRevision;
        // A restart inside a network change (a profile switch, TUN, a core
        // update) is followed by its recovery, whose rebuild replaces the
        // config again and re-applies the rewrite after it. Writing the
        // rewrite onto the bare profile first (including via a pending startup
        // sync) only added an early reload. Wait for the change to end and
        // restore only if nothing restored or replaced the config since.
        const runAfterRestart = () => {
            if (!startupSynced) {
                void reapply.initial(async () => {
                    if (restart !== restartSeq || revision !== dnsConfirmationRevision) return;
                    if (!startupSynced) await syncFromCore();
                    else void reapply.run();
                });
            } else {
                void reapply.run();
            }
        };
        if (!appStore.get('isNetworkUpdating')) { runAfterRestart(); return; }
        const off = appStore.subscribe('isNetworkUpdating', (/** @type {boolean} */ busy) => {
            if (busy) return;
            off?.();
            if (restart !== restartSeq || revision !== dnsConfirmationRevision) {
                if (!startupSynced) void reapply.initial(syncFromCore);
                return;
            }
            runAfterRestart();
        });
    });
    Bus.on(Events.DNS_RECONCILE, (/** @type {{ready: boolean}} */ data) => {
        if (!ownsDnsOverlay()) return;
        const revision = dnsConfirmationRevision;
        const recovery = dnsRecoveryGeneration;
        // Readiness does not prove a replacement or an absent overlay. Finish
        // any current DNS write before explicitly reconciling the saved choice.
        void reapply.initial(async () => {
            if (revision !== dnsConfirmationRevision || recovery !== dnsRecoveryGeneration) return;
            if (!data.ready) {
                showDnsRecovery(new Error('DNS update requires a confirmed core configuration; reload or restart first'));
                return;
            }
            dnsNeedsRecovery = false;
            startupSynced = false;
            startupRetries = 0;
            toggle.disabled = true;
            await syncFromCore();
        });
    });
    Bus.on(Events.CONFIG_UPDATED, (/** @type {any} */ data) => {
        if (!ownsDnsOverlay()) return;
        if (!data?.reloaded && !data?.restoreRuntime) return;
        if (data.reloaded) confirmedReload();
        else {
            // Close admission before an in-flight settings save can resume.
            // A pending runtime reply also loses its former confirmation.
            dnsConfirmationRevision++;
            enterDnsRecovery();
            toggle.indeterminate = true;
            toggle.disabled = true;
        }
        // Restore Defaults applies its reset server list after the config write.
        if (!data.reloaded) reapply.cancelRestores();
        if (data.restoreDns === false) return;
        if (!data.reloaded) {
            // An uncertain reload has no confirmed base for another DNS PUT.
            // Stop pending restoration and wait for a confirmed reload/start.
            const revision = ++recoveryRevision;
            const deferred = reapply.serversChange(async () => {
                if (revision !== recoveryRevision || !await dnsRewriteWanted() || revision !== recoveryRevision) return;
                showDnsRecovery(new Error('DNS update requires a confirmed core configuration; reload or restart first'));
            }).catch((err) => dnsLogger.warn('DNS restoration deferred until reload or restart', err));
            if (typeof data.waitFor === 'function') data.waitFor(deferred);
            return;
        }
        const done = reapply.run();
        if (typeof data.waitFor === 'function') data.waitFor(done);
        else void done;
    });

    // The startup read and apply run in the re-apply queue, after any
    // restart re-apply already queued and before any queued later. The
    // switch stays disabled until the read finishes; the DNS config modal's
    // handlers below are attached without waiting for it, so a slow core
    // does not leave its buttons dead.
    toggle.disabled = true;
    const startupSync = reapply.initial(syncFromCore);

    async function syncFromCore() {
        if (startupSynced || !toggle) return;
        if (!ownsDnsOverlay()) { park(); return; }
        const previousChoice = toggle.checked;
        const previousIndeterminate = toggle.indeterminate;
        const confirmation = dnsConfirmationRevision;
        const restoreChoice = () => {
            if (confirmation === dnsConfirmationRevision) {
                toggle.checked = previousChoice;
                toggle.indeterminate = confirmedDnsRewrite === null || previousIndeterminate;
            }
            else if (confirmedDnsRewrite !== null) toggle.checked = confirmedDnsRewrite;
        };
        try {
            // Confirm readiness, but profile DNS is not the rewrite overlay.
            await getConfig();
            if (confirmation !== dnsConfirmationRevision) { finishStartupSync(); return; }
            // The switch's unsaved choice (a failed toggle or Restore
            // Defaults save) wins over the stored setting, as for re-applies.
            const savedEnabled = await readDnsPreparation(dnsRewriteWanted);
            if (confirmation !== dnsConfirmationRevision) { finishStartupSync(); return; }

            // An enabled DNS section may still be the profile's servers rather
            // than the saved rewrite. Restore the complete saved payload.
            if (savedEnabled) {
                try {
                    await applyDnsRewrite(undefined, undefined, () => {
                        if (confirmation !== dnsConfirmationRevision) throw new SupersededDnsWrite('DNS startup sync superseded by a confirmed reload');
                    });
                } catch (err) {
                    if (err instanceof SupersededDnsWrite) { finishStartupSync(); return; }
                    if (isDnsRecoveryError(err)) { showDnsRecovery(err); finishStartupSync(); return; }
                    restoreChoice();
                    if (confirmation !== dnsConfirmationRevision) { finishStartupSync(); return; }
                    if (retryStartupSync()) return;
                    dnsLogger.warn('DNS rewrite could not be re-applied at startup', err);
                    finishStartupSync();
                    return;
                }
                if (confirmation !== dnsConfirmationRevision) { finishStartupSync(); return; }
                toggle.checked = true;
                toggle.indeterminate = false;
                // Persist the decision so CORE_RESTARTED handler won't hit null.
                // The rewrite is already live, so a failed save is only logged.
                try {
                    const stillConfirmed = () => confirmation === dnsConfirmationRevision;
                    await queueSmartConfigWrite(async () => {
                        if (!stillConfirmed()) return;
                        return unsavedDnsReset
                            ? saveSettingsChecked(dnsPreferencePatch(true), stillConfirmed)
                            : saveSettingChecked('dns_rewrite_enabled', true, stillConfirmed);
                    });
                    if (stillConfirmed()) forgetUnsavedDnsChoice();
                } catch (err) {
                    dnsLogger.warn('Saving the re-applied DNS rewrite failed', err);
                }
            } else {
                // A lightweight-mode window can reopen while a previously
                // applied overlay survives a failed preference save. Native
                // disable is a no-op when this core has no applied overlay.
                toggle.indeterminate = true;
                try {
                    await writeDnsOverlay(false, null);
                } catch (err) {
                    if (err instanceof SupersededDnsWrite) { finishStartupSync(); return; }
                    if (isDnsRecoveryError(err)) { showDnsRecovery(err); finishStartupSync(); return; }
                    throw err;
                }
                if (confirmation !== dnsConfirmationRevision) { finishStartupSync(); return; }
                toggle.checked = false;
                toggle.indeterminate = false;
                if (unsavedDnsChoice === false) await persistDnsChoice(false);
            }
            finishStartupSync();
        } catch (err) {
            restoreChoice();
            if (confirmation !== dnsConfirmationRevision) { finishStartupSync(); return; }
            toggle.disabled = true;
            if (retryStartupSync()) return;
            // Out of retries: keep the last known choice and allow another try.
            dnsLogger.warn('DNS rewrite state could not be read at startup', err);
            finishStartupSync();
        }
    }

    function finishStartupSync() {
        if (toggle) toggle.disabled = dnsNeedsRecovery || !ownsDnsOverlay();
        startupSynced = true;
    }

    /** Schedule another startup sync; false once the retries are used up. */
    function retryStartupSync() {
        if (startupRetries >= STARTUP_SYNC_RETRIES) return false;
        startupRetries += 1;
        setTimeout(() => {
            if (startupSynced) return;
            if (!appStore.get('isNetworkUpdating')) {
                void reapply.initial(syncFromCore);
                return;
            }
            const off = appStore.subscribe('isNetworkUpdating', (/** @type {boolean} */ busy) => {
                if (busy) return;
                off?.();
                if (!startupSynced) void reapply.initial(syncFromCore);
            });
        }, 1000 * startupRetries);
        return true;
    }

    let draftResetRevision = dnsResetRevision;
    // Load saved DNS config into inputs
    async function loadDnsConfig() {
        const revision = dnsResetRevision;
        const savedConfig = unsavedDnsReset ? DEFAULT_DNS_CONFIG : await getDnsConfig();
        if (revision !== dnsResetRevision) return false;
        const config = unsavedDnsReset ? DEFAULT_DNS_CONFIG : savedConfig;
        if (nameserversInput) nameserversInput.value = config.nameserver.join('\n');
        if (fallbacksInput) fallbacksInput.value = config.fallback.join('\n');
        draftResetRevision = revision;
        return true;
    }

    /** @type {{ activate(): void, deactivate(): void } | null} */
    let modalTrap = null;
    /** @type {ReturnType<typeof setTimeout> | null} */
    let hideTimer = null;

    // Open config modal
    if (configBtn) {
        configBtn.addEventListener('click', async () => {
            let populated = await loadDnsConfig();
            if (!populated) populated = await loadDnsConfig();
            if (!populated) return;
            if (modal) {
                // A reopen inside the close animation must cancel the
                // pending hide, or the timer hides the reopened dialog
                // while its focus trap is already active.
                if (hideTimer !== null) {
                    clearTimeout(hideTimer);
                    hideTimer = null;
                }
                modal.classList.remove('hidden');
                modal.classList.add('flex');
                dialogEnter(modal.querySelector('.glass-card'));
                modalTrap ??= createFocusTrap(modal, { onEscape: closeModal });
                modalTrap.activate();
            }
        });
    }

    // Close modal
    function closeModal() {
        if (!modal) return;
        // Only one pending hide may exist: a second close inside the fade
        // must not leave an orphaned timer that hides a reopened dialog.
        if (hideTimer !== null) {
            clearTimeout(hideTimer);
            hideTimer = null;
        }
        modalTrap?.deactivate();
        const inner = modal.querySelector('.glass-card');
        if (inner instanceof HTMLElement) {
            dialogLeave(inner);
            hideTimer = setTimeout(() => {
                hideTimer = null;
                modal.classList.add('hidden');
                modal.classList.remove('flex');
            }, 150);
        } else {
            modal.classList.add('hidden');
            modal.classList.remove('flex');
        }
    }

    if (cancelBtn) {
        cancelBtn.addEventListener('click', closeModal);
    }

document.getElementById('dns-nameservers-paste-btn')?.addEventListener('click', (e) => {
    e.preventDefault();
    if (nameserversInput) void pasteWithFeedback(nameserversInput, showNotification, translations, currentLang);
});

document.getElementById('dns-fallbacks-paste-btn')?.addEventListener('click', (e) => {
    e.preventDefault();
    if (fallbacksInput) void pasteWithFeedback(fallbacksInput, showNotification, translations, currentLang);
});

    // Click outside to close
    if (modal) {
        modal.addEventListener('click', (e) => {
            if (e.target === modal) {
                closeModal();
            }
        });
    }

    // Save DNS config
    if (saveBtn) {
        saveBtn.addEventListener('click', async () => {
            const resetAtSave = draftResetRevision;
            const nameservers = (nameserversInput?.value || '').split('\n').map(/** @param {string} s */ s => s.trim()).filter(/** @param {string} s */ s => s);
            const fallbacks = (fallbacksInput?.value || '').split('\n').map(/** @param {string} s */ s => s.trim()).filter(/** @param {string} s */ s => s);

            if (nameservers.length === 0) {
                showNotification(/** @type {any} */ (translations)[currentLang]?.dnsNameserverRequired || 'At least one nameserver is required', 'error');
                return;
            }

            const invalidNameservers = nameservers.filter(/** @param {string} s */ s => !isValidDns(s));
            const invalidFallbacks = fallbacks.filter(/** @param {string} s */ s => !isValidDns(s));

            if (invalidNameservers.length > 0 || invalidFallbacks.length > 0) {
                /** @type {Record<string, string>} */
                const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[currentLang]);
                showNotification(t.invalidDnsFormat || 'Invalid DNS server format. Use https://, tls://, or IP address', 'error');
                return;
            }

            try {
                // Persist and apply in one DNS queue entry, including resets.
                await reapply.serversChange(async (isLatest) => {
                    if (resetAtSave !== dnsResetRevision) {
                        await loadDnsConfig();
                        showNotification(/** @type {any} */ (translations)[currentLang]?.dnsDraftReset
                            || 'DNS defaults changed. Review the refreshed servers and save again.', 'warning');
                        return;
                    }
                    await queueSmartConfigWrite(() => saveSettingsChecked({
                        dns_nameservers: nameservers,
                        dns_fallbacks: fallbacks.length > 0 ? fallbacks : null,
                    }));
                    invalidateSettingsCache();
                    unsavedDnsReset = false; // This explicit server edit supersedes an unsaved reset.
                    closeModal();
                    showNotification(/** @type {any} */ (translations)[currentLang]?.dnsConfigSaved || 'DNS configuration saved', 'success');
                    try {
                        if (!await dnsRewriteWanted()) return;
                        const confirmation = dnsConfirmationRevision;
                        await applyDnsRewrite({ nameserver: nameservers,
                            fallback: fallbacks.length > 0 ? fallbacks : DEFAULT_DNS_CONFIG.fallback });
                        if (isLatest() && confirmation === dnsConfirmationRevision) { toggle.checked = true; toggle.indeterminate = false; }
                        await closeConnectionsAfterDnsChange();
                    } catch (err) {
                        if (err instanceof SupersededDnsWrite) return;
                        dnsLogger.error('Failed to apply the saved DNS servers', err);
                        if (isDnsRecoveryError(err)) { showDnsRecovery(err); return; }
                        showNotification(/** @type {any} */ (translations)[currentLang]?.dnsServersApplyFailed || 'DNS servers saved, but the core couldn’t switch to them.', 'error');
                    }
                });
            } catch (err) {
                dnsLogger.error('Failed to save DNS config', err);
                showNotification(/** @type {any} */ (translations)[currentLang]?.dnsConfigSaveFailed || 'Failed to save DNS configuration', 'error');
            }
        });
    }

    toggle.addEventListener('change', (e) => {
        // Reject at event time: a queued change from a disabled control must
        // not become eligible when a later confirmed reload clears recovery.
        if (toggle.disabled || dnsNeedsRecovery) return;
        // The choice is the one this click made, read now: by the time the
        // queue reaches it, an earlier toggle's rollback may have changed
        // the checkbox.
        const enabled = /** @type {HTMLInputElement} */ (e.target).checked;
        dnsChoiceRevision++;
        void reapply.userChange((isLatest) => setDnsRewrite(/** @type {HTMLInputElement} */ (toggle), enabled, isLatest));
    });

    await startupSync;
}
