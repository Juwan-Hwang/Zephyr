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

export function listKernels() {
    return invoke(COMMANDS.LIST_KERNELS);
}

/** @param {string} kind */
export function checkKernelUpdate(kind) {
    return invoke(COMMANDS.CHECK_KERNEL_UPDATE, { kind });
}

/** @param {string} kind */
export function installKernel(kind) {
    return invoke(COMMANDS.INSTALL_KERNEL, { kind });
}

/** @param {string} kind */
export function uninstallKernel(kind) {
    return invoke(COMMANDS.UNINSTALL_KERNEL, { kind });
}

/**
 * @param {string} kind
 * @param {string} ticket
 */
export function cancelKernelInstall(kind, ticket) {
    return invoke(COMMANDS.CANCEL_KERNEL_INSTALL, { kind, ticket });
}

export {
    getConfig, patchConfig, reloadConfig, getProxies, getProxiesMerged,
    getProxyProviders, getProxyRecord, switchProxy, switchProxyResult,
    getConnections, closeConnection, closeAllConnections, testProxy, restartCore,
} from './api.js';
export { connectTraffic, forceReconnect } from './websocket.js';
