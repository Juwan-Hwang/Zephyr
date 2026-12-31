// @ts-check
// ═══════════════════════════════════════════════════════════════════════════════
//  main.js — Application Entry Point
// ═══════════════════════════════════════════════════════════════════════════════
//  Orchestrates initialization of all subsystems in the correct order.
//  All imports are from dedicated sub-modules — no legacy ui.js dependency.
// ═══════════════════════════════════════════════════════════════════════════════

// Polyfill: Element.replaceChildren() for older WebViews (pre-Safari 14 / macOS 10.15)
//
// Design note (ES5 compatibility):
//
// This polyfill deliberately uses `var`, index-based `for` loops, and
// `this.removeChild(this.firstChild)` instead of `let`/`const`, `for...of`, and
// `Node.remove()`.  The polyfill exists precisely because the target WebView
// lacks `replaceChildren()` — such old engines may also lack ES6 features
// (`Symbol.iterator` for `for...of`) and DOM4 (`Node.remove()`).
//
// SonarCloud may flag `var` and the `for` loop as style violations.  Do NOT
// "fix" them to `let`/`for...of` — that would break the polyfill on the very
// old WebViews it was created for.
if (typeof Element.prototype.replaceChildren !== 'function') {
    Element.prototype.replaceChildren = function (/* ...nodes */) {
        while (this.firstChild) this.removeChild(this.firstChild);
        for (var i = 0; i < arguments.length; i++) {
            var arg = arguments[i];
            if (arg == null) continue;
            if (typeof arg === 'string' || typeof arg === 'number' || typeof arg === 'boolean') {
                this.appendChild(document.createTextNode(String(arg)));
            } else {
                this.appendChild(arg);
            }
        }
    };
}

import {
  getCurrentWindow,
  invoke,
  listen,
  attachStartedCore,
  setLatencyTestUrl,
} from './api.js';
import { connectTraffic, ownsResume, resumedSession, refreshKernelSession, reconcileKernelSession, releaseDisconnectRequirement, acceptOrdinaryStart } from './kernel-client.js';
import {
  t,
  translations,
  applyTranslations,
} from './i18n.js';
import { initChart, updateTrafficData, cleanupChart } from './modules/traffic-chart.js';
import { initConnectionsPage, destroyConnectionsPage } from './modules/connections.js';
import { initBackendEventListeners, cleanupBackendEventListeners } from './modules/backend-events.js';
import { startSubscriptionEventListener, cleanupSubscriptionEventListener, subscriptionCoreReady } from './modules/subscription-events.js';
import {
  waitForStartupRebuild,
  shouldSkipStartupRebuild,
  shouldSkipStartupAutoApply,
} from './modules/startup-rebuild.js';
import { apiLogger } from './utils/logger.js';
import { forwardToBackend } from './utils/frontend-log.js';
import { registerCleanup, runCleanup } from './utils/cleanup-registry.js';
import { COMMANDS } from '@zephyr/shared';
import * as prism from './ui/prism.js';

// --- UI module imports ---
import { showNotification } from './ui/notifications.js';
import { initSettings, initUwpExemption } from './ui/settings.js';
import { startNotices } from './ui/notices.js';
import { initTunServiceSetting } from './ui/settings/tun-service.js';
import { autoApplyIfNeeded } from './ui/network-optim.js';
import { initNavigation, switchPage, navigateTo } from './ui/navigation.js';
import { initNavTooltips } from './ui/nav-tooltip.js';
import { initSidebar } from './ui/sidebar.js';
import { initProxyControls, syncCoreConfig, refreshProxies, stopProviderPoll, stopProxiesLiveSync } from './ui/proxies.js';
import { initPlugins } from './ui/plugins.js';
import { initModeSelector } from './ui/modes.js';
import { initConsoleHome, activateConsole, deactivateConsole } from './ui/console-home.js';
import { initUnlockEntries } from './ui/unlock/entry.js';
import { initTunToggle, requestWindowsTunService } from './ui/tun.js';
import { initDnsRewriteToggle } from './ui/dns.js';
import { initHomeNodePicker, switchNodeFromHome } from './ui/home-node-picker.js';
import { initHomeStats } from './ui/home-stats.js';
import { initHomeProfile } from './ui/home-profile.js';
import { initHeaderFit } from './ui/header-fit.js';
import { initTablistKeys } from './ui/tablist-keys.js';
import { initSegTabs } from './ui/seg-tabs.js';
import {
  initTrayEventListeners,
  startUnifiedSync,
  stopUnifiedSync,
  cleanupTrayEventListeners,
  updateTrayStatus,
  updateTrayMenu,
} from './ui/tray.js';
import { initProxyToggle, refreshSysProxyStatus } from './ui/sysproxy.js';
import { initWindowControls } from './ui/window-controls.js';
import { initDeepLink } from './ui/deep-link.js';
import { sendOSNotification } from './ui/os-notification.js';
import { showCoreStartError, hideCoreStartError, PROTECTION_UNAVAILABLE, HOST_REQUIRED, startupDecision } from './ui/core-error.js';
import { initKernelExtensions } from './ui/kernel/extensions.js';
import { initNoSubscriptionState } from './ui/no-subscription.js';
import { initGlobalShortcut, registerDefaultShortcuts, initShortcutSettings } from './ui/global-shortcut.js';
import { bind } from './ui/bind.js';
import { appStore } from './ui/state.js';
import { Bus, Events } from './ui/events.js';
import { normalizeVersion, isRemoteNewer } from './utils/version-utils.js';
import { initInputModality } from './ui/input-modality.js';
import { initSmoothScroll } from './ui/smooth-scroll.js';
import { initEdgeFades } from './utils/edge-fade.js';
import { invalidateSettingsCache } from './ui/cache.js';
import { activeProfile, noteActiveProfile, noteRunningProfile } from './ui/active-profile.js';

// Tag <html> with the platform (same mechanism as the is-maximized class
// synced by ui/window-controls.js) so styles.css can scope macOS-only
// optical corrections — see the "macOS optical centring" block there.
if (navigator.platform.toLowerCase().includes('mac')) {
  document.documentElement.classList.add('is-mac');
}

/** @type {any} */
const _win = /** @type {any} */ (window);

/** @type {{ close: Function, reconnect: Function, isMaxRetriesReached: Function } | null} */
let _trafficWsHandle = null;
/** @type {Function | null} */
let _configParseErrorListener = null;

/** Maximum time to wait for backend-event listener registration before
 *  degrading to console-only logging (e.g. browser dev mode where Tauri IPC
 *  is unavailable).
 */
const BACKEND_LISTENER_TIMEOUT_MS = 3000;

/**
 * Promise that resolves when backend event listeners are registered.
 *
 * Started at **module load time** (before `error`/`unhandledrejection` handlers
 * are installed) so that early bootstrap failures can still be forwarded to
 * the backend. `initApp()` awaits this promise to ensure registration is
 * complete before the first `apiLogger.info()` call.
 *
 * A `BACKEND_LISTENER_TIMEOUT_MS` timeout prevents a stalled IPC call from
 * blocking startup.
 */
const _backendListenersReady = _initBackendListenersWithTimeout();

/**
 * Register backend event listeners with a timeout.
 * If the timeout fires, startup proceeds with console-only logging.
 * @returns {Promise<void>}
 */
async function _initBackendListenersWithTimeout() {
  let timeoutId;
  try {
    const registration = initBackendEventListeners();
    // Prevent unhandled rejection if the timeout wins the race and the
    // listener registration rejects later (e.g. Tauri IPC failing slowly).
    registration.catch(() => {});
    await Promise.race([
      registration,
      new Promise((_, reject) => {
        timeoutId = setTimeout(
          () => reject(new Error('backend-event listener registration timed out')),
          BACKEND_LISTENER_TIMEOUT_MS,
        );
      }),
    ]);
  } catch (err) {
    // Tauri IPC unavailable or slow (e.g. browser dev mode) — degrade to
    // console-only logging. apiLogger.warn prints to console.warn regardless.
    // We can't use apiLogger here because it might not be ready yet.
    // eslint-disable-next-line no-console
    console.warn('[Zephyr] Failed to init backend event listeners', err);
  } finally {
    if (timeoutId) clearTimeout(timeoutId);
  }
}

// ═══════════════════════════════════════════════════════════════════
//  initReactiveBindings — Centralized Bus -> store -> DOM wiring
// ═══════════════════════════════════════════════════════════════════

/**
 * Wire Bus events to appStore and bind DOM elements reactively.
 * Called once during initApp after all UI modules are initialized.
 */
function initReactiveBindings() {
  // --- SysProxy toggle checkbox ---
  const sysProxyToggle = document.getElementById('sys-proxy-toggle');
  if (sysProxyToggle) {
    bind(appStore, sysProxyToggle, 'isSysProxyEnabled', 'checked');
  }

  // --- TUN toggle checkbox ---
  const tunToggle = document.getElementById('tun-proxy-toggle');
  if (tunToggle) {
    bind(appStore, tunToggle, 'isTunEnabled', 'checked');
  }

  // --- Tray auto-update on state changes ---
  appStore.subscribe('isSysProxyEnabled', () => { updateTrayStatus().catch(() => {}); updateTrayMenu().catch(() => {}); });
  appStore.subscribe('isTunEnabled', () => { updateTrayStatus().catch(() => {}); updateTrayMenu().catch(() => {}); });
  appStore.subscribe('currentOutboundMode', () => updateTrayMenu(true).catch(() => {}));
  appStore.subscribe('kernelInfo', () => updateTrayMenu().catch(() => {}));
  Bus.on(Events.KERNEL_INVENTORY_READY, () => updateTrayMenu().catch(() => {}));

  // --- Bus event -> store wiring (for events from settings.js, i18n.js) ---
  Bus.on(Events.MODE_CHANGED, /** @param {string} mode */ (mode) => {
    appStore.set('currentOutboundMode', mode);
  });

  Bus.on(Events.LANGUAGE_CHANGED, /** @param {string} lang */ (lang) => {
    appStore.set('currentLang', lang);
  });

  Bus.on(Events.THEME_CHANGED, /** @param {string} theme */ (theme) => {
    appStore.set('currentTheme', theme);
  });
}

// ═══════════════════════════════════════════════════════════════════
//  Helper: Start core and configure API endpoints
// ═══════════════════════════════════════════════════════════════════

/** Prefix of a `start_core` error from the macOS root TUN start path. */
const TUN_START_FAILED_MARKER = 'tun_start_failed';

/**
 * A failed root TUN start (macOS) must not leave the app with no core. The
 * backend marks that failure with TUN_START_FAILED_MARKER; any other error is
 * rethrown untouched, so it never changes the saved TUN preference. TUN off is
 * recorded (the backend may already have done so) before the start is retried once. If the
 * retry fails too, it was not a TUN problem: the preference read before the
 * first start (true or unset) is put back and the original error is thrown.
 * @param {any} settings settings read before the first start
 * @param {Record<string, unknown>} startArgs
 * @param {unknown} startErr
 */
async function retryStartWithoutTun(settings, startArgs, startErr) {
  if (typeof startErr !== 'string' || !startErr.startsWith(TUN_START_FAILED_MARKER)) {
    throw startErr;
  }
  try {
    const expectedInstance = await invoke(COMMANDS.GET_CORE_INSTANCE_REVISION);
    if (!Number.isSafeInteger(expectedInstance)) throw new Error('Core identity unavailable');
    await invoke(COMMANDS.RECORD_TUN_ENABLED, { enable: false, alreadyApplied: true, expectedInstance });
  } catch (e) {
    apiLogger.warn('[Zephyr] saving TUN off before the retry failed', e);
    // Only this native acknowledgement proves the session preference is off
    // despite a persistence failure; unknown identity/state must still stop.
    if (!/^(?:Error: )?TUN_RECORD_APPLIED:/.test(String(e))) {
      throw new Error(`Could not prepare a start without TUN: ${String(e)}`);
    }
  }
  apiLogger.warn('[Zephyr] TUN start failed; retrying without TUN', startErr);
  let coreResult;
  try {
    coreResult = await invoke(COMMANDS.START_CORE, startArgs);
  } catch (retryErr) {
    apiLogger.warn('[Zephyr] start without TUN failed too', retryErr);
    // `tun_enabled` only accepts null through PATCH_SETTINGS (the reset).
    // The core is stopped here, so putting the preference back is a plain
    // settings write, not a record of an applied state: with
    // `alreadyApplied: false` a failed write leaves memory matching the
    // file instead of claiming TUN is on for a core that never started.
    const restore = settings.tun_enabled === true
      ? invoke(COMMANDS.RECORD_TUN_ENABLED, { enable: true, alreadyApplied: false })
      : invoke(COMMANDS.PATCH_SETTINGS, { patch: { tun_enabled: null } });
    await restore.catch((e) => {
      apiLogger.warn('[Zephyr] restoring the TUN preference failed', e);
    });
    throw startErr;
  }
  // The detail is in the log above; the toast says what happened.
  const lang = localStorage.getItem('lang') || 'en';
  /** @type {Record<string, string>} */
  const tt = /** @type {Record<string, string>} */ (
    /** @type {any} */ (translations)[lang] || /** @type {any} */ (translations).en
  );
  showNotification(tt.tunStartFailed, 'warning');
  return coreResult;
}

/** Raw error of the last failed start_core, shown on the in-app error card. */
let lastCoreStartError = '';
let startupRebuildPending = false;
let startupRebuildUnconfirmed = false;
/** The startup rebuild, settled once it has ended (it never rejects). */
let startupRebuild = Promise.resolve();
/** True when this frontend instance reattached to an already-running core (e.g. lightweight-mode reopen or WebView2 crash recovery). */
let windowReattached = false;

/**
 * The follow of the system proxy across a reload run on reopen.
 * @returns {Promise<((unconfirmed?: boolean) => Promise<void>) | null>}
 */
function loadListenerFollow() {
  return import('./ui/settings/subscriptions.js').then((m) => m.trackHttpListener()).catch(() => null);
}

/**
 * Run the combined Prism + overrides startup rebuild (bounded by the UI wait
 * deadline) unless the running core already has a confirmed combined build.
 * @param {any} coreResult
 */
async function runStartupPrismRebuild(coreResult) {
  startupRebuildPending = false;
  startupRebuildUnconfirmed = false;
  if (shouldSkipStartupRebuild(coreResult)) {
    apiLogger.info('[Zephyr] core and Prism rules already active — skipping redundant startup rebuild');
    // Nothing to rebuild, but a follow the closed window still had pending
    // (and its later tries) went with it: the system proxy may name an
    // older listener than the one the core kept.
    if (windowReattached) void loadListenerFollow().then((follow) => follow?.());
    return;
  }

  // Reattached to a running core (a lightweight-mode reopen): this rebuild
  // may apply a scheduled update the closed window never heard of, moving
  // the HTTP listener a system proxy Zephyr turned on still names.
  const followListener = windowReattached ? await loadListenerFollow() : null;
  const tPrism = performance.now();
  startupRebuildPending = true;
  const rebuilding = prism.rebuildWithOverrides().then((applyResult) => {
    handleStartupRebuildResult(applyResult, (performance.now() - tPrism).toFixed(0));
  }).catch((err) => {
    // A lost command reply does not prove that the native reload failed.
    if (!/^(?:Error: )?BASE_RUNTIME_CONFIRMED:/.test(String(err))) startupRebuildUnconfirmed = true;
    apiLogger.warn('[Zephyr] startup rebuild failed (non-fatal, rules page may be empty):', err);
    showNotification(String(err?.message ?? err), 'warning');
  }).finally(() => {
    startupRebuildPending = false;
  });

  startupRebuild = rebuilding;
  // Not awaited: following the listener must not hold up the UI wait.
  // A rebuild whose outcome is unknown may still land and move the listener.
  if (followListener) void rebuilding.then(() => followListener(startupRebuildUnconfirmed));
  if (!await waitForStartupRebuild(rebuilding)) {
    startupRebuildUnconfirmed = startupRebuildPending;
    apiLogger.warn('[Zephyr] startup rebuild is still pending; controls will initialize with runtime recovery unconfirmed');
  }
}

/**
 * Record and log the outcome of `prism.rebuildWithOverrides()` during startup.
 * @param {any} applyResult
 * @param {string} elapsed
 */
function handleStartupRebuildResult(applyResult, elapsed) {
  if (applyResult?.skipped) {
    // A backend that cannot rebuild must not replay patches on top of
    // a previously compiled runtime file.
    apiLogger.info(`[Zephyr] startup rebuild skipped: +${elapsed}ms`);
    return;
  }
  const confirmed = (applyResult?.status?.hot_reload_success ?? applyResult?.hot_reload_success) === true;
  if (!confirmed) {
    if ((applyResult?.status?.hot_reload_uncertain ?? applyResult?.hot_reload_uncertain) === true) {
      startupRebuildUnconfirmed = true;
    }
    apiLogger.warn(`[Zephyr] startup rebuild or runtime recovery was not confirmed: +${elapsed}ms`);
    return;
  }
  startupRebuildUnconfirmed = false;
  const stats = applyResult?.stats;
  const annotationCount = applyResult?.rule_annotations?.length ?? 0;
  apiLogger.info(
    `[Zephyr] startup rebuild: +${elapsed}ms | patches=${stats?.succeeded ?? '?'}/${stats?.total_patches ?? '?'} | annotations=${annotationCount}`
  );
  if (annotationCount === 0 && (stats?.total_patches ?? 0) > 0) {
    apiLogger.warn(
      '[Zephyr] startup rebuild succeeded but produced 0 rule annotations.',
      'Check that .prism.yaml files use $prepend/$append DSL syntax.',
    );
  }
}

/**
 * Start the mihomo core, apply early UI settings, and configure API endpoints.
 * Returns true on success, false on failure (error already shown to user).
 * @returns {Promise<boolean>}
 */

async function startCoreAndConfigure(explicitStart = false) {
  try {
    if (explicitStart && [PROTECTION_UNAVAILABLE, HOST_REQUIRED].includes(lastCoreStartError)) {
      try {
        await requestWindowsTunService();
      } catch (error) {
        const cancelled = /^(Error: )?canceled$/.test(String(error));
        showNotification(t(cancelled ? 'tunAuthCanceled' : 'tunWindowsServiceFailed'), cancelled ? 'info' : 'error');
        return false;
      }
    }
    const tGetSettings = performance.now();
    const settings = await invoke(COMMANDS.GET_SETTINGS);
    apiLogger.info(`[Zephyr] get_settings: +${(performance.now() - tGetSettings).toFixed(0)}ms`);
    // The latency test asks for the address chosen in Settings > Proxy.
    setLatencyTestUrl(settings.latency_test_url);

    // Apply saved UI scale early (before UI renders)
    if (settings.ui_scale && settings.ui_scale > 0 && settings.ui_scale !== 1) {
      document.documentElement.style.setProperty('--ui-scale', String(settings.ui_scale));
    }

    // Set home page mode and apply initial page visibility BEFORE any UI renders.
    // This prevents the flash of the minimal home page when console mode is enabled.
    const homePageMode = settings.home_page_mode || 'minimal';
    appStore.set('homePageMode', homePageMode);
    if (homePageMode === 'console' && document.querySelector('[data-page="home"]:not(.hidden)')) {
      // Use switchPage() to toggle page + glow visibility consistently
      switchPage('console');
      // Initialize console DOM early so content exists before rendering.
      // Navigation activates the visible page after its controls are ready.
      try { initConsoleHome(); } catch (err) { apiLogger.warn('Early console init failed', err); }
    }

    const tStartCore = performance.now();
    const configPath = settings.last_config || 'config.yaml';
    const customArgs = settings.custom_args || [];
    apiLogger.info('[Zephyr] calling start_core');
    const startArgs = { configPath, customArgs, ...(explicitStart && { explicitStart }) };
    let coreResult;
    try {
      coreResult = await invoke(COMMANDS.START_CORE, startArgs);
    } catch (startErr) {
      if (startupDecision(startErr)) throw startErr;
      // The ordinary scheduler declines to start over a recovered extension.
      // Only attach to the published run. Never apply the bundled overlays.
      const live = await refreshKernelSession();
      if (live?.info.run && (live.info.native || ['managed_ready', 'routed_ready'].includes(live.info.evidence.level))) {
        windowReattached = true;
        appStore.set('noSubscription', live.activeConfig === null);
        noteRunningProfile(live.activeConfig);
        return true;
      }
      coreResult = await retryStartWithoutTun(settings, startArgs, startErr);
    }
    apiLogger.info(`[Zephyr] start_core: +${(performance.now() - tStartCore).toFixed(0)}ms`);

    coreResult = await attachStartedCore(coreResult);
    if (coreResult.managed) {
      windowReattached = true;
      appStore.set('noSubscription', false);
      noteRunningProfile(coreResult.active_config);
      return true;
    }
    // If start_core silently fell back (requested config doesn't exist),
    // correct last_config to the actually loaded file.
    if (coreResult.active_config && coreResult.active_config !== configPath) {
      apiLogger.info(`[Zephyr] config fallback detected: requested "${configPath}" but loaded "${coreResult.active_config}", updating last_config`);
      try {
        await invoke(COMMANDS.UPDATE_LAST_CONFIG, { configName: coreResult.active_config });
      } catch (e) {
        apiLogger.warn(`[Zephyr] failed to update last_config after fallback: ${e}`);
      }
    }

    appStore.set('noSubscription', coreResult.active_config === null);
    // Startup emits no CORE_RESTARTED: record the profile (or the minimal
    // config) the core loaded, so choices are not saved under the stored one.
    noteRunningProfile(coreResult.active_config);

    windowReattached = shouldSkipStartupAutoApply(coreResult);

    // Prefer finishing the combined reload before DNS startup on cold boot.
    // When reattaching a recreated window to an already-running core whose
    // combined Prism + overrides build is already live, skip the redundant
    // 5s rebuild & Mihomo hot-reload so the UI opens immediately.
    await runStartupPrismRebuild(coreResult);

  } catch (err) {
    const message = err?.toString?.() || 'Core start failed';
    apiLogger.error('Failed to start core', err);
    if (startupDecision(message)) {
      await invoke(COMMANDS.SHOW_MAIN_WINDOW).catch(() => {});
    } else {
      sendOSNotification('Zephyr', message).catch(() => {});
    }
    lastCoreStartError = message;
    return false;
  }
  return true;
}

// ═══════════════════════════════════════════════════════════════════
//  Helper: Auto-check for updates on startup
// ═══════════════════════════════════════════════════════════════════

/**
 * Check for core and client updates after a short delay.
 * Non-blocking — all errors are caught and logged.
 */
// Version comparison utilities (normalizeVersion, isRemoteNewer) are now
// imported from ./utils/version-utils.js — shared with settings.js.

/** Check if a core update is available. @returns {Promise<boolean>} */
async function hasCoreUpdate() {
  try {
    const latest = await invoke(COMMANDS.GET_LATEST_VERSION);
    return latest.update_available === true && latest.install_allowed !== false;
  } catch (e) {
    apiLogger.warn('Auto core update check failed', e);
    return false;
  }
}

/** Check if a client update is available. @returns {Promise<boolean>} */
async function hasClientUpdate() {
  try {
    if (await invoke(COMMANDS.GET_PORTABLE_MODE)) return false;
    // Flatpak updates a Flatpak build; it never looks for its own (#1449).
    if (await invoke(COMMANDS.GET_FLATPAK_MODE)) return false;
    const [info, currentVersion] = await Promise.all([
      invoke(COMMANDS.GET_LATEST_CLIENT_VERSION),
      invoke(COMMANDS.GET_APP_VERSION),
    ]);
    const remoteVer = normalizeVersion(info.version);
    const localVer = normalizeVersion(currentVersion);
    if (!remoteVer || !localVer) return false;
    return isRemoteNewer(remoteVer, localVer);
  } catch (e) {
    apiLogger.warn('Auto client update check failed', e);
    return false;
  }
}

function scheduleAutoUpdateCheck() {
  const timer = setTimeout(async () => {
    try {
      const settings = await invoke(COMMANDS.GET_SETTINGS);
      const lang = localStorage.getItem('lang') || 'en';
      /** @type {Record<string, string>} */
      const t = /** @type {Record<string, string>} */ (
        /** @type {any} */ (translations)[lang] || /** @type {any} */ (translations).en
      );

      const coreHasUpdate = settings.auto_update ? await hasCoreUpdate() : false;
      const clientHasUpdate = settings.auto_update_client ? await hasClientUpdate() : false;

      // Notify the user about available updates
      if (coreHasUpdate && clientHasUpdate) {
        // showNotification(message, type, title): the bold title says both have
        // updates, the body carries the recommendation.
        showNotification(
          t.recommendFullVersion || 'Recommend installing Full version',
          'warning',
          t.bothUpdateAvailable || 'Both core and client have updates'
        );
      } else if (coreHasUpdate) {
        showNotification(
          t.coreUpdateAvailable || 'Core update available',
          'warning'
        );
      } else if (clientHasUpdate) {
        showNotification(
          t.clientUpdateAvailable || 'Update Available',
          'warning'
        );
      }
    } catch (e) {
      apiLogger.warn('Auto update check failed', e);
    }
  }, 5000);
  registerCleanup(() => clearTimeout(timer));
}

// ═══════════════════════════════════════════════════════════════════
//  initApp — Main initialization sequence
// ═══════════════════════════════════════════════════════════════════

async function initApp() {
  const t0 = performance.now();

  // 0. Await backend event listeners (started at module load time).
  //
  // The listener registration was kicked off at the top of this module —
  // before `error`/`unhandledrejection` handlers were installed — so that
  // early bootstrap failures can be forwarded to the backend. Here we just
  // wait for it to complete (with a 3 s timeout built in).
  await _backendListenersReady;
  registerCleanup(cleanupBackendEventListeners);

  // Restore the sidebar's expanded/collapsed state before the window is
  // shown, so it does not jump open once the core has started.
  registerCleanup(initSidebar());

  apiLogger.info(`[Zephyr] initApp started at ${new Date().toLocaleTimeString()}`);

  // 0a. Reset transient locks that may have been persisted to localStorage
  // by a prior session that crashed or was refreshed mid-operation.
  // While the transientKeys array in state.js prevents future persistence,
  // we also reset here to clean up any stale values from older builds.
  appStore.set('isNetworkUpdating', false);
  appStore.set('isTestingLatency', false);

  // 1. Disable context menu globally (except on draggable titlebar)
  document.addEventListener('contextmenu', (e) => {
    const target = /** @type {Element} */ (e.target);
    if (
      target.hasAttribute('data-tauri-drag-region') ||
      target.closest('[data-tauri-drag-region]')
    ) {
      return;
    }
    e.preventDefault();
  });

  // 2. Apply translations
  applyTranslations();

  // 3. Initialize window controls
  initWindowControls();

  // 4. Show window (unless silent start is enabled or window was already surfaced by backend recreation)
  setTimeout(async () => {
    const alreadyVisible = await getCurrentWindow().isVisible().catch(() => false);
    if (alreadyVisible) {
      return;
    }
    let silentStart = false;
    try {
      const settings = await invoke(COMMANDS.GET_SETTINGS);
      silentStart = settings.silent_start || false;
    } catch (e) {
      apiLogger.warn('Failed to read settings for silent_start, falling back to showing window', e);
    }
    if (!silentStart) {
      try {
        await invoke(COMMANDS.SHOW_MAIN_WINDOW, { fromStartup: true });
      } catch (e) {
        apiLogger.warn('Failed to show window', e);
      }
    } else {
      apiLogger.info('[Zephyr] silent_start enabled — staying hidden in tray');
    }
  }, 50);

  // Navigation is usable while configuration recovery is still pending.
  // Page callbacks wait until their controls and core dependencies are ready.
  let coreUiReady = false;
  const navigationCallbacks = {
    onProxies: () => { void refreshProxies(); },
    onAdvanced: () => { import('./ui/advanced.js').then(m => m.renderAdvancedSettings?.()).catch(() => {}); },
    onHome: () => { refreshSysProxyStatus().catch(() => {}); },
    onConsole: () => { activateConsole(); refreshSysProxyStatus().catch(() => {}); },
    onLeaveConsole: () => { deactivateConsole(); },
    onRuleLibrary: () => { import('./ui/rule-library.js').then(m => m.initRuleLibraryPage()).catch(() => {}); },
    onConnections: () => { initConnectionsPage(); },
    // Drops polls and responses still in flight for the page being left.
    onLeaveConnections: () => { destroyConnectionsPage(); },
    onLogs: () => { import('./ui/logs.js').then(m => m.initLogsPage()).catch(() => {}); },
    onLeaveLogs: () => { import('./ui/logs.js').then(m => m.destroyLogsPage()).catch(() => {}); },
    onLeaveProxies: () => {
        import('./ui/observed-group.js').then(m => m.stopObservedGroupWatcher()).catch(() => {});
        // At once: a quick return to the page starts them again, and a stop
        // landing after that start would leave the page without updates.
        stopProviderPoll();
        stopProxiesLiveSync();
    },
  };
  initNavigation(Object.fromEntries(Object.entries(navigationCallbacks).map(([key, callback]) =>
    [key, () => {
      if (coreUiReady || key === 'onLogs' || key === 'onLeaveLogs') callback();
      else if (key === 'onConsole') initConsoleHome();
    }])));
  registerCleanup(initNavTooltips());
  // Page scrollers glide on the wheel (Windows/Linux, mouse wheels only) and
  // lists fade at the edges they can still scroll past.
  registerCleanup(initSmoothScroll());
  registerCleanup(initEdgeFades());
  // Unlock check: the Home node card's row, the Proxies actions and its page.
  initUnlockEntries();

  // A scheduled save can land while the core starts, after the start read
  // the profile: listen before the start so it is not missed. Its reload
  // waits until the core can be reached.
  // Bounded like the backend listeners above: only the first attempt is
  // awaited, at most 3 s. A failed or late one keeps registering in the
  // background and reconciles the saves it may have missed once it lands.
  await startSubscriptionEventListener();
  registerCleanup(cleanupSubscriptionEventListener);

  // 5. Start core and configure endpoints
  // A failed start shows an error card with Retry instead of a native alert;
  // startup continues from here once a retry succeeds.
  let explicitStart = false;
  while (!(await startCoreAndConfigure(explicitStart))) {
    // A successful guard can outlive any later failure, including TUN_CHOICE.
    const session = await refreshKernelSession({ preferenceOnly: true });
    const protectedStart = lastCoreStartError === PROTECTION_UNAVAILABLE
      || ['system', 'required_unavailable'].includes(session?.info.disconnectProtection);
    if (protectedStart && !startupDecision(lastCoreStartError)) {
      await invoke(COMMANDS.SHOW_MAIN_WINDOW).catch(() => {});
    }
    const request = protectedStart ? releaseDisconnectRequirement : acceptOrdinaryStart;
    let released = false;
    await showCoreStartError(lastCoreStartError, async () => {
      const accepted = await request(appStore.get('currentLang'));
      released = accepted && protectedStart;
      return accepted;
    }, protectedStart, initKernelExtensions);
    // Retry may request authorization again. Release only resumes reconciliation.
    explicitStart = !released;
  }
  hideCoreStartError();

  // 6. Initialize all UI modules
  const tUI = performance.now();

  initNoSubscriptionState();
  initChart();
  initTrayEventListeners().catch((err) => apiLogger.warn('[Zephyr] tray listener init failed', err));
  await initProxyToggle();
  // The DNS toggle keeps its own readiness state and serial write queue.
  // Navigation, Home handlers and the heartbeat need not wait for its read.
  void initDnsRewriteToggle().catch((err) => apiLogger.warn('DNS controls could not initialize', err));
  // Its handlers register synchronously, before the queued startup read can
  // continue. A late confirmed rebuild emits the normal recovery event.
  if (startupRebuildUnconfirmed) Bus.emit(Events.CONFIG_UPDATED, { reloaded: false, restoreRuntime: true });
  // A startup rebuild the start stopped waiting for still owns the core: a
  // reload now would run a second one beside it. Opened only after the DNS
  // handlers attached and the startup replay ran, so a confirmed scheduled
  // reload is not followed by the older unconfirmed replay.
  void startupRebuild.finally(subscriptionCoreReady);
  initModeSelector();
  initTunToggle();
  initProxyControls();
  initPlugins();
  await initSettings();
  initUwpExemption();
  initTunServiceSetting();
  // Intentionally skip OS-level network optimization auto-apply when a window
  // reattaches to an already-running core (lightweight reopen / crash recovery):
  // re-running it on every tray reopen would re-prompt the macOS admin password
  // dialog and re-spawn redundant Windows `netsh` subprocesses.
  if (!windowReattached) {
    autoApplyIfNeeded().catch(() => {}); // Non-blocking: avoid freezing UI on admin password prompt
  }
  initHomeNodePicker();
  registerCleanup(initHomeProfile());
  registerCleanup(initHomeStats({ switchNode: switchNodeFromHome, openConnections: () => navigateTo('connections') }));
  registerCleanup(initHeaderFit());
  registerCleanup(initTablistKeys());
  registerCleanup(initSegTabs());
  initShortcutSettings();
  coreUiReady = true;
  const visiblePage = document.querySelector('[data-page]:not(.hidden)')?.getAttribute('data-page');
  if (visiblePage && visiblePage !== 'logs') navigateTo(visiblePage, { reenter: true });

  // 6b. Initialize reactive bindings (Bus -> store -> DOM)
  initReactiveBindings();

  // 7b. Initialize deep link and global shortcut listeners
  initDeepLink().then((unlisten) => {
    registerCleanup(unlisten);
  }).catch((err) => {
    apiLogger.warn('Failed to init deep link listener', err);
  });

  initGlobalShortcut().then((unlisten) => {
    registerCleanup(unlisten);
  }).catch((err) => {
    apiLogger.warn('Failed to init global shortcut listener', err);
  });

  registerDefaultShortcuts().catch((err) => {
    apiLogger.warn('Failed to register default shortcuts', err);
  });

  // 7c. Network online & state change listener
  const onOnline = () => {
    Promise.resolve()
      .then(() => invoke(COMMANDS.NOTIFY_NETWORK_CHANGE, { source: 'browser_online' }))
      .catch((e) => { apiLogger.warn('Failed to notify backend of browser online event:', e); });
  };
  const onOffline = () => {
    Promise.resolve()
      .then(() => invoke(COMMANDS.NOTIFY_NETWORK_CHANGE, { source: 'browser_offline' }))
      .catch((e) => { apiLogger.warn('Failed to notify backend of browser offline event:', e); });
  };
  window.addEventListener('online', onOnline);
  window.addEventListener('offline', onOffline);
  registerCleanup(() => {
    window.removeEventListener('online', onOnline);
    window.removeEventListener('offline', onOffline);
  });
  listen('network-state-changed', (event) => {
    const payload = event?.payload;
    apiLogger.info(
      `[Zephyr] Network state changed: reason=${payload?.reason} ` +
      `type=${payload?.new_state?.interface_type} connected=${payload?.new_state?.is_connected}`
    );
  }).then((unlisten) => {
    registerCleanup(unlisten);
  }).catch((err) => {
    apiLogger.warn('Failed to init network state change listener', err);
  });

  apiLogger.info(`[Zephyr] UI modules: +${(performance.now() - tUI).toFixed(0)}ms`);

  // 7. Check encryption key persistence
  try {
    const keyPersisted = await invoke(COMMANDS.IS_MACHINE_KEY_PERSISTED);
    if (!keyPersisted) {
      apiLogger.error('Machine key not persisted — encrypted data will be lost on restart');
      const lang = localStorage.getItem('lang') || 'en';
      /** @type {Record<string, string>} */
      const t = /** @type {Record<string, string>} */ (/** @type {any} */ (translations)[lang]);
      showNotification(
        `${t.keyNotPersistedTitle || 'Encryption Key Warning'}: ${t.keyNotPersistedMessage || 'The encryption key could not be persisted. Subscription URLs and other sensitive data will be lost after restart.'}`,
        'error'
      );
    }
  } catch (err) {
    apiLogger.error('Failed to check machine key status', err);
  }

  // 8. Initial config sync and tray (parallel — no dependencies)
  try {
    await Promise.all([syncCoreConfig(), updateTrayStatus(), updateTrayMenu()]);
  } catch (err) {
    apiLogger.warn('Initial sync failed', err);
  }
  // Even after a failed first sync: its periodic retry and the system proxy
  // recovery (say after an administrator relaunch) must still run.
  startUnifiedSync();

  // 8b. Auto-check for updates on startup if enabled
  scheduleAutoUpdateCheck();
  // Official notices run on their own timer (ui/notices.js).
  registerCleanup(startNotices());

  // 9. Traffic WebSocket
  _trafficWsHandle = connectTraffic((/** @type {any} */ data) => {
    // Skip the minimal-home traffic pipeline when console mode is active -
    // the console dashboard subscribes to TRAFFIC_UPDATE directly.
    if (appStore.get('homePageMode') !== 'console') {
      updateTrafficData(data);
    }
    Bus.emit(Events.TRAFFIC_UPDATE, data);
  });

  // 9b. Reconnect traffic stream when core restarts
  const _unsubCoreRestarted = Bus.on(Events.CORE_RESTARTED, (/** @type {{ handle?: any, trafficUpdated?: boolean }} */ { handle, trafficUpdated } = {}) => {
    // If forceReconnect() returned a new handle (fallback path), adopt it.
    if (handle) {
      // Close the existing handle first to prevent resource leaks,
      // unless both references point to the same object.
      if (_trafficWsHandle && _trafficWsHandle !== handle) {
        _trafficWsHandle.close();
      }
      _trafficWsHandle = handle;
    } else if (_trafficWsHandle && !trafficUpdated) {
      _trafficWsHandle.reconnect();
    }
  });

  // 9c. The backend restarted an unresponsive core after sleep: follow it like
  //     any restart made here (new secret, overrides, remembered delays).
  const countRestart = () => { coreRestarts++; };
  Bus.on(Events.CORE_RESTARTED, countRestart);
  registerCleanup(() => Bus.off(Events.CORE_RESTARTED, countRestart));
  for (const name of /** @type {const} */ (['kernel-exited', 'kernel-transition'])) {
    listen(name, event => {
      void reconcileKernelSession(name, event.payload).catch(() => apiLogger.warn('Kernel session refresh failed'));
    }).then(registerCleanup).catch(() => apiLogger.warn('Kernel event listener unavailable'));
  }
  listen('core-restarted-after-resume', async (/** @type {any} */ event) => {
    const run = event?.payload?.run;
    const session = await resumedSession(run);
    if (!session) return;
    Bus.emit(Events.CORE_RESTARTED, { activeConfig: session.activeConfig, trafficUpdated: true });
    const restart = coreRestarts;
    // Recover under the same lock as a profile switch, so one can't start
    // halfway and get this profile's node applied to it. One already running
    // restarts the core again and recovers itself: then this is moot.
    // Re-checked after each wait: another operation can take the lock
    // between the release and this continuation.
    while (appStore.get('isNetworkUpdating')) await networkIdle();
    if (restart !== coreRestarts || !ownsResume(run)) return;
    appStore.set('isNetworkUpdating', true);
    try {
      const { postRestartRecovery } = await import('./ui/lifecycle.js');
      if (!ownsResume(run)) return;
      const profile = await resumeRecoveryConfig(session.activeConfig, run);
      if (ownsResume(run)) await postRestartRecovery(profile);
    } catch (err) {
      apiLogger.warn('Recovery after the resume restart failed', err);
    } finally {
      appStore.set('isNetworkUpdating', false);
    }
  }).then((unlisten) => {
    registerCleanup(unlisten);
  }).catch((err) => {
    apiLogger.warn('Failed to listen for core restarts after resume', err);
  });

  // 10b. Apply home page mode changes immediately when the user toggles
  //      the setting, so the visible page switches without requiring a
  //      manual navigation away and back.
  const _unsubHomePageMode = Bus.on(Events.HOME_PAGE_MODE_CHANGED, (/** @type {{ mode?: string, previous?: string }} */ { mode } = {}) => {
    if (!mode) return;
    // Update the store first so navigateToInternal() sees the new mode
    // and does not short-circuit on stale state.
    appStore.set('homePageMode', mode);
    // Only switch if the home or console page is currently visible.
    const homePage = document.querySelector('[data-page="home"]');
    const consolePage = document.querySelector('[data-page="console"]');
    const isHomeVisible = homePage && !homePage.classList.contains('hidden');
    const isConsoleVisible = consolePage && !consolePage.classList.contains('hidden');
    if (!isHomeVisible && !isConsoleVisible) return;

    if (mode === 'console') {
      navigateTo('console');
    } else {
      navigateTo('home');
    }
  });

  // 11. Cleanup handlers
  registerCleanup(() => {
    if (_configParseErrorListener) {
      _configParseErrorListener();
      _configParseErrorListener = null;
    }
  });
  registerCleanup(() => {
    _unsubCoreRestarted();
  });
  registerCleanup(() => {
    _unsubHomePageMode();
  });
  registerCleanup(() => {
    if (_trafficWsHandle) {
      _trafficWsHandle.close();
    }
  });
  registerCleanup(() => { cleanupChart(); });
  registerCleanup(() => { stopUnifiedSync(); });
  registerCleanup(cleanupTrayEventListeners);

  window.addEventListener('beforeunload', () => runCleanup());

  // 10. Heartbeat — let the backend know the webview is alive (Layer 2).
  // If this stops arriving (e.g. `WebView2` crash not caught by Layer 1),
  // the backend will recreate the window on the next show attempt.
  //
  // The heartbeat runs unconditionally — even when the window is hidden —
  // because a single `invoke` call every 15 s is negligible overhead,
  // and keeping it running simplifies the logic (no pause/resume events
  // needed, which Tauri does not emit natively for hide/show).
  const HEARTBEAT_INTERVAL_MS = 15_000;
  const sendHeartbeat = () => invoke(COMMANDS.HEARTBEAT)
    .then(hint => reconcileKernelSession('heartbeat', hint)).catch(() => {});
  void sendHeartbeat();
  const _heartbeatTimer = setInterval(sendHeartbeat, HEARTBEAT_INTERVAL_MS);
  // Send an immediate heartbeat when the window gains focus. This ensures
  // that after showing a previously hidden window, the backend receives a
  // fresh heartbeat right away instead of waiting up to 15s.
  window.addEventListener('focus', sendHeartbeat);
  registerCleanup(() => {
    clearInterval(_heartbeatTimer);
    window.removeEventListener('focus', sendHeartbeat);
  });

  apiLogger.info(`[Zephyr] ✅ App ready! Total: ${(performance.now() - t0).toFixed(0)}ms`);
}

// ═══════════════════════════════════════════════════════════════════
//  Bootstrap
// ═══════════════════════════════════════════════════════════════════

// Global error handlers — catch uncaught exceptions and unhandled
// Promise rejections that would otherwise silently vanish from the
// app log. These run AFTER _backendListenersReady is started (above)
// so that forwarded logs have a listener ready to receive them.
window.addEventListener('error', () => forwardToBackend('error', 'uncaught'));
window.addEventListener('unhandledrejection', () => forwardToBackend('error', 'rejection'));

window.addEventListener('DOMContentLoaded', () => {
    initInputModality();
  initApp().catch((err) => {
    apiLogger.error('Fatal: initApp threw an unhandled error', err);
  });
});

/** Core restarts seen (CORE_RESTARTED), to tell whether another one came after a given one. */
let coreRestarts = 0;

/** Resolves once no network change (profile switch, TUN, mode…) holds the lock. */
function networkIdle() {
  return new Promise((resolve) => {
    if (!appStore.get('isNetworkUpdating')) {
      resolve(undefined);
      return;
    }
    const off = appStore.subscribe('isNetworkUpdating', (/** @type {unknown} */ busy) => {
      if (busy) return;
      off();
      resolve(undefined);
    });
  });
}

/**
 * The profile to recover after the backend restarted the core on resume.
 * The profile it loaded wins; when it fell back to another one, that becomes
 * the saved profile, as at startup. Null (the minimal config) has no saved
 * selection to restore.
 * @param {string | null | undefined} active
 * @param {unknown} run
 * @returns {Promise<string>}
 */
async function resumeRecoveryConfig(active, run) {
  if (active === null) return '';
  /** @type {any} */
  let settings = null;
  try {
    settings = await invoke(COMMANDS.GET_SETTINGS);
  } catch (err) {
    apiLogger.warn('Could not read settings after the resume restart', err);
  }
  if (!ownsResume(run)) return '';
  if (typeof active !== 'string' || !active) return activeProfile(settings, 'config.yaml');
  if (settings?.last_config === active) {
    // The core runs the stored profile again: no unsaved one is running.
    noteActiveProfile(active, true);
  } else if (settings) {
    try {
      await invoke(COMMANDS.UPDATE_LAST_CONFIG, { configName: active });
      if (!ownsResume(run)) return '';
      noteActiveProfile(active, true);
      // The refresh that follows must not mark the old profile active from the cache.
      invalidateSettingsCache();
    } catch (err) {
      if (!ownsResume(run)) return '';
      noteActiveProfile(active, false);
      apiLogger.warn(`Failed to update last_config after the resume fallback: ${err}`);
    }
  }
  return active;
}
