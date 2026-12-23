// @ts-check
/**
 * Rules engine UI - manage custom routing rules.
 * Extracted from ui.js for modularity.
 */

import { escapeHtml, escapeAttr } from '../utils/sanitize.js';
import { getPolicyColor } from '../utils/rule-utils.js';
import { rulesLogger } from '../utils/logger.js';
import { showNotification } from './notifications.js';
import { initCustomDropdown } from './dropdown.js';
import { translations, currentLang } from '../i18n.js';
import { invoke, coreReplacements } from '../api.js';
import { closeAllConnections } from '../kernel-client.js';
import { COMMANDS } from '@zephyr/shared';
import { fetchAndConvertSRRules } from '../rules.js';
import { SVG_ICONS } from './icons.js';
import { getActiveConfigContent } from './advanced.js';
import { validateConfig, isPrismRule } from './prism.js';
import { configUpdateOutcome, recordConfigUpdate, configUpdateIsCurrent } from './config-update.js';
import { toError } from '../types/guards.js';
import { readRunningProfile } from './running-profile.js';
import { Bus, Events } from './events.js';
import { mergedValue } from './rule-library/yaml-utils.js';

// --- State ---

/** @type {string[]} */
let currentConfigRules = [];
/** @type {string[]} */
let originalConfigRules = [];
/**
 * The profile the rules on the page were read from: '' when read while the
 * core ran its minimal config, null before a read or when they belong to no
 * profile known to run.
 * @type {string|null}
 */
let rulesProfile = null;
/** @type {number|null} Core generation owning the page's current draft. */
let rulesCore = null;

/** Bumped on each read of the rules: a save started before it owns no baseline. */
let rulesLoads = 0;
/** Reads that committed page state, including reads started before a save. */
let rulesReadCommits = 0;
/** File state from the latest committed read, independent of a retained draft baseline.
 * @type {{profile: string, core: number, rules: string}|null} */
let latestFileRead = null;
/** A dispatched save protects its same-baseline draft from concurrent reads.
 * @type {{profile: string|null, core: number, fileRules: string, submittedRules: string, edits: number, dispatched: boolean, recoveredDraft?: {rules: string[], edits: number}}|null}
 */
let activeRulesSave = null;
/** Rules saves that changed the profile or the core: a read that began
 * before one finished may hold the rules from before it. */
let rulesSaves = 0;

/**
 * A save left the rules live in the core but not in the profile (a partial
 * save): Save stays available, also once the list matches the profile again,
 * because the core still runs the other list.
 */
let profileBehindCore = false;
/**
 * Rules a partial save made live that their profile file did not take,
 * with that profile: the page shows them (still unsaved) when it is read
 * again while that profile runs, not the file's older rules.
 * @type {{ profile: string, rules: any[], fileRules: string, core: number, conflicted?: boolean } | null}
 */
let unsavedLiveRules = null;
/**
 * The list the newest read put on the page (the file's rules, or the ones a
 * partial save left live): the page still matches it until the user edits.
 * @type {any[]}
 */
let loadedRules = [];
/** Bumped on each edit of the page's list: a read that began before one
 * does not replace the edited list of the same profile. */
let rulesEdits = 0;
/** Most recent user edits per profile, independent of which page is now shown.
 * @type {Map<string, {rules: string[], edits: number}>} */
const profileDraftEdits = new Map();
function noteRuleEdit() {
    rulesEdits += 1;
    if (rulesProfile) profileDraftEdits.set(rulesProfile, { rules: [...currentConfigRules], edits: rulesEdits });
}
/** Drafts preserved for manual review, never an automatic retry. @type {Map<string, string[]>} */
const conflictDrafts = new Map();

function renderConflictDraft() {
    document.getElementById('rules-conflict-draft')?.remove();
    const profile = rulesProfile;
    const conflictDraft = profile ? conflictDrafts.get(profile) : undefined;
    if (!conflictDraft || !profile) return;
    const list = document.getElementById('rules-list');
    if (!list) return;
    const panel = document.createElement('div');
    panel.id = 'rules-conflict-draft';
    panel.className = 'space-y-2';
    const label = document.createElement('p');
    const t = /** @type {any} */ (translations)[currentLang];
    label.textContent = `${t.unsavedChanges}: ${t.rulesChangedBeforeRetry}`;
    const text = document.createElement('textarea');
    text.readOnly = true;
    text.className = 'form-control w-full font-mono';
    text.value = conflictDraft.join('\n');
    text.rows = Math.min(8, Math.max(3, conflictDraft.length));
    text.setAttribute('aria-label', label.textContent);
    const copy = document.createElement('button');
    copy.type = 'button';
    copy.textContent = t.copy || 'Copy';
    copy.addEventListener('click', async () => {
        try { await (await import('./tray.js')).copyToClipboard(text.value); }
        catch { text.focus(); text.select(); }
    });
    const dismiss = document.createElement('button');
    dismiss.type = 'button';
    dismiss.textContent = t.close || 'Close';
    dismiss.dataset.dismissConflictDraft = 'true';
    dismiss.addEventListener('click', () => {
        conflictDrafts.delete(profile);
        renderConflictDraft();
        updateSaveRulesBtnVisibility();
    });
    panel.append(label, text, copy, dismiss);
    list.insertAdjacentElement('beforebegin', panel);
}

// --- Public API ---

export async function initRulesPage() {
    const list = document.getElementById('rules-list');
    if (!list) return;

    // The rules come from loadRules below, which binds them to the profile
    // the core runs and keeps edits made meanwhile: no separate first read
    // fills the page outside those guards.

    // Add UI Listeners (only once)
    if (!list.dataset.init) {
        list.dataset.init = 'true';
        const form = document.getElementById('add-rule-form');
        const addBtn = document.getElementById('add-rule-btn');
        const cancelBtn = document.getElementById('cancel-add-rule-btn');
        const confirmBtn = document.getElementById('confirm-add-rule-btn');

        // Initialize custom dropdowns for rule form
        /** @type {any} */ (window).__ruleTypeDropdown = initCustomDropdown({
            wrapId: 'new-rule-type-wrap',
            triggerId: 'new-rule-type-trigger',
            menuId: 'new-rule-type-menu',
            labelId: 'new-rule-type-label',
            selectId: 'new-rule-type',
        });
        /** @type {any} */ (window).__rulePolicyDropdown = initCustomDropdown({
            wrapId: 'new-rule-policy-wrap',
            triggerId: 'new-rule-policy-trigger',
            menuId: 'new-rule-policy-menu',
            labelId: 'new-rule-policy-label',
            selectId: 'new-rule-policy',
        });

        addBtn?.addEventListener('click', () => {
            if (!form) return;
            form.classList.remove('hidden');
            (/** @type {HTMLInputElement} */ (document.getElementById('new-rule-value'))).focus();
        });

        cancelBtn?.addEventListener('click', () => {
            if (!form) return;
            form.classList.add('hidden');
            (/** @type {HTMLInputElement} */ (document.getElementById('new-rule-value'))).value = '';
        });

        confirmBtn?.addEventListener('click', () => {
            if (!form) return;
            const type = (/** @type {HTMLSelectElement} */ (document.getElementById('new-rule-type'))).value;
            const value = (/** @type {HTMLInputElement} */ (document.getElementById('new-rule-value'))).value.trim();
            const policy = (/** @type {HTMLSelectElement} */ (document.getElementById('new-rule-policy'))).value;

            if (type !== 'MATCH' && !value) {
                const t = /** @type {any} */ (translations)[currentLang];
                showNotification(t.valueEmpty || 'Value cannot be empty', 'error');
                return;
            }

            const newRule = type === 'MATCH' ? `${type},${policy}` : `${type},${value},${policy}`;
            currentConfigRules.unshift(newRule);
            noteRuleEdit();
            void renderRulesList();
            updateSaveRulesBtnVisibility();

            form.classList.add('hidden');
            (/** @type {HTMLInputElement} */ (document.getElementById('new-rule-value'))).value = '';
        });

        document.getElementById('save-rules-btn')?.addEventListener('click', saveRules);
        document.getElementById('import-sr-btn')?.addEventListener('click', importSRRules);

        // Search functionality
        const searchInput = document.getElementById('rules-search-input');
        if (searchInput) {
            searchInput.addEventListener('input', (e) => {
                const target = /** @type {HTMLInputElement} */ (e.target);
                void renderRulesList(target.value);
            });
        }
    }

    await loadRules();
}

// --- Internal ---

/**
 * @param {number} [editsAtStart] the edit count when the first of a chain of
 *   reads began: an edit since then is kept (see below)
 */
async function loadRules(editsAtStart = rulesEdits) {
    rulesLoads += 1;
    // Reads can overlap (the page reopened, a refused save reading again):
    // only the newest one fills the page, so an older read finishing last
    // never puts another profile's rules under the newer owner.
    const load = rulesLoads;
    const savesAtLoad = rulesSaves;
    const coreAtLoad = coreReplacements();
    // profileBehindCore is set once the read succeeds: a read that fails
    // leaves the retry of a partial save on offer.
    try {
        // The rules of the profile the core runs (which can be one not
        // stored as the active profile yet). With no profile known or its
        // file unreadable, the stored profile's rules are shown and owned
        // by no profile, so they cannot be saved (see `rulesSaveRefused`).
        const running = await readRunningProfile();
        const activeConfig = running
            ? await invoke(COMMANDS.READ_CONFIG_FILE, { configPath: running })
                .then((/** @type {string} */ content) => ({ configName: running, content }))
                .catch(() => getActiveConfigContent())
            : await getActiveConfigContent();
        if (load !== rulesLoads) return;
        const runningAfterRead = await readRunningProfile();
        if (load !== rulesLoads) return;
        if (running !== runningAfterRead && (running === null || runningAfterRead === null)) {
            notifyProfileUnknown();
            return;
        }
        if ((running === null || runningAfterRead === null)
            && (profileBehindCore || JSON.stringify(currentConfigRules) !== JSON.stringify(originalConfigRules))) {
            // Failed identity reads are not evidence of a profile switch.
            // Keep the draft and its owner until a confirmed read can replace it.
            notifyProfileUnknown();
            return;
        }
        if (runningAfterRead !== running || coreReplacements() !== coreAtLoad) {
            await loadRules(editsAtStart);
            return;
        }
        // A save finished while this read ran: what it read may predate the
        // saved rules, so it reads again.
        if (savesAtLoad !== rulesSaves) {
            await loadRules(editsAtStart);
            return;
        }
        if (!activeConfig) {
            latestFileRead = null;
            rulesReadCommits += 1;
            profileBehindCore = false;
            currentConfigRules = [];
            originalConfigRules = [];
            loadedRules = [];
            rulesProfile = null;
            rulesCore = null;
            renderConflictDraft();
            void renderRulesList();
            // Nothing to save: a Save left from the page's earlier rules goes.
            updateSaveRulesBtnVisibility();
            return;
        }
        const { content, configName } = activeConfig;

        if (typeof jsyaml === 'undefined') {
            const t = /** @type {any} */ (translations)[currentLang];
            showNotification(t.jsYamlError || 'js-yaml is not loaded. Check internet connection.', 'error');
            return;
        }
        const _loadedConfig = jsyaml.load(content);
        const fileRules = mergedValue(_loadedConfig, 'rules') || [];
        // Checked before the list changes owner: a failed read keeps both the
        // rules shown and the profile they belong to.
        if (!Array.isArray(fileRules)) throw new Error('The profile\'s rules are not a list');
        rulesReadCommits += 1;
        latestFileRead = { profile: configName, core: coreReplacements(), rules: JSON.stringify(fileRules) };
        const ownerBefore = rulesProfile;
        if (running && configName === running) rulesProfile = running;
        else rulesProfile = running === '' ? '' : null;
        // A partial save of this profile left the core on newer rules than
        // its file: those are shown, with Save kept for the retry.
        /** @type {any[]} */
        let readRules = fileRules;
        const readsActiveWrite = activeRulesSave !== null && activeRulesSave.profile === rulesProfile
            && activeRulesSave.core === coreReplacements() && activeRulesSave.submittedRules === JSON.stringify(fileRules);
        const fileBaselineChanged = unsavedLiveRules?.profile === configName
            && unsavedLiveRules.fileRules !== JSON.stringify(fileRules) && !readsActiveWrite;
        const replacingConflict = unsavedLiveRules?.conflicted === true || fileBaselineChanged;
        const replacingSubmittedDraft = unsavedLiveRules?.conflicted === true
            && JSON.stringify(currentConfigRules) === JSON.stringify(unsavedLiveRules.rules);
        const profileEdit = profileDraftEdits.get(configName);
        const changedDuringSave = activeRulesSave !== null && activeRulesSave.profile === configName && activeRulesSave.core === coreReplacements()
            && profileEdit && profileEdit.edits > activeRulesSave.edits && JSON.stringify(profileEdit.rules) === JSON.stringify(currentConfigRules)
            && activeRulesSave.fileRules !== JSON.stringify(fileRules)
            && activeRulesSave.submittedRules !== JSON.stringify(fileRules)
            && activeRulesSave.submittedRules !== JSON.stringify(currentConfigRules)
            && (!activeRulesSave.recoveredDraft || activeRulesSave.recoveredDraft.edits !== profileEdit.edits);
        if (changedDuringSave && activeRulesSave && profileEdit && ownerBefore === configName && rulesProfile === configName) {
            activeRulesSave.recoveredDraft = { rules: [...currentConfigRules], edits: profileEdit.edits };
            conflictDrafts.set(configName, [...currentConfigRules]);
        }
        if (replacingConflict && unsavedLiveRules && ownerBefore === configName && rulesProfile === configName
            && JSON.stringify(currentConfigRules) !== JSON.stringify(originalConfigRules)) {
            conflictDrafts.set(configName, [...currentConfigRules]);
        }
        const wasPendingLive = unsavedLiveRules !== null;
        const pageUsesFileBaseline = JSON.stringify(loadedRules) === JSON.stringify(fileRules)
            && JSON.stringify(originalConfigRules) === JSON.stringify(fileRules);
        // Only while the core that took them still runs: a restart (another
        // profile, the minimal config, or the same one again) loads the file.
        if (unsavedLiveRules && (unsavedLiveRules.conflicted || unsavedLiveRules.core !== coreReplacements()
            || fileBaselineChanged)) unsavedLiveRules = null;
        profileBehindCore = false;
        if (unsavedLiveRules && rulesProfile && unsavedLiveRules.profile === rulesProfile) {
            readRules = unsavedLiveRules.rules;
            profileBehindCore = true;
        } else if (rulesProfile !== null) {
            unsavedLiveRules = null;
        }
        // Edited while this read ran (a read again after a save, say): the
        // edits to the same profile's list stay on the page, unsaved, rather
        // than the list read in their place. Another profile's rules replace
        // them: the edits could not be saved there.
        const editedPendingDraft = unsavedLiveRules !== null && unsavedLiveRules.profile === rulesProfile
            && JSON.stringify(currentConfigRules) !== JSON.stringify(unsavedLiveRules.rules);
        const savingSameFile = activeRulesSave !== null && activeRulesSave.dispatched && activeRulesSave.profile === rulesProfile && activeRulesSave.core === coreReplacements()
            && (activeRulesSave.fileRules === JSON.stringify(fileRules) || readsActiveWrite);
        const editedSameBaseline = !replacingSubmittedDraft && JSON.stringify(originalConfigRules) === JSON.stringify(fileRules)
            && JSON.stringify(currentConfigRules) !== JSON.stringify(originalConfigRules);
        const ordinarySameBaseline = !wasPendingLive && activeRulesSave === null && editedSameBaseline;
        const keepEdits = (rulesCore === coreReplacements() || ordinarySameBaseline) && (!replacingConflict || pageUsesFileBaseline)
            && (rulesEdits !== editsAtStart || editedPendingDraft || savingSameFile || editedSameBaseline)
            && rulesProfile !== null && ownerBefore === rulesProfile;
        if (!keepEdits) {
            if (ownerBefore === configName && rulesProfile === configName
                && JSON.stringify(currentConfigRules) !== JSON.stringify(originalConfigRules)
                && JSON.stringify(originalConfigRules) !== JSON.stringify(fileRules)) {
                conflictDrafts.set(configName, [...currentConfigRules]);
            }
            currentConfigRules = [...readRules];
            originalConfigRules = [...fileRules];
            loadedRules = [...readRules];
            rulesCore = coreReplacements();
        }
        if (keepEdits && ordinarySameBaseline) rulesCore = coreReplacements();
        void renderRulesList();
        renderConflictDraft();
        updateSaveRulesBtnVisibility();
    } catch (err) {
        if (load !== rulesLoads) return;
        showNotification(/** @type {any} */ (translations)[currentLang].notifRulesLoadFailed, 'error');
        rulesLogger.error('Failed to load rules', err);
    }
}

/**
 * Render the rules list. Callers fire this and forget it, so it never
 * rejects: a failure is logged here.
 * @param {string} [searchQuery]
 * @returns {Promise<void>}
 */
function renderRulesList(searchQuery = '') {
    return renderRulesListUnguarded(searchQuery).catch((err) => {
        rulesLogger.warn('renderRulesList failed', err);
    });
}

/** Rules list renders, numbered: an older one still awaiting stops adding rows. */
let rulesRenderSeq = 0;

async function renderRulesListUnguarded(/** @type {string} */ searchQuery) {
    const container = document.getElementById('rules-list');
    if (!container) return;
    const renderSeq = ++rulesRenderSeq;
    container.replaceChildren();

    const query = searchQuery.toLowerCase();

    for (let i = 0; i < currentConfigRules.length; i++) {
        const rule = currentConfigRules[i];
        const index = i;
        if (query && !rule.toLowerCase().includes(query)) continue;

        const parts = typeof rule === 'string' ? rule.split(',').map((/** @type {string} */ s) => s.trim()) : [];
        if (parts.length < 2) continue;

        const type = parts[0];
        const value = parts[1];
        const policy = parts[2] || 'Proxy';

        const item = document.createElement('div');
        item.className = 'glass-card p-4 flex items-center justify-between group rtl-slide transition-transform duration-[var(--zephyr-time-standard)] cursor-pointer';

        // Mark Prism-managed rules with a visual indicator
        const isPrismManaged = await isPrismRule(index);
        // A newer render has cleared the list meanwhile: this one's rows (and
        // their indexes into the rules it read) no longer belong in it.
        if (renderSeq !== rulesRenderSeq) return;
        if (isPrismManaged) {
            item.classList.add('ring-1', 'ring-accent/30');
            item.title = 'This rule is managed by Prism Engine';
        }

        // SECURITY FIX: use setAttribute for title instead of innerHTML with escaped value
        // eslint-disable-next-line no-unsanitized/property -- values escaped via escapeHtml() // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        item.innerHTML = `
            <div class="flex items-center gap-4 flex-1">
                <div class="type-badge text-[var(--text-muted)]">${escapeHtml(type)}</div>
                <div class="text-xs text-[var(--text-secondary)] font-mono truncate max-w-[240px]">${escapeHtml(value)}</div>
            </div>
            <div class="flex items-center gap-2">
                <div class="text-2xs font-bold ${getPolicyColor(policy)} uppercase tracking-wider me-2">${escapeHtml(policy)}</div>

                <button type="button" class="btn-move-top-rule opacity-0 group-hover:opacity-100 focus-visible:opacity-100 p-1.5 rounded-sm text-[var(--text-muted)] hover:text-accent hover:bg-accent/10 transition-[opacity,color]" title="${escapeAttr(/** @type {any} */ (translations)[currentLang]?.moveToTop || 'Move to Top')}" aria-label="${escapeAttr(/** @type {any} */ (translations)[currentLang]?.moveToTop || 'Move to Top')}">
                    ${SVG_ICONS.arrowUp}
                </button>
                <button type="button" class="btn-move-bottom-rule opacity-0 group-hover:opacity-100 focus-visible:opacity-100 p-1.5 rounded-sm text-[var(--text-muted)] hover:text-accent hover:bg-accent/10 transition-[opacity,color]" title="${escapeAttr(/** @type {any} */ (translations)[currentLang]?.moveToBottom || 'Move to Bottom')}" aria-label="${escapeAttr(/** @type {any} */ (translations)[currentLang]?.moveToBottom || 'Move to Bottom')}">
                    ${SVG_ICONS.arrowDown}
                </button>
                <button type="button" class="btn-delete-rule opacity-0 group-hover:opacity-100 focus-visible:opacity-100 btn-delete-icon" title="${escapeAttr(/** @type {any} */ (translations)[currentLang]?.delete || 'Delete')}" aria-label="${escapeAttr(/** @type {any} */ (translations)[currentLang]?.delete || 'Delete')}">
                    ${SVG_ICONS.trash}
                </button>
            </div>
        `;

        // Set title attribute safely (no innerHTML injection)
        const valueDiv = item.querySelector('.font-mono.truncate');
        if (valueDiv) valueDiv.setAttribute('title', value);

        // Edit rule on click
        item.addEventListener('click', (e) => {
            const target = /** @type {HTMLElement} */ (e.target);
            if (target.closest('.btn-delete-rule') || target.closest('.btn-move-top-rule') || target.closest('.btn-move-bottom-rule')) return;

            const form = document.getElementById('add-rule-form');
            if (!form) return;
            form.classList.remove('hidden');

            (/** @type {HTMLSelectElement} */ (document.getElementById('new-rule-type'))).value = type;
            (/** @type {HTMLInputElement} */ (document.getElementById('new-rule-value'))).value = value || '';
            (/** @type {HTMLSelectElement} */ (document.getElementById('new-rule-policy'))).value = policy;
            if (/** @type {any} */ (window).__ruleTypeDropdown) /** @type {any} */ (window).__ruleTypeDropdown.setValue(type);
            if (/** @type {any} */ (window).__rulePolicyDropdown) /** @type {any} */ (window).__rulePolicyDropdown.setValue(policy);

            currentConfigRules.splice(index, 1);
            noteRuleEdit();

            (/** @type {HTMLElement} */ (document.getElementById('rules-list'))).scrollTop = 0;
            (/** @type {HTMLInputElement} */ (document.getElementById('new-rule-value'))).focus();
        });

        (/** @type {HTMLElement} */ (item.querySelector('.btn-move-top-rule')))?.addEventListener('click', (e) => {
            e.stopPropagation();
            if (index > 0) {
                const movedRule = currentConfigRules.splice(index, 1)[0];
                currentConfigRules.unshift(movedRule);
                noteRuleEdit();
                void renderRulesList((/** @type {HTMLInputElement} */ (document.getElementById('rules-search-input')))?.value || '');
                updateSaveRulesBtnVisibility();
            }
        });

        (/** @type {HTMLElement} */ (item.querySelector('.btn-move-bottom-rule')))?.addEventListener('click', (e) => {
            e.stopPropagation();
            if (index < currentConfigRules.length - 1) {
                const movedRule = currentConfigRules.splice(index, 1)[0];
                currentConfigRules.push(movedRule);
                noteRuleEdit();
                void renderRulesList((/** @type {HTMLInputElement} */ (document.getElementById('rules-search-input')))?.value || '');
                updateSaveRulesBtnVisibility();
            }
        });

        (/** @type {HTMLElement} */ (item.querySelector('.btn-delete-rule')))?.addEventListener('click', (e) => {
            e.stopPropagation();
            currentConfigRules.splice(index, 1);
            noteRuleEdit();
            void renderRulesList((/** @type {HTMLInputElement} */ (document.getElementById('rules-search-input')))?.value || '');
            updateSaveRulesBtnVisibility();
        });

        container.appendChild(item);
    }
}

async function importSRRules() {
    const input = /** @type {HTMLInputElement} */ (document.getElementById('import-sr-input'));
    const url = input?.value.trim();
    if (!url) return;

    const btn = /** @type {HTMLButtonElement} */ (document.getElementById('import-sr-btn'));
    if (!btn) return;
    const originalText = btn.textContent;
    btn.textContent = '...';
    btn.disabled = true;

    try {
        const newRules = await fetchAndConvertSRRules(url);
        currentConfigRules = [...newRules, ...currentConfigRules];
        noteRuleEdit();
        void renderRulesList();
        updateSaveRulesBtnVisibility();
        showNotification(/** @type {any} */ (translations)[currentLang].notifSRImportSuccess, 'success');
        input.value = '';
    } catch {
        showNotification(/** @type {any} */ (translations)[currentLang].notifSRImportFailed, 'error');
    } finally {
        btn.textContent = originalText;
        btn.disabled = false;
    }
}

/**
 * Whether the core rejects the config it runs once it carries `rules`. That
 * is the run config: the profile with its overrides applied (groups an
 * override adds included), whose rules the save replaces before the core
 * reloads it. Only when it accepts that config as it is: a config the check
 * cannot pass anyway (a provider path it cannot reach from the check, say)
 * tells nothing about the rules, and the check being unavailable or the
 * config unreadable skips it.
 * @param {unknown} config the run config as read_config returns it
 * @param {any[]} rules
 * @returns {Promise<boolean>}
 */
async function rulesRejected(config, rules) {
    if (!config || typeof config !== 'object' || Array.isArray(config)) {
        rulesLogger.warn('Rules validation skipped: the running config could not be read');
        return false;
    }
    try {
        if (await validateConfig(jsyaml.dump({ ...config, rules }))) return false;
        if (!await validateConfig(jsyaml.dump(config))) {
            rulesLogger.warn('Rules validation inconclusive: the running config fails the check without them');
            return false;
        }
        return true;
    } catch (validationErr) {
        rulesLogger.warn('Rules validation skipped:', validationErr);
        return false;
    }
}

/**
 * The backend's error when the running profile changed before the save
 * (config_manager.rs PROFILE_CHANGED_MEANWHILE); nothing was saved.
 */
export const PROFILE_CHANGED_MEANWHILE = 'the running profile changed before the save; nothing was saved';

function notifyProfileChanged() {
    showNotification(/** @type {any} */ (translations)[currentLang].notifRulesProfileChanged
        || 'The active profile changed while the rules were checked, so they were not saved.', 'warning');
}

function notifyNoProfile() {
    showNotification(/** @type {any} */ (translations)[currentLang].notifRulesNoProfile
        || 'No profile is running (the core runs its minimal config), so the rules were not saved.', 'warning');
}

/**
 * Whether the rules on the page cannot be saved while `running` runs:
 * which profile runs is unknown, none does (the minimal config), or the
 * rules belong to another profile or to none known (switched away since
 * they were read, or read when the running profile was unknown): saving
 * them would replace the running profile's rules, so they are read again.
 * @param {string|null} running the running profile, read uncached
 * @param {string|null} owner the profile the rules were read from, taken
 *   with them when the save began
 * @returns {Promise<boolean>}
 */
async function rulesSaveRefused(running, owner) {
    if (running === null) {
        notifyProfileUnknown();
        return true;
    }
    if (running === '') {
        notifyNoProfile();
        // The rules on the page belong to no running profile now: they are
        // read again, so Save no longer offers them.
        if (owner !== '') await loadRules();
        return true;
    }
    if (owner === running) return false;
    if (owner === null) notifyProfileUnknown();
    else notifyProfileChanged();
    await loadRules();
    return true;
}

function notifyProfileUnknown() {
    showNotification(/** @type {any} */ (translations)[currentLang].notifRulesProfileUnknown
        || 'The active profile could not be read, so the rules were not saved. Try saving again.', 'warning');
}

async function saveRules() {
    const btn = /** @type {HTMLButtonElement} */ (document.getElementById('save-rules-btn'));
    if (!btn) return;
    const originalContent = btn.innerHTML;
    // eslint-disable-next-line no-unsanitized/property -- static SVG constant
    btn.innerHTML = SVG_ICONS.loadingSmall2; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
    btn.disabled = true;

    try {
        // The list this save sends and the profile it was read from, taken
        // together before any await: a reload for another profile meanwhile
        // replaces both, and its rules must not go out under this check.
        // Edits made while the save is in flight are not in it, so they stay
        // unsaved (Save stays visible) when it ends.
        const savingRules = [...currentConfigRules];
        const editsAtSave = rulesEdits;
        const ownerAtSave = rulesProfile;
        const fileRulesAtSave = JSON.stringify(originalConfigRules);
        const retryAtSave = unsavedLiveRules?.profile === ownerAtSave ? unsavedLiveRules : null;
        if (retryAtSave?.conflicted) {
            await loadRules();
            return;
        }
        activeRulesSave = { profile: ownerAtSave, core: coreReplacements(), fileRules: retryAtSave?.fileRules ?? fileRulesAtSave,
            submittedRules: JSON.stringify(savingRules), edits: editsAtSave, dispatched: false };
        const commitsAtSave = rulesReadCommits;
        // The profile these rules are checked against; a switch while the
        // check runs would otherwise save them into a profile never checked.
        // Unreadable: which profile they would land in cannot be told.
        const profileBefore = await readRunningProfile();
        if (await rulesSaveRefused(profileBefore, ownerAtSave)) return;
        // The config the core runs now: the save replaces its rules and the
        // core reloads it. Unreadable: the check is skipped, the backend
        // still saves and reports what it could not save.
        /** @type {unknown} */
        const runningConfig = await invoke(COMMANDS.READ_CONFIG).catch((readErr) => {
            rulesLogger.warn('Reading the running config for the rules check failed:', readErr);
            return null;
        });

        if (typeof jsyaml === 'undefined') {
            const t = /** @type {any} */ (translations)[currentLang];
            showNotification(t.jsYamlSaveError || 'js-yaml is not loaded. Cannot save/load rules.', 'error');
            return;
        }
        // The profile as the next start checks it: without the overrides,
        // which apply only after that check. An unreadable baseline cannot be
        // replaced safely by this whole-list save.
        let profileReadFailed = false;
        /** @type {unknown} */
        const profileConfig = await invoke(COMMANDS.READ_CONFIG_FILE, { configPath: profileBefore })
            .then((content) => {
                try { return jsyaml.load(String(content)); }
                catch (error) {
                    rulesLogger.warn('Browser profile parsing failed; native validation will decide:', error);
                    return null;
                }
            })
            .catch((readErr) => {
                profileReadFailed = true;
                rulesLogger.warn('Reading the profile for the rules check failed:', readErr);
                return null;
            });

        if (profileReadFailed) {
            const text = /** @type {any} */ (translations)[currentLang];
            showNotification(text.rulesProfileUnreadableRetry || 'Could not read the profile. Your pending rules are retained; try saving again.', 'warning');
            return;
        }
        const expectedFileRules = retryAtSave?.fileRules ?? fileRulesAtSave;
        const reportRulesConflict = async () => {
            if (ownerAtSave) {
                const recovered = activeRulesSave?.recoveredDraft;
                const edited = profileDraftEdits.get(ownerAtSave);
                const newerDraft = edited && edited.edits > editsAtSave
                    && (!recovered || edited.edits > recovered.edits) ? edited.rules : recovered?.rules ?? savingRules;
                conflictDrafts.set(ownerAtSave, [...newerDraft]);
            }
            activeRulesSave = null;
            unsavedLiveRules = { profile: /** @type {string} */ (profileBefore), rules: savingRules,
                fileRules: expectedFileRules, core: coreReplacements(), conflicted: true };
            showNotification(/** @type {any} */ (translations)[currentLang].rulesChangedBeforeRetry
                || 'The profile rules changed. Review the current rules before saving again.', 'warning');
            await loadRules();
            renderConflictDraft();
        };
        if (profileConfig && expectedFileRules !== JSON.stringify(mergedValue(profileConfig, 'rules') || [])) {
            // Another editor changed the profile since this pending snapshot.
            // Do not retry the old whole-list write over that newer version.
            await reportRulesConflict();
            return;
        }

        // Validate before applying: the whole running config with the new
        // rules, since rules name its groups and providers (rules alone
        // would fail on every policy that is a group); and the profile with
        // them, since a rule that names a group only an override adds passes
        // the first and fails the check the next start of the profile runs.
        if (await rulesRejected(runningConfig, savingRules) || await rulesRejected(profileConfig, savingRules)) {
            // Not saved: the next start of the profile would fail its check.
            showNotification(/** @type {any} */ (translations)[currentLang].notifRulesInvalid
                || 'The core rejected the profile with these rules, so they were not saved.', 'error');
            return;
        }
        const profileNow = await readRunningProfile();
        if (profileNow === null) {
            notifyProfileUnknown();
            return;
        }
        if (profileNow !== profileBefore) {
            notifyProfileChanged();
            return;
        }

        // The core the save goes to, taken as it is sent (a restart during
        // the checks above loads the file and is the core that gets it):
        // rules it runs live only while it runs.
        const coreAtSave = coreReplacements();
        /** @type {any} */
        let result;
        activeRulesSave = { profile: ownerAtSave, core: coreAtSave, fileRules: expectedFileRules, submittedRules: JSON.stringify(savingRules),
            edits: editsAtSave, dispatched: true, recoveredDraft: activeRulesSave?.recoveredDraft };
        try {
            // The backend refuses the save, under the start lock, once
            // another profile runs: a switch can still land after the read
            // above. An empty name (the minimal config runs) is refused once
            // a profile runs, too.
            result = await invoke(COMMANDS.UPDATE_CONFIG, {
                patch: { rules: savingRules },
                expectProfile: profileBefore,
                expectRules: JSON.parse(expectedFileRules),
            });
        } catch (saveErr) {
            // Not a parse failure: the backend could not save them (the core
            // is still starting, say). Show its reason; the rules stay unsaved.
            rulesLogger.error('Save failed', saveErr);
            if (String(saveErr).includes(PROFILE_CHANGED_MEANWHILE)) {
                notifyProfileChanged();
                return;
            }
            if (String(saveErr).includes('PROFILE_RULES_CHANGED')) {
                await reportRulesConflict();
                return;
            }
            showNotification(toError(saveErr).message || /** @type {any} */ (translations)[currentLang].notifRulesParseFailed, 'error');
            return;
        }
        recordConfigUpdate(result);
        const outcome = configUpdateOutcome(/** @type {any} */ (result));
        const needsRetry = outcome === 'partial' || outcome === 'unconfirmed';
        if (outcome !== 'failed') rulesSaves += 1;
        // Kept across page reads too: the core runs these rules, the
        // profile file still has the older ones. Recorded before any await,
        // so a read of the page while connections close shows them.
        const profileSaved = result?.profile_saved === true || result?.files_saved === true;
        if (profileSaved && activeRulesSave) activeRulesSave.fileRules = JSON.stringify(savingRules);
        if (needsRetry && ownerAtSave) {
            // If this read failed, retain the last file baseline shown on the
            // page. A later read must still match it before Retry can overwrite.
            const fileRules = profileSaved ? JSON.stringify(savingRules)
                : expectedFileRules;
            unsavedLiveRules = { profile: ownerAtSave, rules: savingRules, fileRules, core: coreAtSave };
        } else if (outcome !== 'failed' && unsavedLiveRules?.profile === ownerAtSave) {
            unsavedLiveRules = null;
        }
        // A read of the same profile that finished while the save ran may
        // have found the file's older rules, or the ones an earlier partial
        // save left live. Unless the page was edited since that read, it
        // shows what was saved: as saved, or as unsaved after a partial save
        // (the core runs them, the profile file does not).
        // A read that already shows the saved rules (a retry of a partial
        // save, read back as the live rules) still takes this save's
        // baseline: saved, or still unsaved.
        // Edited since, the edits stay on the page, but the baseline is still
        // this save's: after a partial one the core runs rules the file does
        // not hold, whatever the page shows now.
        let newerFileObserved = false;
        let originalReadConfirmed = false;
        if (outcome !== 'failed' && (profileSaved || !needsRetry) && commitsAtSave !== rulesReadCommits
            && ownerAtSave && rulesProfile === ownerAtSave && coreReplacements() === coreAtSave
            && latestFileRead?.profile === ownerAtSave && latestFileRead.core === coreAtSave
            && latestFileRead.rules === expectedFileRules && expectedFileRules !== JSON.stringify(savingRules)) {
            // A concurrent read of A may precede our write B, or be a later
            // external return to A. Confirm after acknowledgement before
            // treating either ordering as saved.
            const readsBeforeConfirmation = rulesReadCommits;
            try {
                const content = await invoke(COMMANDS.READ_CONFIG_FILE, { configPath: ownerAtSave });
                const file = jsyaml.load(String(content));
                const rules = mergedValue(file, 'rules') || [];
                if (!Array.isArray(rules)) throw new Error('The profile rules are not a list');
                if (rulesReadCommits === readsBeforeConfirmation && rulesProfile === ownerAtSave && coreReplacements() === coreAtSave) {
                    latestFileRead = { profile: ownerAtSave, core: coreAtSave, rules: JSON.stringify(rules) };
                }
                originalReadConfirmed = true;
            } catch (error) {
                const newerRead = rulesReadCommits !== readsBeforeConfirmation
                    && latestFileRead?.profile === ownerAtSave && latestFileRead.core === coreAtSave;
                newerFileObserved = !newerRead;
                originalReadConfirmed = newerRead;
                rulesLogger.warn('Could not confirm the profile after saving rules:', error);
            }
        }
        if (outcome !== 'failed' && commitsAtSave !== rulesReadCommits && ownerAtSave
            && rulesProfile === ownerAtSave && coreReplacements() === coreAtSave) {
            // A distinct committed file version must not be covered by this
            // acknowledgement, including when the earlier write succeeded.
            const readNewerFile = newerFileObserved || (latestFileRead?.profile === ownerAtSave && latestFileRead.core === coreAtSave
                && (originalReadConfirmed || latestFileRead.rules !== expectedFileRules) && latestFileRead.rules !== JSON.stringify(savingRules));
            newerFileObserved = readNewerFile;
            if (readNewerFile && unsavedLiveRules?.profile === ownerAtSave) unsavedLiveRules.conflicted = true;
            if (!readNewerFile) rulesCore = coreAtSave;
            if (!readNewerFile && rulesEdits === editsAtSave) {
                currentConfigRules = [...savingRules];
                loadedRules = [...savingRules];
                void renderRulesList();
            }
            if (needsRetry) {
                // A newer file remains the baseline, but the incomplete
                // runtime save still needs a recovery read before another save.
                profileBehindCore = true;
            } else if (!readNewerFile) {
                originalConfigRules = [...savingRules];
                profileBehindCore = false;
            }
            updateSaveRulesBtnVisibility();
        }

        // Adopt the acknowledged file baseline before any connection cleanup
        // awaits. A read during cleanup can then preserve edits without keeping
        // the pre-save baseline, and a failed read cannot undo this save.
        if (outcome !== 'failed' && !newerFileObserved && rulesProfile === ownerAtSave && coreReplacements() === coreAtSave
            && !(unsavedLiveRules?.profile === ownerAtSave && unsavedLiveRules.conflicted)) {
            if (profileSaved || !needsRetry) originalConfigRules = [...savingRules];
            rulesCore = coreAtSave;
            profileBehindCore = needsRetry;
            updateSaveRulesBtnVisibility();
        }

        if (coreReplacements() === coreAtSave && configUpdateIsCurrent(result) && (result?.hot_reload_success || result?.reload_unconfirmed)) {
            // A full reload replaces runtime DNS. Use the same restoration
            // signal as settings, including the recovery gate for uncertainty.
            Bus.emit(Events.CONFIG_UPDATED, {
                reloaded: result.hot_reload_success === true,
                restoreRuntime: result.reload_unconfirmed === true,
            });
        }

        // Connections that keep the old routing are closed once the core
        // runs the new rules; while it does not (a restart is still needed),
        // closing them would only cut traffic. A failed close is a leftover,
        // not a failed save.
        // A core that replaced the one saved to runs its own connections.
        if ((/** @type {any} */ (result))?.hot_reload_success && coreReplacements() === coreAtSave && configUpdateIsCurrent(result)) {
            await closeAllConnections().catch((closeErr) => rulesLogger.warn('Failed to close connections after saving rules', closeErr));
        }

        if (outcome === 'applied') {
            showNotification(/** @type {any} */ (translations)[currentLang].notifRulesSaved, 'success');
        } else if (outcome === 'failed') {
            // Neither the core nor the active profile took the rules.
            showNotification((/** @type {any} */ (result))?.message || /** @type {any} */ (translations)[currentLang].notifRulesParseFailed, 'error');
        } else if (needsRetry) {
            // The profile did not take the rules; the core may need recovery too.
            showNotification((/** @type {any} */ (result))?.message || /** @type {any} */ (translations)[currentLang].notifRulesSaved, 'warning');
        } else {
            showNotification((/** @type {any} */ (result))?.message || /** @type {any} */ (translations)[currentLang].notifRulesSaved, 'info');
        }
    } catch (err) {
        showNotification(/** @type {any} */ (translations)[currentLang].notifRulesParseFailed, 'error');
        rulesLogger.error('Save failed', err);
    } finally {
        activeRulesSave = null;
        // eslint-disable-next-line no-unsanitized/property -- restoring saved innerHTML (same DOM element)
        btn.innerHTML = originalContent; // nosemgrep: js-innerhtml-assignment — verified safe, see eslint-disable above
        btn.disabled = false;
    }
}

function updateSaveRulesBtnVisibility() {
    const saveBtn = document.getElementById('save-rules-btn');
    if (!saveBtn) return;

    const isModified = profileBehindCore
        || JSON.stringify(currentConfigRules) !== JSON.stringify(originalConfigRules);

    if (isModified) {
        saveBtn.classList.remove('hidden');
    } else {
        saveBtn.classList.add('hidden');
    }
}
