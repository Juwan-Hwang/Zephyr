// @ts-check
import { analyzeProfileKernels } from '../../kernel-client.js';
import { t } from '../../i18n.js';
import { formatFileSize } from '../../utils/format.js';

const issues = new Map([
    ['selection', 'kernelCatalogSelection'], ['policy', 'kernelCatalogPolicy'],
    ['build', 'kernelCatalogBuild'], ['dependency', 'kernelCatalogDependencies'],
    ['translation', 'kernelCatalogTranslation'], ['source', 'kernelCatalogSource'],
]);

/** @param {any} candidate */
function description(candidate) {
    if (!candidate) return t('kernelCatalogUnchecked');
    if (candidate.status === 'static') {
        const { selections, losses, helpers, download } = candidate.detail;
        return t('kernelCatalogCost', { selections, losses, helpers, size: formatFileSize(download) });
    }
    const reason = issues.get(candidate.detail);
    return [candidate.status === 'blocked' ? t('kernelCatalogBlocked') : t('unknown'), reason && t(reason)].filter(Boolean).join(' · ');
}

/** @param {HTMLElement} row @param {any} config @param {any} report @param {HTMLDetailsElement|null} editor */
function paint(row, config, report, editor) {
    const kind = config.effective_kernel.kind;
    const source = config.kernel_source === 'override' ? t('kernelProfile') : t('kernelInherited');
    const current = report?.candidates.find((/** @type {any} */ candidate) => candidate.kind === kind);
    const summary = document.createElement('summary');
    const state = current?.status === 'static' ? t('kernelCatalogStatic') : description(current);
    summary.textContent = [kind, source, state].join(' · ');
    row.replaceChildren(summary);
    if (!report) return;
    summary.className = current?.status === 'blocked' ? 'cursor-pointer text-amber-500' : 'cursor-pointer';
    const time = document.createElement('div');
    time.textContent = `${t('kernelCatalogStatic')} · ${new Date(report.sampled * 1000).toLocaleString()}`;
    row.append(time);
    for (const candidate of report.candidates) {
        const line = document.createElement('div');
        line.textContent = `${candidate.kind} · ${description(candidate)}`;
        row.append(line);
    }
    const next = report.recommendation;
    if (!next) return;
    const suggestion = document.createElement('strong');
    suggestion.textContent = t(next === kind ? 'kernelCatalogKeep' : 'kernelCatalogRecommend', { kind: next });
    row.append(suggestion);
    const select = editor?.querySelector('select');
    if (!editor || !select || next === kind || !Array.from(select.options).some(option => !option.disabled && option.value === next)) return;
    const draft = document.createElement('button');
    draft.type = 'button';
    draft.className = 'btn btn-secondary ms-2';
    draft.textContent = t('edit');
    draft.addEventListener('click', () => {
        if (!editor.isConnected || select.disabled) return;
        editor.open = true;
        select.value = next;
        select.dispatchEvent(new Event('change'));
        select.focus();
    });
    row.append(draft);
}

/** Keep a single worker across redraws; detached rows cannot publish late results. */
export function profileEvidence() {
    /** @type {Map<Element, {config: any, editor: HTMLDetailsElement | null}>} */
    const rows = new Map();
    /** @type {Set<HTMLElement>} */
    const visible = new Set();
    let running = false;
    const observer = typeof IntersectionObserver === 'undefined' ? null : new IntersectionObserver(entries => {
        for (const { target, isIntersecting } of entries) {
            if (!rows.has(target) || !(target instanceof HTMLElement)) continue;
            if (isIntersecting) visible.add(target);
            else visible.delete(target);
        }
        void drain();
    });

    async function drain() {
        if (running) return;
        running = true;
        try {
            while (visible.size) {
                const batch = Array.from(visible).slice(0, 12);
                for (const row of batch) {
                    visible.delete(row);
                    observer?.unobserve(row);
                }
                const names = batch.map(row => rows.get(row)?.config.name);
                const results = await analyzeProfileKernels(names).catch(() => []);
                for (const row of batch) {
                    const entry = rows.get(row);
                    rows.delete(row);
                    if (!entry || !row.isConnected || !Array.isArray(results)) continue;
                    const { config, editor } = entry;
                    const result = results.find(item => item?.name === config.name);
                    if (result?.effective_kernel?.kind !== config.effective_kernel.kind
                        || result.effective_kernel.flavor !== config.effective_kernel.flavor
                        || (result.kernel ?? null) !== (config.kernel ?? null)) continue;
                    paint(row, config, result.kernel_evidence, editor);
                }
            }
        } finally {
            running = false;
        }
    }

    return {
        /** @param {HTMLElement} item @param {any} config @param {HTMLDetailsElement|null} editor */
        add(item, config, editor) {
            if (!config.effective_kernel?.kind || config.metadata_unavailable) return;
            const row = document.createElement('details');
            row.dataset.kernelEvidence = '';
            row.className = 'mt-2 space-y-1 break-words text-xs text-[var(--text-secondary)]';
            row.addEventListener('click', event => event.stopPropagation());
            paint(row, config, config.kernel_evidence, editor);
            item.appendChild(row);
            if (!config.kernel_evidence && observer) {
                rows.set(row, { config, editor });
                observer.observe(row);
            }
        },
        reset() {
            observer?.disconnect();
            rows.clear();
            visible.clear();
        },
    };
}
