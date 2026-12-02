// @ts-check
/**
 * Whether `initApp()` can safely skip the startup Prism + overrides rebuild.
 *
 * True only when `start_core` reused an already-running core on the same config
 * AND the backend confirmed a full combined Prism + overrides build is already
 * live on that exact core instance (e.g. lightweight-mode reopen or WebView2
 * crash recovery).
 *
 * @param {any} coreResult
 * @returns {boolean}
 */
export function shouldSkipStartupRebuild(coreResult) {
    return coreResult?.already_running === true && coreResult?.prism_already_applied === true;
}

/**
 * Whether one-shot cold-boot side effects (such as Windows TCP `netsh` auto-apply)
 * should be skipped because the frontend is reattaching to an already-running core.
 *
 * @param {any} coreResult
 * @returns {boolean}
 */
export function shouldSkipStartupAutoApply(coreResult) {
    return coreResult?.already_running === true;
}

/** Bound only the UI startup wait; the rebuild and its late recovery keep running.
 * @param {Promise<unknown>} rebuilding
 * @param {number} [maxWaitMs]
 * @returns {Promise<boolean>} whether the rebuild settled before the UI deadline
 */
export async function waitForStartupRebuild(rebuilding, maxWaitMs = 10_000) {
    /** @type {ReturnType<typeof setTimeout>|undefined} */
    let timer;
    /** @type {Promise<boolean>} */
    const expired = new Promise((resolve) => { timer = setTimeout(() => resolve(false), maxWaitMs); });
    try {
        return await Promise.race([
            rebuilding.then(() => true),
            expired,
        ]);
    } finally {
        clearTimeout(timer);
    }
}
