// @ts-check
import { t } from '../../i18n.js';
import { formatBytes } from '../../utils/format.js';

/** @param {{progress?: string, receivedBytes?: number, downloadBytes?: number}} row */
export function transferProgress({ progress, receivedBytes, downloadBytes }) {
    if (progress === 'downloading') {
        if (typeof receivedBytes !== 'number' || !Number.isSafeInteger(receivedBytes) || receivedBytes < 0) {
            return t('updStageDownloading');
        }
        const received = formatBytes(receivedBytes);
        if (typeof downloadBytes !== 'number' || !Number.isSafeInteger(downloadBytes) || downloadBytes <= 0) {
            return [t('updStageDownloading'), received].join(' · ');
        }
        const percent = Math.min(100, Math.floor(receivedBytes * 100 / downloadBytes));
        return [t('kernelExtDownloading', { percent }), received + ' / ' + formatBytes(downloadBytes)].join(' · ');
    }
    if (progress === 'verifying' || progress === 'publishing' || progress === 'inspecting') {
        return t('kernelExt' + progress[0].toUpperCase() + progress.slice(1));
    }
    return null;
}
