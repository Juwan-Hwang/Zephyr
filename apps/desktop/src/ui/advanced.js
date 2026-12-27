// @ts-check
/**
 * Advanced settings editor - dynamic core configuration engine.
 * Uses createCollapsible for reusable panel rendering.
 */

import { invoke, bundledWriteRun, ownsWriteRun, coreReplacements, currentKernelSession } from '../api.js';
import { getConfig } from '../kernel-client.js';
import { SVG_ICONS } from './icons.js';
import { showNotification } from './notifications.js';
import { createCollapsible } from './collapsible.js';
import { invalidateConfigCache } from './cache.js';
import { toError } from '../types/guards.js';
import { COMMANDS } from '@zephyr/shared';
import { Bus, Events } from './events.js';
import { configUpdateOutcome, recordConfigUpdate, configUpdateIsCurrent } from './config-update.js';
import { translations, currentLang, t as tCount } from '../i18n.js';
import { generateDomId } from '../utils/dom-id.js';

// --- Helpers ---

/**
 * Current-language string with an English fallback (sync; the page renders after i18n is loaded).
 * @param {string} key
 * @param {string} fallback
 * @returns {string}
 */
function tr(key, fallback) {
    const all = /** @type {Record<string, Record<string, unknown>>} */ (/** @type {unknown} */ (translations));
    const v = all[currentLang]?.[key] ?? all.en?.[key];
    return typeof v === 'string' && v ? v : fallback;
}

/** Read only the configured profile for the rules page's offline view. */
export async function getActiveConfigContent() {
    const settings = await invoke(COMMANDS.GET_SETTINGS);
    const configName = settings?.last_config;
    if (typeof configName !== 'string' || !configName) return null;
    const content = await invoke(COMMANDS.READ_CONFIG_FILE, { configPath: configName });
    if (typeof content !== 'string') return null;
    return { configName, content };
}

/** @typedef {(value: any) => void} Edit */

// Treat each key literally. Dots and brackets cannot redirect the edit.
/** @param {Edit} edit @param {string} key @returns {Edit} */
function field(edit, key) {
    return value => {
        if (!key || ['__proto__', 'constructor', 'prototype'].includes(key)) return;
        edit({ [key]: value });
    };
}

let renderRevision = 0;

export async function renderAdvancedSettings() {
    const container = document.getElementById('advanced-settings-container');
    if (!container) return;
    const revision = ++renderRevision;
    const run = bundledWriteRun();
    const session = currentKernelSession();
    const expectProfile = session?.activeConfig;
    const process = coreReplacements();
    container.replaceChildren();
    container.inert = false;
    if (!run || !expectProfile || expectProfile === 'run_config.yaml' || session?.info.federated) {
        container.textContent = tr('notifNoActiveConfig', 'No editable configuration');
        return;
    }

    /** @param {object} patch */
    const save = async (patch) => {
        if (revision !== renderRevision || container.inert) return;
        container.inert = true;
        try {
            if (!ownsWriteRun(run)) throw new Error('stale');
            const result = await invoke(COMMANDS.UPDATE_CONFIG, { patch, expectProfile, run });
            recordConfigUpdate(result);
            invalidateConfigCache();
            if (result?.reload_retired || !configUpdateIsCurrent(result)) return;
            const outcome = configUpdateOutcome(result);
            if (process === coreReplacements() && (result?.hot_reload_success || result?.reload_unconfirmed)) {
                Bus.emit(Events.CONFIG_UPDATED, {
                    reloaded: !!result.hot_reload_success,
                    restoreRuntime: !!result.reload_unconfirmed,
                    restoreDns: true,
                });
                void import('./proxies.js').then(m => m.syncCoreConfig()).catch(() => {});
            }
            if (revision !== renderRevision) return;
            if (outcome === 'unconfirmed' || outcome === 'partial') {
                showNotification(result.message || tr('kernelUnconfirmed', 'Unconfirmed'), 'warning');
            } else if (process === coreReplacements()) {
                if (outcome === 'applied') showNotification(tr('configSuccess', 'Saved'), 'success');
                else if (outcome === 'restart' && result?.files_saved) showNotification(tr('requireRestart', 'Restart required'), 'info');
                else showNotification(tr('failedSaveSettings', 'Save failed'), 'error');
            }
        } catch {
            if (revision === renderRevision) showNotification(tr('failedSaveSettings', 'Save failed'), 'error');
        } finally {
            if (revision === renderRevision) void renderAdvancedSettings();
        }
    };

    try {
        const config = await getConfig();
        if (revision !== renderRevision) return;
        if (!config || !ownsWriteRun(run)) throw new Error(tr('notifNoActiveConfig', 'No editable configuration'));
        const fragment = document.createDocumentFragment();
        for (const [key, value] of Object.entries(config)) {
            if (['secret', 'external-controller', 'authentication'].includes(key)) continue;
            const card = renderConfigSection(key, value, key, field(save, key));
            if (card) fragment.appendChild(card);
        }
        container.replaceChildren(fragment);
    } catch (err) {
        if (revision !== renderRevision) return;
        container.textContent = toError(err).message;
    }
}

/**
 * @param {string} title
 * @param {*} obj
 * @param {string} fullKey
 * @param {Edit} edit
 * @param {number} [depth]
 * @returns {Element | null}
 */
function renderConfigSection(title, obj, fullKey, edit, depth = 0) {
    const wrapper = document.createElement('div');

    const isObj = typeof obj === 'object' && obj !== null && !Array.isArray(obj);
    const badgeText = isObj ? `${Object.keys(obj).length}` : undefined;

    const { content, card } = createCollapsible(wrapper, {
        title,
        defaultOpen: depth === 0,
        subLabel: fullKey,
        badgeText,
    });

    card.dataset.key = fullKey;

    // Render content based on type
    if (typeof obj === 'object' && obj !== null) {
        if (Array.isArray(obj)) {
            renderArrayContent(content, obj, fullKey, edit);
        } else {
            renderObjectContent(content, obj, fullKey, edit, depth);
        }
    } else {
        const item = renderConfigItem(title, obj, fullKey, edit);
        content.appendChild(item);
    }

    return wrapper.firstElementChild;
}

/**
 * @param {HTMLElement} container
 * @param {Object} obj
 * @param {string} parentKey
 * @param {Edit} edit
 * @param {number} depth
 */
function renderObjectContent(container, obj, parentKey, edit, depth) {
    for (const [key, value] of Object.entries(obj)) {
        const currentKey = `${parentKey}.${key}`;

        if (typeof value === 'object' && value !== null && !Array.isArray(value) && Object.keys(value).length > 0) {
            const subSection = renderConfigSection(key, value, currentKey, field(edit, key), depth + 1);
            if (subSection) container.appendChild(subSection);
        } else if (Array.isArray(value) && value.length > 0 && typeof value[0] === 'object' && value[0] !== null) {
            const arraySection = renderArraySection(key, value, currentKey, field(edit, key));
            if (arraySection) container.appendChild(arraySection);
        } else {
            const item = renderConfigItem(key, value, currentKey, field(edit, key));
            container.appendChild(item);
        }
    }
}

/**
 * @param {HTMLElement} container
 * @param {Array<*>} arr
 * @param {string} parentKey
 * @param {Edit} edit
 */
function renderArrayContent(container, arr, parentKey, edit) {
    if (arr.length === 0) {
        const empty = document.createElement('div');
        empty.className = "text-xs text-[var(--text-muted)] italic";
        empty.textContent = tr('advancedEmptyList', 'Empty');
        container.appendChild(empty);
        return;
    }

    if (typeof arr[0] === 'object' && arr[0] !== null) {
        /** @type {Array<*>} */
        const items = arr;
        items.forEach((item, index) => {
            /** @type {Edit} */
            const replace = value => edit(items.map((old, i) => i === index ? value : old));
            const itemCard = document.createElement('div');
            itemCard.className = "bg-[var(--zephyr-bg-input)] rounded-lg p-3 space-y-2";

            const idxHeader = document.createElement('div');
            idxHeader.className = "text-2xs text-[var(--text-muted)] font-mono mb-2";
            idxHeader.textContent = `[${index}]`;
            itemCard.appendChild(idxHeader);

            if (item && typeof item === 'object' && !Array.isArray(item)) {
                for (const [k, v] of Object.entries(item)) {
                    /** @type {Edit} */
                    const merge = patch => replace({ ...item, ...patch });
                    const itemRow = renderConfigItem(k, v, `${parentKey}[${index}].${k}`, field(merge, k));
                    itemCard.appendChild(itemRow);
                }
            } else {
                const itemRow = renderConfigItem('', item, `${parentKey}[${index}]`, replace);
                itemCard.appendChild(itemRow);
            }

            container.appendChild(itemCard);
        });
    } else {
        renderSimpleArrayEditor(container, arr, parentKey, edit);
    }
}

/**
 * @param {string} title
 * @param {Array<*>} arr
 * @param {string} fullKey
 * @param {Edit} edit
 * @returns {Element | null}
 */
function renderArraySection(title, arr, fullKey, edit) {
    const wrapper = document.createElement('div');

    const { content, card: _card } = createCollapsible(wrapper, {
        title,
        defaultOpen: false,
        badgeText: `${arr.length}`,
        cardClass: 'bg-[var(--zephyr-bg-input)] rounded-lg overflow-hidden',
        headerClass: 'p-3',
        contentClass: 'border-t border-[var(--zephyr-border-subtle)] space-y-2 p-3',
    });

    renderArrayContent(content, arr, fullKey, edit);

    return wrapper.firstElementChild;
}

/**
 * @param {HTMLElement} container
 * @param {Array<*>} arr
 * @param {string} fullKey
 * @param {Edit} edit
 */
function renderSimpleArrayEditor(container, arr, fullKey, edit) {
    const wrapper = document.createElement('div');
    wrapper.className = "space-y-1";

    const textarea = document.createElement('textarea');
    textarea.className = "form-control form-control-mono w-full min-h-[60px] px-3 py-2 text-2xs resize-y";
    textarea.setAttribute('aria-label', `Edit ${fullKey}`);
    textarea.value = arr.join('\n');
    textarea.rows = Math.max(1, Math.min(arr.length, 10));

    textarea.onchange = () => {
        const newValue = textarea.value.split('\n').filter(line => line.trim() !== '');
        edit(newValue);
    };

    wrapper.appendChild(textarea);
    container.appendChild(wrapper);
}

/**
 * @param {string} key
 * @param {*} value
 * @param {string} fullKey
 * @param {Edit} edit
 * @returns {HTMLElement}
 */
function renderConfigItem(key, value, fullKey, edit) {
    const row = document.createElement('div');
    row.className = "flex items-center justify-between w-full gap-4 py-1 min-h-[40px]";
    row.dataset.fullKey = fullKey;

    // Label
    const labelContainer = document.createElement('div');
    labelContainer.className = "shrink-0 min-w-0";

    // The config key itself is the label (it is what the YAML says); no second, re-cased copy.
    const label = document.createElement('p');
    const labelId = generateDomId('adv-item-label');
    label.id = labelId;
    label.className = "text-xs font-medium font-mono text-[var(--text-secondary)] truncate";
    label.textContent = key || (fullKey.split('.').pop() || '');
    label.title = fullKey;
    labelContainer.appendChild(label);

    row.appendChild(labelContainer);

    // Value container
    const valueContainer = document.createElement('div');
    valueContainer.className = "flex-1 max-w-[200px] flex justify-end";

    if (typeof value === 'boolean') {
        const toggleLabel = document.createElement('label');
        toggleLabel.className = "ios-switch";

        const input = document.createElement('input');
        input.type = "checkbox";
        input.checked = value;
        input.setAttribute('aria-labelledby', labelId);
        input.onchange = () => edit(input.checked);

        const slider = document.createElement('span');
        slider.className = "switch-slider";

        toggleLabel.appendChild(input);
        toggleLabel.appendChild(slider);
        valueContainer.appendChild(toggleLabel);
    } else if (typeof value === 'number') {
        const input = document.createElement('input');
        input.type = "number";
        input.value = String(value);
        input.className = "form-control form-control-md form-control-mono max-w-[100px] text-end";
        input.setAttribute('aria-labelledby', labelId);
        input.onchange = () => edit(Number(input.value));
        valueContainer.appendChild(input);
    } else if (typeof value === 'string') {
        const input = document.createElement('input');
        input.type = "text";
        input.value = value;
        input.className = "form-control form-control-md form-control-mono w-full max-w-[200px] text-end";
        input.setAttribute('aria-labelledby', labelId);
        input.onchange = () => edit(input.value);
        valueContainer.appendChild(input);
    } else if (Array.isArray(value)) {
        const wrapper = document.createElement('div');
        wrapper.className = "flex items-center gap-1.5";

        const badge = document.createElement('span');
        badge.className = "type-badge";
        badge.textContent = tCount('advancedItems', value.length);
        wrapper.appendChild(badge);

        if (value.length > 0 && typeof value[0] !== 'object') {
            const preview = document.createElement('span');
            preview.className = "text-2xs text-[var(--text-tertiary)] font-mono truncate max-w-[80px]";
            preview.textContent = String(value[0]);
            wrapper.appendChild(preview);
        }

        valueContainer.appendChild(wrapper);
    } else if (typeof value === 'object' && value !== null) {
        const badge = document.createElement('span');
        badge.className = "type-badge";
        const keyCount = Object.keys(value).length;
        badge.textContent = tCount('advancedFields', keyCount);
        valueContainer.appendChild(badge);
    } else if (value === null || value === undefined) {
        const wrapper = document.createElement('div');
        wrapper.className = "flex items-center gap-1";

        const badge = document.createElement('span');
        badge.className = "type-badge italic";
        badge.textContent = value === null ? "null" : "undefined";
        wrapper.appendChild(badge);

        const setBtn = document.createElement('button');
        setBtn.type = "button";
        setBtn.className = "text-2xs text-accent hover:text-accent/80 px-1.5 py-0.5 rounded-sm transition-colors";
        setBtn.title = tr('advancedSetValue', 'Set value');
        setBtn.setAttribute('aria-label', `${tr('advancedSetValue', 'Set value')}: ${fullKey}`);
        // eslint-disable-next-line no-unsanitized/property -- static SVG constant
        setBtn.innerHTML = SVG_ICONS.plus; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        setBtn.onclick = (e) => {
            e.stopPropagation();
            const input = document.createElement('input');
            input.type = "text";
            input.className = "form-control w-full max-w-[120px] px-2 py-1 text-xs font-mono";
            input.setAttribute('aria-label', `New value for ${fullKey}`);
            input.placeholder = "value...";
            input.onkeydown = (ev) => {
                if (ev.key === 'Enter') {
                    const val = input.value.trim();
                    /** @type {string|boolean|number|Object} */
                    let parsed = val;
                    if (val === 'true') parsed = true;
                    else if (val === 'false') parsed = false;
                    else if (val !== '' && !isNaN(Number(val))) parsed = Number(val);
                    else if (val.startsWith('{') || val.startsWith('[')) {
                        try { parsed = JSON.parse(val); } catch {}
                    }
                    edit(parsed);
                } else if (ev.key === 'Escape') {
                    wrapper.replaceChildren();
                    wrapper.appendChild(badge);
                    wrapper.appendChild(setBtn);
                }
            };
            wrapper.replaceChildren();
            wrapper.appendChild(input);
            input.focus();
        };
        wrapper.appendChild(setBtn);
        valueContainer.appendChild(wrapper);
    }

    row.appendChild(valueContainer);
    return row;
}

// Re-export helpers for use by other modules
export { renderConfigItem };
