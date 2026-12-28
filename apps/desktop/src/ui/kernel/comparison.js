// @ts-check
import { probeKernel } from '../../kernel-client.js';
import { t } from '../../i18n.js';

// Only the sanitized form produced by zephyr_kernel::comparison::report_version.
const reportVersion = /^\d{1,20}\.\d{1,20}\.\d{1,20}(?:-(?:prerelease|(?:alpha|beta|rc)(?:\.(?:0|[1-9]\d{0,3}))?))?$/;

/** @param {any} side @param {string} kind */
function summary(side, kind) {
    if (side?.kind !== kind || typeof side.version !== 'string' || !reportVersion.test(side.version)
        || side.attempts !== 3 || !Number.isInteger(side.successes) || side.successes < 0 || side.successes > 3
        || (side.successes === 0 ? side.medianMs !== null
            : !Number.isInteger(side.medianMs) || side.medianMs < 1 || side.medianMs > 3000)) {
        throw new TypeError('Invalid sample');
    }
    return `${kind} ${side.version} · ${side.successes}/3 · ${side.medianMs === null ? '–' : `${side.medianMs} ms`}`;
}

/** @param {any} ready @param {HTMLButtonElement} apply @param {() => boolean} current */
export function comparisonControls(ready, apply, current) {
    const slots = ready.managed?.probeSlots;
    const candidate = ready.kind;
    if (typeof candidate !== 'string' || !/^[a-z][a-z0-9-]{0,31}$/.test(candidate)
        || candidate === 'mihomo' || !Array.isArray(slots) || !slots.length
        || slots.some(slot => !Number.isSafeInteger(slot) || slot < 0)) return null;
    const controls = document.createElement('div');
    controls.className = 'flex flex-wrap items-center gap-2 mt-2 text-xs';
    const node = document.createElement('select');
    node.className = 'min-w-0 max-w-full rounded-lg bg-[var(--zephyr-bg-muted)] px-3 py-2';
    node.setAttribute('aria-label', 'proxies');
    for (const slot of slots) {
        const option = document.createElement('option');
        option.textContent = `proxies[${slot}]`;
        option.value = String(slot);
        node.append(option);
    }
    const start = document.createElement('button');
    start.type = 'button';
    start.className = 'btn btn-secondary';
    start.textContent = `${t('testLatency')} · Google HTTPS`;
    const output = document.createElement('output');
    output.className = 'w-full whitespace-pre-line break-words text-[var(--text-secondary)]';
    node.addEventListener('change', () => { output.value = ''; });
    start.addEventListener('click', async () => {
        if (!current() || start.disabled || node.selectedIndex < 0) return;
        const slot = slots[node.selectedIndex];
        start.disabled = node.disabled = apply.disabled = true;
        output.value = t('checking');
        try {
            const result = await probeKernel(ready.planId, slot);
            if (!current()) return;
            if (!Number.isSafeInteger(result?.elapsedMs) || result.elapsedMs < 0
                || !['tun', 'different-semantics', 'incomplete'].includes(result.outcome)) throw new TypeError('Invalid report');
            const lines = [summary(result.current, 'mihomo'), summary(result.candidate, candidate)];
            const reason = result.outcome === 'tun' ? 'TUN · ' : '';
            output.value = [`${reason}${t('kernelProbeSummary')} · ${result.elapsedMs} ms`, ...lines].join('\n');
        } catch (error) {
            if (current()) output.value = t(error === 'selection' ? 'kernelProbeUnsupported' : 'kernelExtOperationError');
        } finally {
            if (current()) start.disabled = node.disabled = apply.disabled = false;
        }
    });
    controls.append(node, start, output);
    return controls;
}
