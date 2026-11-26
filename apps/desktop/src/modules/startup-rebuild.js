// @ts-check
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
