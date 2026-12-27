// @ts-check
/** @typedef {{session: string, instance: number, apply: number}} RunRef */
/** @typedef {{port: number, secret: string}} Controller */

/** @param {any} run @returns {run is RunRef} */
export function validRun(run) {
    return typeof run?.session === 'string' && run.session.length > 0
        && Number.isSafeInteger(run.instance) && run.instance > 0
        && Number.isSafeInteger(run.apply) && run.apply >= 0;
}

/** A missing generation by itself may also mean unknown ownership.
 * @param {any} info
 */
export function confirmedStopped(info) {
    return info?.run === null && info.runtimeUnconfirmed === false && info.evidence?.level === 'stopped';
}

/** One WebView belongs to a single application process. Never order UUIDs.
 * @param {RunRef} candidate @param {RunRef} previous
 */
export function covers(candidate, previous) {
    return candidate.session === previous.session && (candidate.instance > previous.instance
        || (candidate.instance === previous.instance && candidate.apply >= previous.apply));
}

/** @param {any} value @returns {value is Controller} */
export function validController(value) {
    return Number.isInteger(value?.port) && value.port > 0 && value.port <= 65535
        && typeof value.secret === 'string' && /^[!-~]+$/.test(value.secret);
}

/** A failed or unknown sample must never fall back to the default dialect.
 * @param {any} response
 */
export function validSession(response) {
    const { info, facts, controller } = response ?? {};
    if (!facts || !info || typeof info.kind !== 'string' || !info.kind
        || typeof info.native !== 'boolean' || typeof info.runtimeUnconfirmed !== 'boolean') return false;
    const level = info.evidence?.level;
    if (info.run === null) return controller === null && (info.runtimeUnconfirmed
        ? level === 'unconfirmed' : level === 'stopped');
    if (!validRun(info.run) || info.runtimeUnconfirmed) return false;
    if (info.native) return controller === null && info.caps === null
        && (level === 'process_only' || level === 'local_handshakes');
    if (info.caps?.control === 'LocalRpc') {
        return controller === null && info.caps.kind === info.kind && level === 'routed_ready';
    }
    if (!validController(controller) || info.caps?.kind !== info.kind) return false;
    return info.kind === 'mihomo' ? info.caps.control === 'ClashMihomo' && level === 'applied'
        : info.caps.control === 'ClashSingBox' && level === 'managed_ready';
}

/** @typedef {{slot:number, name:number, members:readonly number[], kind:'balancer'|'static', selected?:number}} RoutedGroup */
/** @typedef {{names:readonly string[], groups:readonly RoutedGroup[]}} RoutedMenu */

/** Keep source labels off the public status and event objects. Invalid slot
 * tables disable only this control, never a confirmed transport.
 * @param {any} response
 * @returns {RoutedMenu|null}
 */
export function routedMenu(response) {
    const { names, groups } = response?.routedMenu ?? {};
    if (response?.info?.caps?.control !== 'LocalRpc' || response.info.evidence?.level !== 'routed_ready'
        || !Array.isArray(names) || !Array.isArray(groups) || !groups.length
        || !names.every(name => typeof name === 'string' && name.trim())
        || new Set(names).size !== names.length) return null;
    /** @param {number} index */
    const named = index => Number.isSafeInteger(index) && index >= 0 && index < names.length;
    let previous = -1;
    let budget = 100000;
    const rows = [];
    for (const row of groups) {
        const { slot, name, members, kind, selected } = row ?? {};
        if (!Number.isSafeInteger(slot) || slot <= previous || !named(name) || !Array.isArray(members)
            || !members.length || members.length > budget || !members.every(named)
            || new Set(members).size !== members.length) return null;
        if (kind === 'balancer') {
            if (members.length < 2 || selected !== undefined) return null;
        } else if (kind !== 'static' || !Number.isSafeInteger(selected) || selected < 0 || selected >= members.length) return null;
        previous = slot;
        budget -= members.length;
        rows.push(Object.freeze({ slot, name, members: Object.freeze(members.slice()), kind, selected }));
    }
    return Object.freeze({ names: Object.freeze(names.slice()), groups: Object.freeze(rows) });
}
