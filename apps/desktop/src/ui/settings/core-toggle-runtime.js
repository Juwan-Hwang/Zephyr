// @ts-check
/** Confirm one toggle after another field's reload superseded its acknowledgement.
 * @param {string} key @param {boolean} wanted
 * @param {{ read: () => Promise<any>, ready: () => Promise<number|null>, core: () => number, revision: () => number }} deps
 * @returns {Promise<() => boolean>}
 */
export async function confirmCoreToggleCurrent(key, wanted, { read, ready, core, revision }) {
    const instance = core();
    const watermark = revision();
    const current = () => core() === instance && revision() === watermark;
    const before = await ready().catch(() => null);
    if (!Number.isSafeInteger(before) || !current()) return () => false;
    const config = await read().catch(() => null);
    const after = await ready().catch(() => null);
    if (before !== after || !current() || typeof config?.[key] !== 'boolean' || config[key] !== wanted) return () => false;
    return current;
}
