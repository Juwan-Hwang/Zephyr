// @ts-check
import { t } from '../../i18n.js';

/** @param {{progress?: string, receivedBytes?: number, downloadBytes?: number}} row */
export function transferProgress({ progress, receivedBytes, downloadBytes }) {
    if (progress === 'downloading' && typeof receivedBytes === 'number' && Number.isFinite(receivedBytes)
        && typeof downloadBytes === 'number' && Number.isFinite(downloadBytes) && downloadBytes > 0) {
        const percent = Math.min(100, Math.max(0, Math.floor(receivedBytes * 100 / downloadBytes)));
        return t('kernelExtDownloading', { percent });
    }
    if (progress === 'verifying' || progress === 'publishing' || progress === 'inspecting') {
        return t('kernelExt' + progress[0].toUpperCase() + progress.slice(1));
    }
    return null;
}
