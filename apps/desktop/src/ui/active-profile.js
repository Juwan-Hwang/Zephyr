// @ts-check
/**
 * The profile the core runs, when it is not the stored `last_config`
 * (saving it as the active one failed, or a restart fell back to another
 * profile): every place that saves a node or group choice for "the current
 * profile" asks here first.
 */
import { Bus, Events } from './events.js';

/** @type {string|null} */
let unsaved = null;
/** The profile the core was last reported running (null: minimal config, or not reported yet). */
/** @type {string|null} */
let lastRunning = null;
/** Bumped each time the core is reported running another profile (a rename is no switch). */
let runningSwitches = 0;
/** The core runs the built-in minimal config: no profile to save choices under. */
let minimal = false;
/** Renames under way: saved by the backend, maybe not yet noted here. */
let renamesPending = 0;
/** @type {Array<() => void>} */
let renamesSettledWaiters = [];
/** Renames so far, oldest first, with when each was noted, so a name held across a wait can follow them. */
/** @type {Array<[string, string, number]>} */
const renames = [];

/**
 * Record the outcome of saving `name` as the active profile.
 * @param {string} name
 * @param {boolean} saved
 */
export function noteActiveProfile(name, saved) {
    unsaved = saved ? null : name;
}

/**
 * A core restart reported the profile it now runs (`active_config`; null
 * for the built-in minimal config). Restarts that are not a switch (TUN,
 * Geo data, a subscription update, custom arguments) start the stored
 * profile, or another one when that fails to load, so the report replaces
 * any earlier record.
 * @param {unknown} running
 */
export function noteRunningProfile(running) {
    minimal = running === null;
    const next = typeof running === 'string' && running ? running : null;
    if (next !== lastRunning) runningSwitches++;
    lastRunning = next;
    unsaved = typeof running === 'string' && running ? running : null;
}

/**
 * The profile the core was last reported running at startup or a restart,
 * whether or not it is the stored one ('' when unknown or minimal).
 * @returns {string}
 */
export function runningProfileName() {
    return lastRunning || '';
}

/**
 * Which run of profiles this is: it changes when the core switches to
 * another profile, also one that is switched away from and back to, and
 * stays when the running profile is only renamed.
 * @returns {number}
 */
export function runningProfileSwitches() {
    return runningSwitches;
}

/**
 * A profile was renamed: a record of it follows the new name.
 * @param {string} oldName
 * @param {string} newName
 */
export function noteProfileRenamed(oldName, newName) {
    if (unsaved && unsaved === oldName && newName) unsaved = newName;
    if (lastRunning && lastRunning === oldName && newName) lastRunning = newName;
    if (oldName && newName && oldName !== newName) renames.push([oldName, newName, Date.now()]);
}

/**
 * A rename is about to be saved: until the returned function is called
 * (after noteProfileRenamed, or when it failed), the stored settings may
 * already name the new file while followers still give the old name.
 * @returns {() => void} call once the rename is noted or failed
 */
export function beginProfileRename() {
    renamesPending++;
    let done = false;
    return () => {
        if (done) return;
        done = true;
        renamesPending--;
        if (renamesPending > 0) return;
        const waiters = renamesSettledWaiters;
        renamesSettledWaiters = [];
        for (const resolve of waiters) resolve();
    };
}

/**
 * Resolves once no rename is between its save and its note here.
 * @returns {Promise<void>}
 */
export function profileRenamesSettled() {
    if (renamesPending === 0) return Promise.resolve();
    return new Promise((resolve) => { renamesSettledWaiters.push(resolve); });
}

/**
 * Follow a profile name through the renames made from now on: whoever holds
 * the name across a wait asks for its current one afterwards.
 * @param {string} name
 * @param {number} [recentMs] also follow renames noted up to this long
 *   before the call: a name that was in flight to here (a backend notice)
 *   may already have been renamed when it arrives
 * @returns {() => string} the name now, after any rename since this call
 */
export function followProfileName(name, recentMs = 0) {
    let from = renames.length;
    if (recentMs > 0) {
        const since = Date.now() - recentMs;
        while (from > 0 && renames[from - 1][2] >= since) from--;
    }
    return () => {
        let now = name;
        for (let i = from; i < renames.length; i++) {
            if (renames[i][0] === now) now = renames[i][1];
        }
        return now;
    };
}

/**
 * Whether another profile was renamed to this name up to `recentMs` ago: the
 * name then stood for two files in that time (a.yaml renamed away, then
 * b.yaml renamed to a.yaml).
 * @param {string} name
 * @param {number} recentMs
 * @returns {boolean}
 */
export function profileNameTakenRecently(name, recentMs) {
    const since = Date.now() - recentMs;
    for (let i = renames.length - 1; i >= 0 && renames[i][2] >= since; i--) {
        if (renames[i][1] === name) return true;
    }
    return false;
}

/**
 * Whether the core runs the built-in minimal config (the profile failed to
 * load). Unlike an empty activeProfile(), a missing stored last_config does
 * not count: the core then runs config.yaml.
 * @returns {boolean}
 */
export function isMinimalConfigRunning() {
    return minimal;
}

/**
 * The profile the core runs. While it runs the minimal config this is '':
 * the stored `last_config` is the profile that failed to load, the fallback
 * (`config.yaml`) is a real profile too, and choices made on the minimal
 * config belong to neither, so callers save nothing.
 * @param {{ last_config?: string|null }|null|undefined} settings the stored settings
 * @param {string} [fallback] when neither is known
 * @returns {string}
 */
export function activeProfile(settings, fallback = '') {
    if (minimal) return '';
    return unsaved || settings?.last_config || fallback;
}

/**
 * The profile lists mark as current, and that is restarted when it is
 * updated: the running one, as for activeProfile, except that while the
 * minimal config runs it is the stored profile (the one that failed to
 * load), so updating or picking it tries it again.
 * @param {{ last_config?: string|null }|null|undefined} settings the stored settings
 * @param {string} [fallback] when neither is known
 * @returns {string}
 */
export function currentProfile(settings, fallback = '') {
    return unsaved || settings?.last_config || fallback;
}

Bus.on(Events.CORE_RESTARTED, (/** @type {any} */ payload) => {
    if (payload && 'activeConfig' in payload) noteRunningProfile(payload.activeConfig);
});
