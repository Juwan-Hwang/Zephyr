// @ts-check
/** @typedef {{session: string, instance: number, apply: number}} RunRef */
/** @typedef {{port: number, secret: string}} Controller */

/** @param {any} run @returns {run is RunRef} */
export function validRun(run) {
    return typeof run?.session === 'string' && run.session.length > 0
        && Number.isSafeInteger(run.instance) && run.instance > 0
        && Number.isSafeInteger(run.apply) && run.apply >= 0;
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
