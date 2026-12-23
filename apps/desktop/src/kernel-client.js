// @ts-check
/**
 * Public controller surface. Preserve function identity for traffic and
 * connections, including cancellation, retries and subscription handles.
 * Host commands unrelated to the kernel stay in api.js.
 */
import { COMMANDS } from '@zephyr/shared';
import { invoke } from './api.js';

export const transport = 'direct-clash';

export function getKernelInfo() {
    return invoke(COMMANDS.GET_KERNEL_INFO);
}

export {
    getConfig, patchConfig, reloadConfig, getProxies, getProxiesMerged,
    getProxyProviders, getProxyRecord, switchProxy, switchProxyResult,
    getConnections, closeConnection, closeAllConnections, testProxy, restartCore,
} from './api.js';
export { connectTraffic, forceReconnect } from './websocket.js';
