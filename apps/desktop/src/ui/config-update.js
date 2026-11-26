// @ts-check
/**
 * How to report the result of `update_config` (a patch written to the run
 * config, the active profile and hot-reloaded into the core).
 *
 * @module ui/config-update
 */

/**
 * @typedef {Object} ConfigUpdateResult
 * @property {boolean} files_saved        - run config and (when one is active) the profile were written
 * @property {boolean} [run_config_saved] - the run config was written
 * @property {boolean} [profile_saved]    - the active profile took the patch (true when none needed it)
 * @property {string}  [profile_error]    - why the profile did not take the patch
 * @property {boolean} hot_reload_success - the core reloaded the run config
 * @property {boolean} [reload_unconfirmed] - the reload reached the core unconfirmed: it may still apply
 * @property {boolean} [reload_retired] - the response belongs to a stopped or replaced core
 * @property {boolean} [retired_reload_accepted] - that retired core accepted the write, without confirming the current runtime
 * @property {number} [reload_revision] - native ordering of config updates
 * @property {string}  message            - human-readable status
 */

let latestReloadRevision = 0;

/** Current confirmed-or-unconfirmed full-reload ordering watermark. */
export function configUpdateRevision() { return latestReloadRevision; }

/** Record native reload order for every caller, including direct rules saves.
 * @param {Partial<ConfigUpdateResult>|null|undefined} result
 */
export function recordConfigUpdate(result) {
    if ((result?.hot_reload_success === true || result?.reload_unconfirmed === true)
        && Number.isSafeInteger(result?.reload_revision)) latestReloadRevision = Math.max(latestReloadRevision, Number(result.reload_revision));
}

/** @param {Partial<ConfigUpdateResult>|null|undefined} result */
export function configUpdateIsCurrent(result) {
    return !Number.isSafeInteger(result?.reload_revision) || Number(result?.reload_revision) >= latestReloadRevision;
}

/**
 * Classify an `update_config` result.
 *
 * - `applied`: every file was saved and the core reloaded it.
 * - `restart`: every file was saved; the core applies it after a restart.
 * - `partial`: the active profile did not take the change, so it is lost
 *   the next time that profile is loaded. The core confirmed the reload.
 * - `unconfirmed`: the reload may still apply. Keep the edit and warning
 *   without recording it as live, whether or not the profile was saved.
 * - `failed`: the active profile did not take it and the core did not reload
 *   it either: it is neither live nor kept (a start rebuilds the run config
 *   from the profile). A reload the core took without confirming it in time
 *   may still apply, so that one reads as `unconfirmed`: the page keeps the
 *   change and offers to save it again, rather than showing the old value
 *   the core may no longer run.
 *
 * @param {Partial<ConfigUpdateResult>|null|undefined} result
 * @returns {'applied'|'restart'|'partial'|'unconfirmed'|'failed'}
 */
export function configUpdateOutcome(result) {
    if (!result?.hot_reload_success && result?.reload_unconfirmed) return 'unconfirmed';
    if (result?.files_saved === false || result?.profile_saved === false) {
        return result?.hot_reload_success ? 'partial' : 'failed';
    }
    if (result?.hot_reload_success) return 'applied';
    return 'restart';
}

/**
 * Send a patch through `update_config`, then refresh the page's copy of the
 * core config. A failed refresh does not make the save a failure: the core
 * and the files already took the patch.
 * @param {Record<string, any>} patch
 * @param {{
 *   update: (patch: Record<string, any>) => Promise<any>,
 *   sync: () => Promise<unknown>,
 *   onSyncError?: (err: unknown) => void,
 * }} deps
 * @returns {Promise<any>} the `update_config` result; rejects only when the update fails.
 *   A failed refresh resolves with the result too, also when `onSyncError` throws
 *   (the save went through all the same)
 */
export async function updateConfigThenSync(patch, { update, sync, onSyncError }) {
    const result = await update(patch);
    recordConfigUpdate(result);
    try {
        await sync();
    } catch (err) {
        try {
            onSyncError?.(err);
        } catch { /* the save went through; a failed notice does not undo it */ }
    }
    return result;
}
