// @ts-check
/**
 * 核心生命周期管理模块
 *
 * 负责订阅切换、重启后恢复等高层 orchestration 逻辑。
 * 此模块可以导入 api.js 和 UI 模块，避免 api.js 出现分层违规。
 */

import { abortLatencyTests, invoke, proxySwitchMark, proxySwitchedSince, coreReplacements, settleProxySwitches } from '../api.js';
import { activateWithProgress } from './kernel/activation.js';
import { restartCore } from '../kernel-client.js';
import { COMMANDS } from '@zephyr/shared';
import { appStore } from './state.js';
import { invalidateSettingsCache, invalidateProxiesCache, invalidateConfigCache } from './cache.js';
import { invalidateRunConfigCache } from './run-config-cache.js';
import { apiLogger } from '../utils/logger.js';
import { showNotification } from './notifications.js';
import { t } from '../i18n.js';

import { activeProfile, noteActiveProfile } from './active-profile.js';
import { knownSelection, hasKnownSelections, knownSelectionRevision, knownSelectionChangedSince } from './known-selection.js';

let recoverySequence = 0;
/** @type {{ sequence: number, instance: number, core: number, rules: number }|null} */
let pendingDnsAutoTestRecovery = null;

/** A later confirmed DNS write may finish a previously failed restoration. */
export async function retryPendingAutoTestAfterDnsRecovery() {
  const pending = pendingDnsAutoTestRecovery;
  if (!pending) return;
  const [{ currentRulesVersion }, { startSmartAutoTest }] = await Promise.all([
    import('./events.js'), import('./proxies.js'),
  ]);
  const current = () => pendingDnsAutoTestRecovery === pending && recoverySequence === pending.sequence
    && coreReplacements() === pending.core && currentRulesVersion().revision === pending.rules;
  if (!current()) {
    if (pendingDnsAutoTestRecovery === pending) pendingDnsAutoTestRecovery = null;
    return;
  }
  const before = await invoke(COMMANDS.SPEED_TEST_READY_GENERATION).catch(() => null);
  if (!Number.isSafeInteger(before) || !current()) return;
  const [ready, instance] = await Promise.all([
    invoke(COMMANDS.RUNTIME_DNS_READY).catch(() => false),
    invoke(COMMANDS.GET_CORE_INSTANCE_REVISION).catch(() => null),
  ]);
  const after = await invoke(COMMANDS.SPEED_TEST_READY_GENERATION).catch(() => null);
  if (!current() || before !== after || ready !== true || instance !== pending.instance) return;
  pendingDnsAutoTestRecovery = null;
  startSmartAutoTest({ confirmedRuntime: true });
}

/**
 * Save the active profile. Resolves to the error instead of throwing it.
 * @param {string} configName
 * @returns {Promise<unknown>} null when saved
 */
export async function persistActiveConfig(configName) {
  try {
    await invoke(COMMANDS.UPDATE_LAST_CONFIG, { configName });
    noteActiveProfile(configName, true);
    return null;
  } catch (err) {
    noteActiveProfile(configName, false);
    return err;
  }
}

/**
 * The core's current selection, read with a short timeout: null when the
 * core is too busy to answer (a latency test still queued) or the read fails.
 * @param {string|null} groupName the group open in the UI
 * @returns {Promise<any>} the `fetchProxyGroups` result, or null
 */
async function readSelectionWithin(groupName) {
  const { fetchProxyGroups } = await import('./proxy-groups.js');
  // 使用短超时 —— 如果 mihomo 繁忙（如延迟测试仍在队列中），
  // 回退到已知的最近一次选择而不是阻塞数秒
  let timer;
  // Pass preferredGroupName so the resolver targets the user's chosen group
  // instead of the effective group.  Without this, `current` may come from
  // a different group (e.g., "兜底分流") whose `now` is a group name (e.g.,
  // "手动切换"), which would be incorrectly saved as the proxy node.
  // A failed read falls back to the known choice the same way as a slow one.
  const fetchPromise = fetchProxyGroups({ preferredGroupName: groupName ?? undefined })
    .catch((/** @type {unknown} */ e) => {
      apiLogger.warn('[switchToConfig] Reading the current selection failed:', e);
      return null;
    });
  const timeoutPromise = new Promise(resolve => { timer = setTimeout(() => resolve(null), 500); });
  const result = await Promise.race([fetchPromise, timeoutPromise]);
  clearTimeout(timer);
  return result;
}

/**
 * The selection to save for `activeConfig`: the live one when the core
 * answered, otherwise the choice known for that profile and the open group.
 * No group open in the UI (reset after its group vanished): which group the
 * known choice belongs to cannot be checked, so there is none.
 * @param {any} live the core's answer, or null
 * @param {string|null} groupName
 * @param {string} activeConfig
 * @returns {{ node: string, group: string|null } | null}
 */
function selectionToSave(live, groupName, activeConfig) {
  if (live) {
    // fetch 成功，使用实时数据。Use the resolver's uiGroupName (it may
    // normalize or fall back from the raw appStore value).
    return { node: live.current, group: live.uiGroupName || live.mainGroup || groupName || null };
  }
  // fetch 超时：只用属于当前配置、当前分组的已知选择。
  const known = groupName ? knownSelection(activeConfig, groupName) : null;
  return known ? { node: known.node, group: known.group } : null;
}

/** How long a profile switch waits for running node switches to be answered. */
const SWITCH_SETTLE_MS = 3000;

/**
 * 切换前保存当前配置的代理选择（失败只记日志）
 *
 * Reads the live choice from the core with a short timeout. When the core is
 * too busy to answer (a latency test still queued) or the read fails, it saves
 * the last choice known for the running profile and group instead.
 */
async function saveCurrentSelection() {
  try {
    // A switch the core takes while the live node is read makes that read
    // stale. Its own save would not stand in for this one: the restart that
    // follows replaces the core, and a save checked against the latest
    // switch then skips it. So the node is read again once it is answered.
    for (let attempt = 0; attempt < SELECTION_READ_ATTEMPTS; attempt++) {
      if (await saveSelectionOnce() !== 'retry') return;
    }
    apiLogger.warn('[switchToConfig] Node switches kept landing; the proxy selection was not saved');
  } catch (e) {
    apiLogger.warn('[switchToConfig] Failed to save proxy selection:', e);
  }
}

/** How many times the live node is read while switches keep landing. */
const SELECTION_READ_ATTEMPTS = 3;

/**
 * One read and save of the selection for saveCurrentSelection.
 * @returns {Promise<'done' | 'retry'>} retry: a switch the core took meanwhile
 *   made the read stale, nothing was saved
 */
async function saveSelectionOnce() {
  // A node switch still running lands first: the node the core runs
  // after it is the one saved. Skipping instead would lose it, as the
  // restart that follows drops the ones still queued unsent.
  const markBeforeSettle = proxySwitchMark();
  await settleProxySwitches(SWITCH_SETTLE_MS);
  // A choice recorded from here on is newer than the live node read below.
  const revisionBefore = knownSelectionRevision();
  // So is a node switch sent from here on, or one still waiting for the
  // core: its choice is recorded only once the core answers.
  const switchMark = proxySwitchMark();
  // A core replaced from here on (a restart after resume loading another
  // profile) runs another profile than the one the live node was read from.
  const coreBefore = coreReplacements();
  const groupName = appStore.get('uiGroupName');
  const currentProxyGroups = await readSelectionWithin(groupName);

  // The core answered but its group has no selection: there is nothing to
  // save, and a known choice would not be what the core runs now. Unless a
  // switch landed while it was read: the answer may predate it.
  if (currentProxyGroups && !currentProxyGroups.current) {
    return proxySwitchedSince(switchMark, 0, { landedOnly: true }) ? 'retry' : 'done';
  }
  const live = currentProxyGroups?.current ? currentProxyGroups : null;
  // Not read (timed out) right after a switch landed: its own save may not
  // have run yet, so the known choice is stale. Read again.
  if (!live && proxySwitchedSince(markBeforeSettle, 0, { landedOnly: true })) return 'retry';
  // Nothing live and nothing known: nothing to save.
  if (!live && !hasKnownSelections()) return 'done';

  const liveSettings = await invoke(COMMANDS.GET_SETTINGS);
  const activeConfig = activeProfile(liveSettings, 'config.yaml');
  // The minimal config runs: no profile to save the choice under.
  if (!activeConfig) return 'done';

  const { saveProxySelection } = await import('./proxy-memory.js');
  // A switch sent meanwhile and taken may not show in the live read, and
  // the known choice may be the one it replaces: read again once it is
  // answered. One the core refused changed nothing: the node it still
  // runs is saved here.
  if (proxySwitchedSince(switchMark, 0, { landedOnly: true })) return 'retry';
  // A node picked while the settings were read is newer than the live
  // read: it is already saved, and the older node must not replace it.
  if (live && knownSelectionChangedSince(revisionBefore, activeConfig)) return 'done';
  // A replaced core runs its own selection, which neither the live read
  // nor the known choice describes.
  if (coreReplacements() !== coreBefore) return 'done';
  // Taken right before the save (no await in between): the known choice
  // is then the newest one recorded.
  const selection = selectionToSave(live, groupName, activeConfig);
  if (!selection) return 'done';
  await saveProxySelection(activeConfig, selection);
  return 'done';
}

/**
 * 切换到指定配置（订阅）
 * @param {string} configName - 目标配置文件名
 * @param {string[]} [customArgs=[]] - 自定义核心参数
 */
export async function switchToConfig(configName, customArgs = []) {
  // Only cancel our own probes. Selection reads have a timeout and the
  // current profile must keep serving traffic until native admission.
  abortLatencyTests();

  // An extension owns a sealed selection snapshot. Reading it through
  // the ordinary controller could overwrite the authorization for undo.
  const level = appStore.get('kernelInfo')?.evidence?.level;
  if (level !== 'managed_ready' && level !== 'routed_ready') await saveCurrentSelection();

  // The managed handoff already commits the profile, choices and delivery.
  // Reapplying ordinary controller recovery would write to another dialect.
  const info = appStore.get('kernelInfo');
  if (info?.activationTargets?.length && !customArgs.length) {
    const result = await activateWithProgress(configName);
    if (result) {
      const { session, fallbackOccurred } = result;
      const actualConfig = session.activeConfig;
      if (!fallbackOccurred) {
        noteActiveProfile(configName, true);
        appStore.set('noSubscription', false);
      }
      invalidateSettingsCache();
      return { managed: !fallbackOccurred, run: session.info.run, active_config: actualConfig, actualConfig, fallbackOccurred };
    }
  }

  // 重启核心
  const coreResult = await restartCore(configName, customArgs);

  // 检测是否发生回退：实际加载的配置与请求的不一致
  const actualConfig = coreResult.active_config;
  const fallbackOccurred = actualConfig && actualConfig !== configName;
  const noConfigLoaded = actualConfig === null;
  appStore.set('noSubscription', noConfigLoaded);

  if (fallbackOccurred || noConfigLoaded) {
    if (noConfigLoaded) {
      // 没有有效配置，使用了最小配置
      showNotification(
        t('configFallbackMinimal', { requested: configName }),
        'warning'
      );
    } else {
      // 回退到其他配置
      showNotification(
        t('configFallback', { requested: configName, actual: actualConfig || '' }),
        'warning'
      );
    }
    apiLogger.warn(`[switchToConfig] Config fallback: requested=${configName}, actual=${actualConfig}`);
  }

  // 持久化实际活动配置（原子更新，避免 RMW 竞态）
  // 如果发生了回退，使用实际加载的配置名
  const configToPersist = actualConfig || configName;
  // The core already runs this profile: a failed save must not skip the
  // recovery below (overrides, proxy selection), which nothing else would run.
  // Nor is it a failed switch for the caller, whose tray check mark and
  // picker must follow the profile now running: it is reported as a warning
  // that the next launch may start with the previous one.
  const persistError = await persistActiveConfig(configToPersist);
  invalidateSettingsCache();

  // Post-restart recovery: rebuild prism, reapply overrides, restore proxy, refresh UI.
  // The minimal config has no saved selection: the requested profile's would
  // land on its groups ('' restores none, as for every other restart).
  const recovery = await postRestartRecovery(noConfigLoaded ? '' : configToPersist);
  if (persistError) {
    apiLogger.warn('[switchToConfig] Saving the active config failed:', persistError);
    showNotification(t('configPersistFailed', { name: configToPersist }), 'warning');
  }
  // The switch itself worked, so callers still report it; say what did not come back.
  if (recovery?.failed) {
    showNotification(t('restartRecoveryWarn') || 'The core restarted, but some proxy choices, patches or overrides couldn’t be restored.', 'warning');
  }

  return {
    ...coreResult,
    /** @type {boolean} Whether a fallback occurred (requested config was invalid) */
    fallbackOccurred: !!(fallbackOccurred || noConfigLoaded),
    /** @type {string|null} The actual config that was loaded */
    actualConfig: actualConfig,
  };
}

/**
 * Recovery step 1. Each step logs its own failure and returns how many
 * failures to count; none throws.
 * @returns {Promise<{ failed: number, confirmed: boolean, uncertain: boolean, rejected: boolean }>}
 */
async function rebuildPrismStep() {
  try {
    const { rebuild } = await import('./prism.js');
    const result = await rebuild(undefined, { withOverrides: true });
    // Rules may depend on groups created by scripts. Validate and reload the
    // complete candidate once, then restore the selection only if accepted.
    const confirmed = (result?.status?.hot_reload_success ?? result?.hot_reload_success) === true;
    if (!confirmed) {
      apiLogger.warn('[postRestartRecovery] combined rebuild was not confirmed');
    }
    const uncertain = result?.hot_reload_uncertain === true;
    // Explicit refusal leaves the restarted base running. Its live groups
    // can still accept the saved selection; a stopped or unknown result cannot.
    const rejected = result?.hot_reload_success === false && result?.hot_reload_uncertain === false
      && typeof result?.hot_reload_error === 'string';
    return { failed: confirmed ? 0 : 1, confirmed, uncertain, rejected };
  } catch (e) {
    apiLogger.warn('[postRestartRecovery] prism.rebuild failed:', e);
    return { failed: 1, confirmed: false, uncertain: false, rejected: /^(?:Error: )?BASE_RUNTIME_CONFIRMED:/.test(String(e)) };
  }
}

/**
 * Recovery step 2. The core is waited for once: one that is not ready
 * counts as one failure, and the selection restore (which needs it) is
 * skipped rather than waiting all over again.
 * @param {string} configName
 * @returns {Promise<number>}
 */
async function restoreSelectionStep(configName) {
  try {
    const { restoreProxySelectionResult, waitForMihomoReady } = await import('./proxy-memory.js');
    if (!(await waitForMihomoReady())) {
      apiLogger.warn('[postRestartRecovery] the core did not become ready');
      return 1;
    }
    // It reports its own errors instead of throwing.
    return await restoreProxySelectionResult(configName) === 'failed' ? 1 : 0;
  } catch (e) {
    apiLogger.warn('[postRestartRecovery] restoreProxySelection failed:', e);
    return 1;
  }
}

/**
 * Run a core restart started outside the network lock (custom arguments,
 * backup import, the Proxies page restart) under that lock, so a
 * lightweight-mode close only hides the page meanwhile. When another
 * operation (a core update, a subscription switch) holds the lock this
 * refuses instead of restarting over it: that holder could also release the
 * lock, and with it the page, while this work still runs.
 * @template T
 * @param {() => Promise<T>} fn
 * @returns {Promise<T>}
 */
export async function withPageBusy(fn) {
  if (appStore.get('isNetworkUpdating')) {
    throw new Error(t('updNetworkBusy') || 'Another network change is in progress. Try again when it finishes.');
  }
  appStore.set('isNetworkUpdating', true);
  try {
    return await fn();
  } finally {
    appStore.set('isNetworkUpdating', false);
  }
}

/**
 * The profile a restart actually loaded, for postRestartRecovery: it may
 * have fallen back from the requested one ('' for the minimal config).
 * @param {any} coreResult what restartCore returned
 * @param {string} requested
 * @returns {string}
 */
export function restartedProfile(coreResult, requested) {
  if (coreResult && 'active_config' in coreResult) return coreResult.active_config ?? '';
  return requested;
}

/**
 * Post-restart recovery: rebuild prism patches with all override scripts,
 * restore the last proxy selection, and refresh the proxy UI.
 *
 * Must be called after every `restartCore()` invocation — `restartCore`
 * rewrites `run_config.yaml` from the raw profile, so all previously-applied
 * overrides (JS proxy-groups, Prism YAML patches, etc.) are lost.
 *
 * An unknown or thrown rebuild skips selection restoration; frontend refresh still runs.
 *
 * @param {string} configName - The active profile name (used for restoreProxySelection).
 * @returns {Promise<{ failed: number }>} How many recovery steps did not complete.
 */
export async function postRestartRecovery(configName) {
  const sequence = ++recoverySequence;
  pendingDnsAutoTestRecovery = null;
  const coreAtRecovery = coreReplacements();
  const ownsRecovery = () => sequence === recoverySequence && coreReplacements() === coreAtRecovery;
  const recoveryInstance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION).catch(() => null);
  let failed = 0;
  if (!ownsRecovery()) return { failed };
  invalidateRunConfigCache();

  // 1. Rebuild profile-dependent rules and their enabled scripts together.
  const rebuilt = await rebuildPrismStep();
  failed += rebuilt.failed;
  if (!ownsRecovery()) return { failed };

  // 2. Restore last proxy selection for this profile
  //    Re-invalidate run_config cache — the concurrent CORE_RESTARTED
  //    → renderProxies() handler may have repopulated it with pre-override
  //    data (GH#603 race condition).
  invalidateRunConfigCache();
  if (rebuilt.confirmed || rebuilt.rejected) failed += await restoreSelectionStep(configName);
  if (!ownsRecovery()) return { failed };

  // 3. Refresh frontend proxy display (overrides may have modified proxy-groups)
  //    Cache invalidations happen AFTER overrides are applied and BEFORE rendering.
  //    The earlier invalidation at the top of this function may have been
  //    repopulated by the CORE_RESTARTED → renderProxies() handler, which runs
  //    concurrently and can re-fill run_config/proxies caches with pre-override
  //    data (race condition — see GH#603).
  try {
    const { Bus, Events, currentRulesVersion } = await import('./events.js');
    const { startSmartAutoTest, stopSmartAutoTest, syncCoreConfig } = await import('./proxies.js');
    if (!ownsRecovery()) return { failed };
    // Re-invalidate all caches after overrides applied, before rendering.
    // This clears any stale data repopulated by the CORE_RESTARTED render cycle.
    // Rendering is handled by the CONFIG_UPDATED event below — no need for
    // an explicit renderProxies() call (which would cause a redundant double render).
    invalidateProxiesCache();
    invalidateConfigCache();
    invalidateRunConfigCache();
    try {
      await syncCoreConfig(undefined, { owningNetworkChange: true });
    } catch (e) {
      apiLogger.warn('[postRestartRecovery] syncing the core config failed:', e);
      failed += 1;
    }
    // The restart replaced the running config even if a combined candidate
    // was refused. An unanswered reload is unknown and must not start a DNS write.
    // Handlers hand back the work that restores the config (the DNS
    // rewrite); recovery, and the page hold around it, wait for it. Work
    // that resolves to false, or rejects, could not be restored.
    /** @type {Promise<unknown>[]} */
    const restoring = [];
    const instanceBeforeDispatch = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION).catch(() => null);
    if (!ownsRecovery() || !Number.isSafeInteger(recoveryInstance) || instanceBeforeDispatch !== recoveryInstance) return { failed };
    Bus.emit(Events.CONFIG_UPDATED, {
      reloaded: rebuilt.confirmed || rebuilt.rejected,
      ...(rebuilt.uncertain ? { restoreRuntime: true } : {}),
      deferAutoTest: true,
      waitFor: (/** @type {Promise<unknown>} */ p) => { restoring.push(p); },
    });
    const recoveryRules = currentRulesVersion().revision;
    let runtimeRestored = rebuilt.confirmed || rebuilt.rejected;
    for (const r of await Promise.allSettled(restoring)) {
      if (r.status === 'rejected' || r.value === false) {
        apiLogger.warn('[postRestartRecovery] restoring the config after the reload failed', r.status === 'rejected' ? r.reason : '');
        failed += 1;
        runtimeRestored = false;
      }
    }
    const stillOwnsRecovery = () => sequence === recoverySequence
      && coreReplacements() === coreAtRecovery && currentRulesVersion().revision === recoveryRules;
    if (!stillOwnsRecovery() || !Number.isSafeInteger(recoveryInstance)) return { failed };
    const candidate = !runtimeRestored && (rebuilt.confirmed || rebuilt.rejected)
      ? { sequence, instance: Number(recoveryInstance), core: coreAtRecovery, rules: recoveryRules } : null;
    // A successful DNS retry can arrive during the final identity read.
    // Expose its proof now; the retry independently checks native readiness.
    if (candidate) pendingDnsAutoTestRecovery = candidate;
    const instance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION).catch(() => null);
    if (!stillOwnsRecovery() || instance !== recoveryInstance) {
      if (candidate && pendingDnsAutoTestRecovery === candidate
        && (!stillOwnsRecovery() || Number.isSafeInteger(instance))) pendingDnsAutoTestRecovery = null;
      return { failed };
    }
    if (candidate && pendingDnsAutoTestRecovery !== candidate) return { failed };
    if (runtimeRestored) startSmartAutoTest({ confirmedRuntime: true });
    else {
      stopSmartAutoTest();
      // DNS can recover while another restoration handler is still pending,
      // before this candidate existed. Recheck its complete proof now.
      if (candidate) await retryPendingAutoTestAfterDnsRecovery();
    }
  } catch (e) {
    apiLogger.warn('[postRestartRecovery] refresh proxies failed:', e);
    failed += 1;
  }
  return { failed };
}
