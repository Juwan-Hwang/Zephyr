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

/**
 * @param {string} kind
 * @param {string} [latestTag]
 */
export function installKernel(kind, latestTag) {
    return invoke(COMMANDS.INSTALL_KERNEL, latestTag === undefined ? { kind } : { kind, latestTag });
}

/**
 * @param {string} kind
 * @param {string} [latestTag]
 * @param {{archiveSha256: string, cleanupOnly: boolean}} [slot]
 */
export function uninstallKernel(kind, latestTag, slot) {
    const target = latestTag === undefined ? { kind } : { kind, latestTag };
    return invoke(COMMANDS.UNINSTALL_KERNEL, slot === undefined ? target : {
        ...target, archiveSha256: slot.archiveSha256, cleanupOnly: slot.cleanupOnly,
    });
}

/**
 * @param {string} kind
 * @param {string} ticket
 */
export function cancelKernelInstall(kind, ticket) {
    return invoke(COMMANDS.CANCEL_KERNEL_INSTALL, { kind, ticket });
}

/** Opens the host's file picker and consent dialog. */
export function previewNativeKernel() {
    return invoke(COMMANDS.PREVIEW_NATIVE_KERNEL);
}

/** @param {string} operationId */
export function preflightNativeKernel(operationId) {
    return invoke(COMMANDS.PREFLIGHT_NATIVE_KERNEL, { operationId });
}

/** @param {string} id The pending operation ID or its completed plan ID. */
export function cancelNativePreflight(id) {
    return invoke(COMMANDS.CANCEL_NATIVE_PREFLIGHT, { id });
}

export {
    getConfig, patchConfig, reloadConfig, getProxies, getProxiesMerged,
    getProxyProviders, getProxyRecord, switchProxy, switchProxyResult,
    getConnections, closeConnection, closeAllConnections, testProxy, restartCore,
} from './api.js';
export { connectTraffic, forceReconnect } from './websocket.js';
