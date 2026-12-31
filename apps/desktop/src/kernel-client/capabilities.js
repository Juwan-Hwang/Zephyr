// @ts-check
import { validRun } from './session.js';

/** Only ordinary startup has a controller before its first host snapshot.
 * Never infer support from a compatibility response or the last session.
 * @param {any} info
 * @param {'proxyProvidersApi'|'providerHealthcheck'|'delayAcceptsHttpUrl'} key
 */
export function supportsRead(info, key) {
    if (!info) return false;
    if (!validRun(info.run) || info.runtimeUnconfirmed || info.native || info.caps?.kind !== info.kind) return false;
    return info.caps?.[key] === true;
}
