/**
 * Zephyr Demo — Comprehensive Mock API Layer (v2)
 *
 * Complete mock implementation for ALL 146+ Tauri IPC commands and mihomo REST APIs.
 * Simulates a fully functional proxy client in browser environment.
 *
 * Key fixes in v2:
 *  - transformCallback properly stores & invokes callback functions
 *  - Event system (listen/emit) fully functional with callback dispatch
 *  - Traffic stream outputs valid JSON (fixes "too many parse errors")
 *  - All 146 invoke handlers implemented (zero "Unhandled command" warnings)
 *  - Rule library operations persist state correctly
 *  - closeAllConnections works via fetch interception
 */

import {
  MOCK_PROXIES, MOCK_CONFIG, MOCK_RULES, MOCK_SETTINGS,
  MOCK_VERSION, MOCK_CONFIG_LIST, getOSPaths, generateTrafficTick, generateLogLine,
  getProxySet, demoText, demoData
} from './mock-data.js';

// ═══════════════════════════════════════════════════════════════════════════
//  Mutable State Management
// ═══════════════════════════════════════════════════════════════════════════

let currentOS = 'windows';
let proxyState = demoData(MOCK_PROXIES);
let configState = JSON.parse(JSON.stringify(MOCK_CONFIG));
let sysProxyEnabled = false;
let tunEnabled = false;
let autostartEnabled = false;
let currentMode = 'rule';
let selectedProxy = demoText('🚀 节点选择');
let coreRunning = true;
let uiScale = 1.0;

// Mutable settings state - supports last_config and last_proxy_selection
let settingsState = {
  ...MOCK_SETTINGS,
  last_config: 'config.yaml',
  last_proxy_selection: {},
  theme: 'dark'
};

// In-memory stores
const subscriptions = [
  { id: 'sub-1', name: '默认订阅', url: 'https://example.com/subscription', enabled: true, updated: '2026-04-17T10:00:00Z', nodes: 24 },
  { id: 'sub-2', name: '备用订阅', url: 'https://backup.example.com/sub', enabled: false, updated: '2026-04-16T08:00:00Z', nodes: 18 },
];

const ruleLibrary = demoData([
  { id: 'rule-1', name: 'AI 服务规则', rules: ['DOMAIN-SUFFIX,openai.com,AI', 'DOMAIN-SUFFIX,anthropic.com,AI'], created: '2026-04-15' },
  { id: 'rule-2', name: '流媒体规则', rules: ['DOMAIN-SUFFIX,netflix.com,Stream', 'DOMAIN-SUFFIX,youtube.com,Stream'], created: '2026-04-14' },
]);

const ruleGroups = demoData([
  { id: 'group-1', name: '默认分组', rules: ['rule-1', 'rule-2'], created: '2026-04-15' },
]);

const overrides = demoData([
  { id: 'ov-1', name: '广告拦截', ext: '.yaml', type: 'script', enabled: true, content: 'payload:\n  - DOMAIN-SUFFIX,ad.com,REJECT', created: '2026-04-15' },
  { id: 'ov-2', name: '分流增强', ext: '.yaml', type: 'script', enabled: false, content: "# 分流增强 · Prism DSL\n__when__:\n  platform: [macos, windows]\n  enabled: true\n\nrules:\n  $prepend:\n    - \"DOMAIN-SUFFIX,anthropic.com,🤖 AI 服务\"\n    - \"DOMAIN-SUFFIX,openai.com,🤖 AI 服务\"\n    - \"DOMAIN-KEYWORD,adservice,REJECT\"\n  $append:\n    - \"MATCH,{{proxy}}\"\n\ndns:\n  $override:\n    enable: true\n    enhanced-mode: fake-ip\n    nameserver:\n      - https://doh.pub/dns-query\n", created: '2026-04-14' },
]);

const connections = new Map();
let connectionIdCounter = 1;

// KV store
const kvStore = new Map();

// Scheduler state
let schedulerStatus = { enabled: false, interval: 3600, last_run: null };

// Tray state
let trayMenuState = { sysProxy: true, tun: false, mode: 'rule' };

// Plugin store
const plugins = new Map();

// Script sandbox
let scriptSandbox = { enabled: true, limits: { cpu: 5000, memory: 64 } };

// Smart config
let smartConfigData = { enabled: false, interval: 300, history: [] };

// Failover policy
let failoverPolicy = { max_failures: 3, cooldown: 60 };

// Trace stats
let traceStats = { total_traces: 0, cache_hits: 0, cache_misses: 0 };

// Prism state
let prismState = { watching: false, rules: [], profiles: [] };

// ═══════════════════════════════════════════════════════════════════════════
//  Callback & Event System
// ═══════════════════════════════════════════════════════════════════════════

/** Store for transformCallback functions — maps callbackId -> function */
const callbackStore = new Map();

/** Store for event listeners — maps eventId -> { event, callbackId } */
const eventListeners = new Map();

/** Counter for generating unique IDs */
let callbackCounter = 0;
let eventCounter = 0;

/**
 * Simulate emitting a Tauri event to all listeners of that event type.
 * This is the core of making the event system work.
 */
function emitTauriEvent(event, payload) {
  for (const [listenerId, entry] of eventListeners) {
    if (entry.event === event) {
      const fn = callbackStore.get(entry.callbackId);
      if (fn) {
        try {
          fn({ event, id: listenerId, payload });
        } catch (e) {
          console.warn('[Mock API] Event callback error:', e);
        }
      }
    }
  }
}

// Initialize mock connections (film dataset)
function initConnections() {
  const rows = demoData([
    ['api.anthropic.com','Claude','🤖 AI 服务','🇯🇵 日本 东京 01','DOMAIN-SUFFIX'],
    ['github.com','Safari','🚀 节点选择','🇭🇰 香港 03 IPLC','DOMAIN-SUFFIX'],
    ['www.youtube.com','Chrome','🚀 节点选择','🇭🇰 香港 03 IPLC','GEOSITE'],
    ['rr3---sn-i3b7kn7s.googlevideo.com','Chrome','🚀 节点选择','🇭🇰 香港 03 IPLC','GEOSITE'],
    ['api.openai.com','ChatGPT','🤖 AI 服务','🇯🇵 日本 东京 01','DOMAIN-SUFFIX'],
    ['registry.npmjs.org','node','🚀 节点选择','🇭🇰 香港 03 IPLC','DOMAIN-SUFFIX'],
    ['objects.githubusercontent.com','git','🚀 节点选择','🇭🇰 香港 03 IPLC','DOMAIN-SUFFIX'],
    ['www.figma.com','Figma','🚀 节点选择','🇭🇰 香港 03 IPLC','MATCH'],
    ['open.spotify.com','Spotify','🚀 节点选择','🇸🇬 新加坡 01','MATCH'],
    ['www.bilibili.com','Safari','DIRECT','DIRECT','GEOIP'],
    ['x.com','Arc','🚀 节点选择','🇭🇰 香港 03 IPLC','DOMAIN-SUFFIX'],
    ['crates.io','cargo','🚀 节点选择','🇭🇰 香港 03 IPLC','DOMAIN-SUFFIX'],
  ]);
  let seed = 7; const rnd = () => (seed = (seed * 16807) % 2147483647) / 2147483647;
  rows.forEach((r, i) => {
    const id = `conn-${connectionIdCounter++}`;
    connections.set(id, {
      id,
      metadata: { host: r[0], sourceIP: '192.168.1.100', sourcePort: 52100 + i * 37,
        destinationIP: `${[104,140,142,151,185][i%5]}.${Math.floor(rnd()*255)}.${Math.floor(rnd()*255)}.${Math.floor(rnd()*255)}`,
        destinationPort: 443, process: r[1], network: i % 4 === 3 ? 'udp' : 'tcp', type: 'HTTPS' },
      upload: Math.floor(rnd() * 900000 + 20000),
      download: Math.floor(rnd() * 48000000 + 300000),
      start: Date.now() - Math.floor(rnd() * 600000),
      chains: r[2] === 'DIRECT' ? ['DIRECT'] : [r[3], r[2]],
      rule: r[4], rulePayload: r[0]
    });
  });
}
initConnections();

// ═══════════════════════════════════════════════════════════════════════════
//  Tauri IPC Handlers — Complete (146 commands)
// ═══════════════════════════════════════════════════════════════════════════

const INVOKE_HANDLERS = {

  // ─── Window Management ─────────────────────────────────────────────
  'show_main_window': () => null,
  'plugin:window|close': () => { window.parent?.postMessage?.({ type: 'zephyr-close' }, '*'); return null; },
  'plugin:window|minimize': () => { window.parent?.postMessage?.({ type: 'zephyr-minimize' }, '*'); return null; },
  'plugin:window|maximize': () => { window.parent?.postMessage?.({ type: 'zephyr-maximize' }, '*'); return null; },
  'plugin:window|is_maximized': () => false,
  'plugin:window|set_title': () => null,
  'plugin:window|set_visible': () => null,
  'plugin:window|is_visible': () => true,
  'plugin:window|set_focus': () => null,

  // ─── Settings ──────────────────────────────────────────────────────
  'get_settings': () => ({ ...settingsState, theme: localStorage.getItem('zephyr-theme') || settingsState.theme }),
  'save_settings': (args) => {
    if (args?.settings) {
      settingsState = { ...settingsState, ...args.settings };
      if (args.settings.theme) localStorage.setItem('zephyr-theme', args.settings.theme);
    }
    return null;
  },
  'set_ui_scale': (args) => { if (args?.scale) uiScale = args.scale; return null; },

  // ─── Proxy Memory ──────────────────────────────────────────────────
  'update_proxy_selection': (args) => {
    if (args?.profileName && args?.nodeName) {
      settingsState.last_proxy_selection = settingsState.last_proxy_selection || {};
      settingsState.last_proxy_selection[args.profileName] = args.nodeName;
    }
    return null;
  },

  // ─── Config Management ─────────────────────────────────────────────
  'list_configs': () => [...MOCK_CONFIG_LIST],
  'read_config': () => ({
    content: `# Mihomo Configuration
mode: ${currentMode}
log-level: info
mixed-port: 7890
external-controller: 127.0.0.1:9090

proxies:
  - name: "香港-01"
    type: ss
    server: hk1.example.com
    port: 443
    cipher: aes-256-gcm
    password: "password"

proxy-groups:
  - name: GLOBAL
    type: select
    proxies:
      - 香港-01
      - DIRECT
`
  }),
  'read_config_file': () => ({ content: '# Mock config file content' }),
  'write_config_file': () => null,
  'update_config': () => null,
  'update_config_url': (args) => {
    const sub = subscriptions.find(s => s.id === args?.id);
    if (sub && args?.url) sub.url = args.url;
    return null;
  },
  'update_subscription_interval': (args) => {
    const item = MOCK_CONFIG_LIST.find(c => c.name === args?.name);
    if (item && args?.interval !== undefined) item.auto_update_interval = args.interval;
    return null;
  },
  'rename_config': (args) => {
    const item = MOCK_CONFIG_LIST.find(c => c.name === args?.old_name);
    if (item && args?.new_name) item.name = args.new_name;
    return null;
  },

  // ─── Core Management ───────────────────────────────────────────────
  'start_core': (args) => {
    coreRunning = true;
    if (args?.configPath) {
      settingsState.last_config = args.configPath;
      const newProxySet = getProxySet(args.configPath);
      proxyState = demoData(newProxySet);
      console.log('[Mock API] Switched proxy set to:', args.configPath, '(nodes:', Object.keys(proxyState.proxies).length, ')');
    }
    return { port: 9090, pid: 12345, secret: 'mock-secret-' + Date.now() };
  },
  'stop_core': () => { coreRunning = false; return null; },
  'get_core_version': () => MOCK_VERSION.version,
  'get_core_uptime': () => 93784,
  'update_core': () => null,
  'get_latest_version': () => ({ version: '1.19.0', name: 'Meta' }),
  'get_latest_client_version': () => ({ version: '2.6.1', download_url: '', notes: '' }),
  // current UI (settings UA builder) expects { verge, mihomo_party, flclash } version strings
  'get_latest_client_versions': () => ({ verge: '2.4.3', mihomo_party: '1.9.5', flclash: '0.8.92' }),
  'set_page_busy': () => null,
  'take_pending_deep_links': () => [],
  'get_tray_icon_mode': () => 'default',
  'update_client': () => null,
  'update_geo_data': () => ({ success: true, message: 'Geo data updated' }),
  'is_machine_key_persisted': () => true,

  // ─── System Proxy ──────────────────────────────────────────────────
  'enable_sysproxy': () => { sysProxyEnabled = true; emitTauriEvent('tray-sysproxy-changed', { enabled: true }); return null; },
  'disable_sysproxy': () => { sysProxyEnabled = false; emitTauriEvent('tray-sysproxy-changed', { enabled: false }); return null; },
  'get_sys_proxy': () => sysProxyEnabled,
  'has_sysproxy_ownership': () => sysProxyEnabled,
  'restore_sys_proxy': () => { sysProxyEnabled = true; emitTauriEvent('tray-sysproxy-changed', { enabled: true }); return null; },

  // ─── Tray ──────────────────────────────────────────────────────────
  'get_tray_status': () => ({ sysProxy: sysProxyEnabled, tun: tunEnabled, mode: currentMode }),
  // mirrors tray.rs get_tray_proxy_status: "stopped" | "tun" | "running"
  'get_tray_proxy_status': () => (tunEnabled ? 'tun' : 'running'),
  'get_tray_menu_state': () => trayMenuState,
  'set_tray_menu_state': (args) => { if (args) Object.assign(trayMenuState, args); return null; },
  'change_tray_icon': () => null,
  'update_tray_full_menu': () => null,
  'update_tray_toggle_states': () => null,

  // ─── TUN ───────────────────────────────────────────────────────────
  'set_tun_enabled': () => { tunEnabled = true; configState.tun = Object.assign({}, configState.tun, { enable: true }); emitTauriEvent('tray-tun-changed', { enabled: true }); return null; },
  'disable_tun_cmd': () => { tunEnabled = false; configState.tun = Object.assign({}, configState.tun, { enable: false }); emitTauriEvent('tray-tun-changed', { enabled: false }); return null; },
  'release_tun_toggle': () => null,
  'restart_core_as_root_cmd': () => null,
  'kill_all_mihomo_as_root_cmd': () => null,
  'grant_linux_tun_permission': () => ({ success: true }),
  'apply_windows_tcp_optimizations': () => ({ success: true }),
  'get_configs': () => ({ tun: tunEnabled, mixed_port: 7890, mode: currentMode }),
  // demo-only: mirrors the Rust switch_mode command (hot-reload the core mode, persist, notify tray)
  'switch_mode': (args) => { const m = (args && args.mode) || 'rule'; currentMode = m; try { configState.mode = m; } catch {} emitTauriEvent('tray-mode-changed', { mode: m }); return m; },

  // ─── Autostart ─────────────────────────────────────────────────────
  'plugin:autostart|enable': () => { autostartEnabled = true; return null; },
  'plugin:autostart|disable': () => { autostartEnabled = false; return null; },
  'plugin:autostart|is_enabled': () => autostartEnabled,

  // ─── Subscriptions ─────────────────────────────────────────────────
  'download_sub': (args) => {
    const name = args?.name;
    const configItem = MOCK_CONFIG_LIST.find(c => c.name === name);
    if (configItem) {
      configItem.last_updated = Math.floor(Date.now() / 1000);
      configItem.modified = new Date().toISOString();
    }
    const sub = subscriptions.find(s => s.id === args?.id);
    if (sub) {
      sub.updated = new Date().toISOString();
      sub.nodes = Math.floor(Math.random() * 20) + 10;
    }
    return { success: true, nodes: sub?.nodes || 0 };
  },
  'download_sub_batch': (args) => {
    const results = [];
    if (args?.items) {
      for (const item of args.items) {
        const configItem = MOCK_CONFIG_LIST.find(c => c.name === item.name);
        if (configItem) {
          configItem.last_updated = Math.floor(Date.now() / 1000);
          configItem.modified = new Date().toISOString();
        }
        results.push({ name: item.name, success: true });
      }
    }
    return results;
  },
  'get_config_url': (args) => {
    const sub = subscriptions.find(s => s.id === args?.id);
    return { url: sub?.url || '' };
  },
  'delete_config': (args) => {
    const idx = subscriptions.findIndex(s => s.id === args?.id);
    if (idx > -1) subscriptions.splice(idx, 1);
    const cfgIdx = MOCK_CONFIG_LIST.findIndex(c => c.name === args?.name);
    if (cfgIdx > -1) MOCK_CONFIG_LIST.splice(cfgIdx, 1);
    return null;
  },
  'fetch_text': (args) => ({ content: '# Fetched content from ' + (args?.url || 'unknown') }),
  'exempt_uwp_apps': () => null,

  // ─── Rule Library ──────────────────────────────────────────────────
  // rule_library.rs rule_list → Vec<RuleFileInfo>
  'rule_list': () => ruleLibrary.map(r => ({ filename: r.name + '.prism.yaml', rule_count: r.rules.length, source: 'local', enabled: true, read_only: false })),
  'rule_read': (args) => ruleLibrary.find(r => r.id === args?.id) || null,
  'rule_extract_from_profile': (args) => {
    const configName = args?.profile || settingsState.last_config;
    const proxySet = getProxySet(configName);
    const extractedRules = [];
    for (const [name, proxy] of Object.entries(proxySet.proxies)) {
      if (proxy.type !== 'Direct' && proxy.type !== 'Reject') {
        extractedRules.push({ type: 'DOMAIN-SUFFIX', payload: `${name.toLowerCase().replace(/[^a-z0-9]/g, '')}.example.com`, proxy: name });
      }
    }
    return { rules: extractedRules };
  },
  'rule_create': (args) => {
    const newRule = {
      id: `rule-${Date.now()}`,
      name: args?.name || '新规则',
      rules: args?.rules || [],
      created: new Date().toISOString()
    };
    ruleLibrary.push(newRule);
    return { id: newRule.id };
  },
  'rule_update': (args) => {
    const rule = ruleLibrary.find(r => r.id === args?.id);
    if (rule) {
      if (args?.name) rule.name = args.name;
      if (args?.rules) rule.rules = args.rules;
    }
    return null;
  },
  'rule_delete': (args) => {
    const idx = ruleLibrary.findIndex(r => r.id === args?.id);
    if (idx > -1) ruleLibrary.splice(idx, 1);
    return null;
  },
  'rule_rename': (args) => {
    const rule = ruleLibrary.find(r => r.id === args?.id);
    if (rule && args?.name) rule.name = args.name;
    return null;
  },
  'RULE_GET_ALL': () => ({ rules: ruleLibrary }),
  'RULE_APPLY_TO_PROFILE': () => ({ success: true }),
  'rule_import_text': (args) => {
    const lines = (args?.text || '').split('\n').filter(l => l.trim());
    const rules = lines.map(l => {
      const parts = l.split(',');
      return { type: parts[0] || 'DOMAIN-SUFFIX', payload: parts[1] || '', proxy: parts[2] || 'GLOBAL' };
    });
    const newRule = { id: `rule-${Date.now()}`, name: args?.name || '导入规则', rules, created: new Date().toISOString() };
    ruleLibrary.push(newRule);
    return { id: newRule.id, count: rules.length };
  },
  'rule_import_file': () => ({ id: `rule-${Date.now()}`, count: 5 }),
  'rule_import_url': () => ({ id: `rule-${Date.now()}`, count: 8 }),
  'rule_group_list': () => ({ groups: ruleGroups.map(g => ({ name: g.name, files: g.rules.map(id => { const r = ruleLibrary.find(x => x.id === id); return r ? r.name + '.prism.yaml' : id; }) })) }),
  'rule_group_create': (args) => {
    const group = { id: `group-${Date.now()}`, name: args?.name || '新分组', rules: args?.rules || [], created: new Date().toISOString() };
    ruleGroups.push(group);
    return { id: group.id };
  },
  'rule_group_rename': (args) => {
    const group = ruleGroups.find(g => g.id === args?.id);
    if (group && args?.name) group.name = args.name;
    return null;
  },
  'rule_group_delete': (args) => {
    const idx = ruleGroups.findIndex(g => g.id === args?.id);
    if (idx > -1) ruleGroups.splice(idx, 1);
    return null;
  },
  'rule_group_move': () => null,
  'rule_get_auto_apply': () => false,
  'rule_set_auto_apply': (args) => { /* store but no-op in mock */ return null; },
  'open_prism_folder': () => getOSPaths(currentOS).config_dir,

  // ─── Override System ───────────────────────────────────────────────
  'override_list': () => [...overrides],
  'override_create': (args) => {
    const ov = {
      id: `ov-${Date.now()}`,
      name: args?.name || '新覆盖',
      ext: args?.ext || '.yaml',
      type: args?.type || 'script',
      enabled: true,
      content: args?.content || '',
      created: new Date().toISOString().slice(0, 10),
    };
    overrides.push(ov);
    return { id: ov.id };
  },
  'override_update': (args) => {
    const ov = overrides.find(o => o.id === args?.id);
    if (ov) {
      if (args?.name !== undefined) ov.name = args.name;
      if (args?.ext !== undefined) ov.ext = args.ext;
      if (args?.type !== undefined) ov.type = args.type;
    }
    return null;
  },
  'override_delete': (args) => {
    const idx = overrides.findIndex(o => o.id === args?.id);
    if (idx > -1) overrides.splice(idx, 1);
    return null;
  },
  'override_get_content': (args) => {
    const ov = overrides.find(o => o.id === args?.id);
    return ov ? ov.content : '';
  },
  'override_set_content': (args) => {
    const ov = overrides.find(o => o.id === args?.id);
    if (ov && args?.content !== undefined) ov.content = args.content;
    return null;
  },
  'override_reorder': (args) => {
    if (args?.ids) {
      const ordered = args.ids.map(id => overrides.find(o => o.id === id)).filter(Boolean);
      overrides.length = 0;
      overrides.push(...ordered);
    }
    return null;
  },
  'override_toggle': (args) => {
    const ov = overrides.find(o => o.id === args?.id);
    if (ov && args?.enabled !== undefined) ov.enabled = args.enabled;
    return null;
  },
  'override_test': (args) => {
    const ov = overrides.find(o => o.id === args?.id);
    return { success: true, id: args?.id, name: ov?.name || '', applied: 0 };
  },
  'override_refresh_remote': (args) => {
    const ov = overrides.find(o => o.id === args?.id);
    if (ov) ov.content = '# Refreshed remote content\n' + (ov.content || '');
    return { success: true };
  },
  'override_apply_all': () => {
    return overrides.filter(o => o.enabled).map(o => ({
      item_id: o.id,
      item_name: o.name,
      success: true,
      error: null
    }));
  },
  'override_export': () => {
    const data = overrides.map(o => ({ name: o.name, ext: o.ext, type: o.type, enabled: o.enabled, content: o.content }));
    return { data: JSON.stringify(data) };
  },
  'override_import': (args) => {
    try {
      const items = JSON.parse(args?.data || '[]');
      let count = 0;
      for (const item of items) {
        overrides.push({
          id: `ov-${Date.now()}-${count}`,
          name: item.name || '导入覆盖',
          ext: item.ext || '.yaml',
          type: item.type || 'script',
          enabled: item.enabled ?? true,
          content: item.content || '',
          created: new Date().toISOString().slice(0, 10),
        });
        count++;
      }
      return { success: true, count };
    } catch {
      return { success: false, count: 0 };
    }
  },

  // ─── Settings (partial) ───────────────────────────────────────────
  'patch_settings': (args) => {
    // current UI sends { patch } (settings.rs patch_settings); older callers sent { settings }
    const patch = args?.patch ?? args?.settings;
    if (patch && typeof patch === 'object') {
      settingsState = { ...settingsState, ...patch };
      if (patch.theme) localStorage.setItem('zephyr-theme', patch.theme);
    }
    return null;
  },
  'update_last_config': (args) => {
    if (args?.config) settingsState.last_config = args.config;
    return null;
  },
  'update_primary_group_preference': (args) => {
    if (args?.group) settingsState.primary_group = args.group;
    return null;
  },

  // ─── Prism Engine ──────────────────────────────────────────────────
  'prism_apply': () => { emitTauriEvent('prism-event', { type: 'applied' }); return null; },
  // prism rebuild → ApplyResult with a confirmed hot reload (main.js handleStartupRebuildResult)
  'prism_rebuild': () => ({ hot_reload_success: true, status: { hot_reload_success: true }, stats: { succeeded: 2, total_patches: 2 }, rule_annotations: [{ index: 0, source: demoText('分流增强') }, { index: 1, source: demoText('分流增强') }] }),
  'prism_status': () => ({ active: false, rules_count: 0 }),
  'prism_list_rules': () => ({ rules: [] }),
  'prism_preview_rules': (args) => ({ rules: [{ type: 'DOMAIN-SUFFIX', payload: 'preview.example.com', proxy: 'GLOBAL' }] }),
  'prism_is_prism_rule': () => false,
  'prism_validate_config': () => ({ valid: true, errors: [] }),
  'prism_start_watching': () => { prismState.watching = true; return null; },
  'prism_stop_watching': () => { prismState.watching = false; return null; },
  'prism_is_watching': () => prismState.watching,
  'prism_get_stats': () => ({ applied: 0, skipped: 0, errors: 0 }),
  'prism_insert_rule': () => null,
  'prism_insert_rule_str': () => null,
  'prism_toggle_group': () => null,
  'prism_trace_report': () => ({ traces: [] }),
  'prism_trace_report_text': () => 'No traces available',
  'prism_list_profiles': () => ({ profiles: prismState.profiles }),
  'prism_get_core_info': () => ({ version: MOCK_VERSION.version, running: coreRunning }),
  'prism_read_raw_profile': () => ({ content: '# Raw profile content' }),

  // ─── Logs ──────────────────────────────────────────────────────────
  // core_log.rs read_core_log → ReadLogResult; mihomo's logfmt lines (log-highlight.js CORE_LINE_RE)
  'read_core_log': (args) => {
    const all = mockCoreLogLines();
    const off = Math.max(0, Number(args?.offset) || 0);
    const lines = off === 0 ? all : [];
    const size = all.join('\n').length + 1;
    return { lines, next_offset: off === 0 ? size : off, file_size: size, has_more: false, rotated: false };
  },

  // ─── File/Folder ───────────────────────────────────────────────────
  'open_config_folder': () => getOSPaths(currentOS).config_dir,

  // ─── Events (Tauri plugin:event) ───────────────────────────────────
  'plugin:event|listen': (args) => {
    // args = { event: string, handler: callbackId }
    // The handler callbackId was registered via transformCallback
    const eventId = `evt-${++eventCounter}`;
    if (args?.event && args?.handler) {
      eventListeners.set(eventId, { event: args.event, callbackId: args.handler });
      console.log('[Mock API] Event listener registered:', args.event, '->', eventId);
    }
    return eventId;
  },
  'plugin:event|unlisten': (args) => {
    if (args?.id) {
      eventListeners.delete(args.id);
    }
    return null;
  },

  // ─── Opener ────────────────────────────────────────────────────────
  'plugin:opener|open_url': () => null,

  // ─── Notifications ─────────────────────────────────────────────────
  'rate_limited_send_notification': (args) => {
    // Show a browser notification as fallback
    if (args?.title && 'Notification' in window) {
      try { new Notification(args.title, { body: args.body || '' }); } catch {}
    }
    return null;
  },

  // ─── Shortcuts ─────────────────────────────────────────────────────
  'rate_limited_register_shortcut': () => null,
  'rate_limited_unregister_shortcut': () => null,

  // ─── Scheduler ─────────────────────────────────────────────────────
  'get_scheduler_status': () => schedulerStatus,
  'trigger_auto_update': () => {
    schedulerStatus.last_run = new Date().toISOString();
    return { success: true };
  },

  // ─── Updater ───────────────────────────────────────────────────────
  'update_subscription_user_agent': () => null,
  'update_subscription_ua': (args) => {
    const item = MOCK_CONFIG_LIST.find(c => c.name === args?.name);
    if (item && args?.ua) item.user_agent = args.ua;
    return null;
  },

  // ─── Misc ──────────────────────────────────────────────────────────
  'smart_config': () => smartConfigData,
  'get_portable_mode': () => false,
  'get_app_version': () => '2.6.1',   // film-v4: the release version (release.yml writes the tag into tauri.conf.json)

  // ─── Smart Proxy Selector ──────────────────────────────────────────
  'smart_score': (args) => ({ name: args?.name || 'node', score: Math.floor(Math.random() * 100) }),
  'smart_config_save': (args) => { if (args) Object.assign(smartConfigData, args); return null; },
  'smart_next_interval': () => 300,
  'smart_rank': () => ({ rankings: Object.keys(proxyState.proxies).slice(0, 5).map(n => ({ name: n, score: Math.floor(Math.random() * 100) })) }),
  'smart_select_best': () => ({ name: Object.keys(proxyState.proxies)[1] || 'DIRECT' }),
  'smart_clear_history': () => { smartConfigData.history = []; return null; },
  'smart_score_at': () => ({ score: 50 }),
  'smart_validate_config': () => ({ valid: true }),
  'smart_scheduler_config': () => ({ interval: 300, enabled: false }),
  'smart_trim_history': () => ({ trimmed: 0 }),

  // ─── Failover ──────────────────────────────────────────────────────
  'failover_report': () => ({ failures: [], recovered: 0 }),
  'failover_get_policy': () => failoverPolicy,
  'failover_set_policy': (args) => { if (args) Object.assign(failoverPolicy, args); return null; },
  'failover_failure_count': () => 0,
  'failover_reset': () => { failoverPolicy = { max_failures: 3, cooldown: 60 }; return null; },

  // ─── KV Store ──────────────────────────────────────────────────────
  'kv_get': (args) => kvStore.get(args?.key) ?? null,
  'kv_set': (args) => { if (args?.key !== undefined) kvStore.set(args.key, args.value); return null; },
  'kv_delete': (args) => { kvStore.delete(args?.key); return null; },
  'kv_keys': () => ({ keys: Array.from(kvStore.keys()) }),

  // ─── Trace Advanced ────────────────────────────────────────────────
  'trace_statistics': () => traceStats,
  'trace_filter_by_source': () => ({ traces: [] }),

  // ─── Plugin System ─────────────────────────────────────────────────
  'plugin_discover': () => ({ plugins: [] }),
  'plugin_load': (args) => { plugins.set(args?.name || 'unknown', { loaded: true }); return null; },
  'plugin_unload': (args) => { plugins.delete(args?.name); return null; },
  'plugin_enable': () => null,
  'plugin_delete': () => null,
  'plugin_list_loaded': () => ({ plugins: Array.from(plugins.keys()) }),
  'plugin_execute_hook': () => ({ result: null }),
  'plugin_list_hooks': () => ({ hooks: [] }),
  'plugin_execute': () => ({ output: '' }),
  'plugin_list_permissions': () => ({ permissions: [] }),
  'plugin_check_permission': () => true,

  // ─── Script Engine ─────────────────────────────────────────────────
  'script_execute': (args) => ({ output: `Executed: ${args?.script || 'unnamed'}`, success: true }),
  'script_validate': () => ({ valid: true, errors: [] }),
  'script_get_sandbox': () => scriptSandbox,
  'script_set_sandbox': (args) => { if (args) Object.assign(scriptSandbox, args); return null; },
  'script_get_limits': () => scriptSandbox.limits,
  'script_set_limits': (args) => { if (args) Object.assign(scriptSandbox.limits, args); return null; },
  'script_grant_plugin': () => null,
  'script_revoke_plugin': () => null,
  'script_check_plugin_permission': () => true,
  'script_is_sandbox_safe': () => true,

  // ─── Network Optimization ──────────────────────────────────────────
  'check_network_optimizations_status': () => ({ applied: false }),
  'apply_network_optimizations': () => ({ success: true }),
  'revert_network_optimizations': () => ({ success: true }),

  // ─── Misc / Logging / Heartbeat / Backup ───────────────────────────
  'heartbeat': () => null,
  'write_frontend_log': () => null,
  'export_backup': () => ({ success: true, count: 1 }),
  'import_backup': () => ({ success: true, count: 1 }),

  // ─── v2.6 UI commands (film-v4 refresh against main 57aa1f5) ────────
  // Core identity / confirmed-runtime admission (lib.rs, runtime_dns.rs, speed_test.rs)
  'get_core_instance_revision': () => 1,
  'speed_test_generation': () => 1,
  'speed_test_ready_generation': () => 1,
  'speed_test_group_owned': () => true,
  'speed_test_port': () => 7899,
  'runtime_dns_ready': () => true,
  'apply_runtime_dns': (args) => { if (args && args.dns) { configState.dns = Object.assign({}, configState.dns, args.dns, { enable: args.enabled !== false }); } return null; },
  'read_confirmed_tunnels': () => [],
  'update_subscription_private_network': () => null,
  'prism_get_last_trace': () => [],
  'prism_insert_rule_available': () => null,
  // TUN (tun_manager.rs): runtime apply + persisted preference
  'apply_runtime_tun': (args) => { const on = !!(args && args.enable); tunEnabled = on; configState.tun = Object.assign({}, configState.tun, { enable: on }); emitTauriEvent('tray-tun-changed', { enabled: on }); return null; },
  'record_tun_enabled': (args) => { const on = !!(args && args.enable); tunEnabled = on; settingsState.tun_enabled = on; configState.tun = Object.assign({}, configState.tun, { enable: on }); return null; },
  'is_process_elevated': () => true,
  'can_elevate_as_self': () => true,
  'restart_as_admin_cmd': () => null,
  // Node switching through the backend (runtime_dns.rs switch_proxy_node / lib.rs switch_global_node)
  'switch_proxy_node': (args) => { const g = proxyState.proxies[args?.group]; if (g && args?.name) g.now = args.name; return null; },
  'switch_global_node': (args) => { const g = proxyState.proxies.GLOBAL; const same = !!(g && g.now === args?.name); if (g && args?.name) g.now = args.name; return same; },
  'is_sysproxy_owned_active': () => sysProxyEnabled,
  // Download speed test (speed_test.rs): progress events every 500 ms, result = SpeedResult (camelCase)
  'speed_test_select_node': (args) => { lastSpeedNode = args?.name ?? null; return null; },
  'speed_test_cancel': () => { speedTestCancelled = true; return null; },
  'speed_test_download': (args) => mockSpeedDownload(args || {}),
  // Exit IP & node details (speed_test.rs ExitIp; snake_case fields, ip-info.com shape)
  'lookup_exit_ip': (args) => mockExitIp(args || {}),
  'lookup_exit_ip_cancel': () => null,
  // Network coordinator (network_coordinator.rs NetworkState)
  'get_network_state': () => ({ interface_type: 'wifi', is_connected: true, ssid: 'Studio-5G' }),
  'notify_network_change': () => null,
  // Misc
  'open_log_folder': () => null,
  'export_logs': () => null,
  'end_update_hold': () => null,
  'get_third_party_licenses': () => 'Zephyr bundles third-party software; see THIRD-PARTY-LICENSES.txt.',
  'get_flatpak_mode': () => false,
  'get_process_icon': () => null,
};

let speedTestCancelled = false;

// Film dataset: a plausible mihomo core log, timestamped relative to page load.
const LOG_T0 = Date.now() - 95_000;
let _coreLog = null;
function mockCoreLogLines() {
  if (_coreLog) return _coreLog;
  const L = (dt, level, msg) => `time="${new Date(LOG_T0 + dt).toISOString()}" level=${level} msg="${msg.replace(/"/g, '\\"')}"`;
  const rows = [
    [0, 'info', 'Start initial configuration in progress'],
    [120, 'info', 'Geodata Loader mode: memconservative'],
    [180, 'info', 'Geosite Matcher implementation: succinct'],
    [420, 'info', 'Initial configuration complete, total time: 412ms'],
    [460, 'info', 'RESTful API listening at: 127.0.0.1:9090'],
    [470, 'info', 'Mixed(http+socks) proxy listening at: 127.0.0.1:7890'],
    [900, 'info', 'Start initial Compatible provider default'],
    [2300, 'info', '[TCP] 127.0.0.1:51822 --> api.anthropic.com:443 match DomainSuffix(anthropic.com) using 🤖 AI 服务[🇯🇵 日本 东京 01]'],
    [2900, 'info', '[TCP] 127.0.0.1:51830 --> github.com:443 match DomainSuffix(github.com) using 🚀 节点选择[🇭🇰 香港 03 IPLC]'],
    [3400, 'info', '[TCP] 127.0.0.1:51836 --> www.youtube.com:443 match GeoSite(youtube) using 🚀 节点选择[🇭🇰 香港 03 IPLC]'],
    [4100, 'info', '[UDP] 127.0.0.1:61402 --> rr3---sn-i3b7kn7s.googlevideo.com:443 match GeoSite(youtube) using 🚀 节点选择[🇭🇰 香港 03 IPLC]'],
    [5200, 'info', '[TCP] 127.0.0.1:51851 --> api.openai.com:443 match DomainSuffix(openai.com) using 🤖 AI 服务[🇯🇵 日本 东京 01]'],
    [6800, 'info', '[TCP] 127.0.0.1:51866 --> registry.npmjs.org:443 match DomainSuffix(npmjs.org) using 🚀 节点选择[🇭🇰 香港 03 IPLC]'],
    [7600, 'info', '[TCP] 127.0.0.1:51870 --> www.bilibili.com:443 match GeoIP(cn) using DIRECT'],
    [9100, 'warning', '[TCP] dial 🇬🇧 英国 伦敦 01 (match RuleSet(ads)/REJECT) to adservice.example.net:443 error: rejected by rule'],
    [11200, 'info', '[TCP] 127.0.0.1:51902 --> www.figma.com:443 match Match using 🚀 节点选择[🇭🇰 香港 03 IPLC]'],
    [13400, 'info', '[TCP] 127.0.0.1:51917 --> open.spotify.com:443 match Match using 🚀 节点选择[🇸🇬 新加坡 01]'],
    [15800, 'info', '[TCP] 127.0.0.1:51933 --> crates.io:443 match DomainSuffix(crates.io) using 🚀 节点选择[🇭🇰 香港 03 IPLC]'],
  ];
  _coreLog = rows.map(([dt, lv, m]) => L(dt, lv, demoText(m)));
  return _coreLog;
}

// backend-event entries for the console's "recent events" card (backend-events.js _handleBackendEvent)
setTimeout(() => {
  const now = Date.now();
  [
    [-61000, 'info', 'Core', 'mihomo started · mixed-port 7890 · controller 127.0.0.1:9090'],
    [-60500, 'info', 'Prism', 'Rules rebuilt: 2 patches applied'],
    [-42000, 'info', 'Subscription', 'subscription updated · 15 nodes'],
    [-12000, 'info', 'Network', 'Wi-Fi Studio-5G connected'],
  ].forEach(([dt, level, module, message]) => emitTauriEvent('backend-event', { level, module, message, timestamp: now + dt }));
}, 1200);
// Deterministic per-node download speeds (bytes/s) for the film dataset.
const SPEED_BPS = demoData({
  '🇭🇰 香港 03 IPLC': 41.8e6, '🇭🇰 香港 01': 27.4e6, '🇭🇰 香港 02': 24.9e6, '🇯🇵 日本 东京 01': 33.6e6, '🇯🇵 日本 大阪 02': 21.3e6,
  '🇸🇬 新加坡 01': 19.7e6, '🇸🇬 新加坡 02': 17.2e6, '🇹🇼 台湾 01': 22.6e6, '🇺🇸 美国 硅谷 01': 12.4e6, '🇺🇸 美国 洛杉矶 02': 10.9e6,
  '🇰🇷 韩国 首尔 01': 18.2e6, '🇬🇧 英国 伦敦 01': 7.6e6,
});
let lastSpeedNode = null;
function mockSpeedDownload({ id, run, maxSecs }) {
  speedTestCancelled = false;
  const node = lastSpeedNode;
  let h = 0; for (const ch of String(node || id || '')) h = (h * 31 + ch.codePointAt(0)) >>> 0;
  const peak = SPEED_BPS[node] || (8e6 + (h % 26000) / 1000 * 1e6);
  const secs = Math.min(3, Math.max(1, Number(maxSecs) || 3));   // demo: a short run, same event cadence as the backend
  return new Promise((resolve) => {
    const t0 = performance.now(); let bytes = 0; let k = 0;
    const tick = () => {
      if (speedTestCancelled) { resolve({ bytes: 0, elapsedMs: Math.round(performance.now() - t0), peakBps: 0, cancelled: true }); return; }
      k++;
      const bps = Math.round(peak * (0.82 + 0.18 * Math.min(1, k / 3)));
      bytes += Math.round(bps / 2);
      emitTauriEvent('speed-test-progress', { id, run: run ?? null, bytes, bps });
      if (k >= secs * 2) { resolve({ bytes, elapsedMs: Math.round(performance.now() - t0), peakBps: Math.round(peak), cancelled: false }); return; }
      setTimeout(tick, 500);
    };
    setTimeout(tick, 500);
  });
}
const EXIT_IPS = {
  HK: { ip: '203.0.113.48', country: 'HK', country_name: 'Hong Kong', continent_name: 'Asia', is_eu: false, region: 'Hong Kong', region_code: 'HK', city: 'Hong Kong', district: 'Kwai Tsing', latitude: 22.3526, longitude: 114.1290, timezone: 'Asia/Hong_Kong', asn: 64512, as_name: 'EXAMPLE-IPLC-HK', isp: 'Example Transit HK', org: 'Example Edge Network', connection_type: 'hosting', user_type: 'hosting' },
  JP: { ip: '198.51.100.23', country: 'JP', country_name: 'Japan', continent_name: 'Asia', is_eu: false, region: 'Tokyo', region_code: '13', city: 'Tokyo', district: 'Minato', latitude: 35.6581, longitude: 139.7516, timezone: 'Asia/Tokyo', asn: 64513, as_name: 'EXAMPLE-NET-JP', isp: 'Example Cloud Japan', org: 'Example Edge Network', connection_type: 'hosting', user_type: 'hosting' },
  SG: { ip: '192.0.2.77', country: 'SG', country_name: 'Singapore', continent_name: 'Asia', is_eu: false, region: 'Singapore', region_code: '01', city: 'Singapore', latitude: 1.2897, longitude: 103.8501, timezone: 'Asia/Singapore', asn: 64514, as_name: 'EXAMPLE-NET-SG', isp: 'Example Cloud Singapore', org: 'Example Edge Network', connection_type: 'hosting', user_type: 'hosting' },
  US: { ip: '198.51.100.141', country: 'US', country_name: 'United States', continent_name: 'North America', is_eu: false, region: 'California', region_code: 'CA', city: 'Los Angeles', latitude: 34.0522, longitude: -118.2437, timezone: 'America/Los_Angeles', asn: 64515, as_name: 'EXAMPLE-NET-US', isp: 'Example Cloud US', org: 'Example Edge Network', connection_type: 'hosting', user_type: 'hosting' },
};
function mockExitIp({ leaf }) {
  const n = String(leaf || lastSpeedNode || '');
  const cc = /日本|Tokyo|Osaka/.test(n) ? 'JP' : /新加坡|Singapore/.test(n) ? 'SG' : /美国|Silicon Valley|Los Angeles/.test(n) ? 'US' : 'HK';
  return new Promise((resolve) => setTimeout(() => resolve({ ...EXIT_IPS[cc], source: 'ip-info.com' }), 450));
}

// ═══════════════════════════════════════════════════════════════════════════
//  Inject into Tauri Internals
// ═══════════════════════════════════════════════════════════════════════════

const _target = window.__DEMO_INTERNALS_TARGET__ || window.__TAURI_INTERNALS__;

const mockInvoke = (cmd, args) => {
  const handler = INVOKE_HANDLERS[cmd];
  if (handler) {
    return Promise.resolve(handler(args));
  }
  console.warn('[Mock API] Unhandled command:', cmd);
  return Promise.resolve(null);
};

const mockTransformCallback = (fn) => {
  if (fn === undefined) {
    // Cleanup callback — return a no-op ID
    return '__mock_cleanup__';
  }
  const id = `__mock_cb_${++callbackCounter}__`;
  callbackStore.set(id, fn);
  return id;
};

if (_target) {
  _target.invoke = mockInvoke;
  _target.transformCallback = mockTransformCallback;
} else {
  window.__TAURI_INTERNALS__ = {
    invoke: mockInvoke,
    transformCallback: mockTransformCallback,
    metadata: { currentWindow: { label: 'main' } },
  };
}

// Expose emitTauriEvent globally for internal use
window.__MOCK_EMIT__ = emitTauriEvent;

// Mark demo environment
window.__AETHER_DEMO__ = true;

// ═══════════════════════════════════════════════════════════════════════════
//  Fetch Interception for Mihomo REST API
// ═══════════════════════════════════════════════════════════════════════════

const originalFetch = window.fetch;

window.fetch = async function(input, init) {
  const url = typeof input === 'string' ? input : input.url;

  // Only intercept mihomo API calls
  if (!url.includes('127.0.0.1:9090') && !url.includes('localhost:9090')) {
    return originalFetch.call(this, input, init);
  }

  const method = (init?.method || 'GET').toUpperCase();
  const path = url.replace(/^https?:\/\/[^/]+/, '');

  console.log('[Mock API] Fetch:', method, path);

  // ─── GET endpoints ─────────────────────────────────────────────────
  if (method === 'GET') {
    if (path === '/proxies' || path.startsWith('/proxies?')) {
      return mockResponse(proxyState);
    }
    if (path === '/configs') {
      return mockResponse(configState);
    }
    if (path === '/rules') {
      return mockResponse(demoData(MOCK_RULES));
    }
    if (path === '/connections') {
      const conns = Array.from(connections.values());
      const totalUp = conns.reduce((sum, c) => sum + c.upload, 0);
      const totalDown = conns.reduce((sum, c) => sum + c.download, 0);
      return mockResponse({
        downloadTotal: totalDown,
        uploadTotal: totalUp,
        connections: conns
      });
    }
    if (path === '/version') {
      return mockResponse(MOCK_VERSION);
    }
    // film-v4: GET /proxies/:name (api.js readProxyRecord → exit IP / node details), with a stable adapter id
    if (path.startsWith('/proxies/') && !path.includes('/delay')) {
      let nm = ''; try { nm = decodeURIComponent(path.slice('/proxies/'.length).split('?')[0]); } catch (e) {}
      const rec = proxyState.proxies && proxyState.proxies[nm];
      if (!rec) return new Response(JSON.stringify({ message: 'resource not found' }), { status: 404, headers: { 'Content-Type': 'application/json' } });
      let h = 0; for (const c of nm) h = (h * 31 + c.codePointAt(0)) >>> 0;
      return mockResponse({ ...rec, id: rec.id || `adapter-${h.toString(16)}` });
    }
    if (path.includes('/delay')) {
      let nm = ''; try { nm = decodeURIComponent(path.split('/')[2] || ''); } catch(e) {}
      const base = (proxyState.proxies && proxyState.proxies[nm] && proxyState.proxies[nm].history && proxyState.proxies[nm].history[0]) ? proxyState.proxies[nm].history[0].delay : 120;
      let h = 0; for (const c of nm) h = (h * 31 + c.charCodeAt(0)) % 997;
      const delay = Math.max(8, base - 6 + (h % 9));
      await new Promise(r => setTimeout(r, 180 + (h % 7) * 70));
      return mockResponse({ delay });
    }

    // ─── Traffic Stream (JSON format — critical fix) ─────────────────
    if (path === '/traffic') {
      const encoder = new TextEncoder();
      const stream = new ReadableStream({
        start(controller) {
          const interval = setInterval(() => {
            const tick = generateTrafficTick();
            // CRITICAL: Must be valid JSON, one object per line
            // websocket.js processLine() calls JSON.parse(trimmed)
            const json = JSON.stringify({ up: tick.up, down: tick.down }) + '\n';
            controller.enqueue(encoder.encode(json));
          }, 1000);
          setTimeout(() => { clearInterval(interval); controller.close(); }, 300000);
        }
      });
      return new Response(stream, {
        headers: { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' }
      });
    }

    // ─── Log Stream ──────────────────────────────────────────────────
    if (path === '/logs') {
      const encoder = new TextEncoder();
      const stream = new ReadableStream({
        start(controller) {
          const interval = setInterval(() => {
            const log = generateLogLine();
            // Log stream also expects JSON format
            const json = JSON.stringify({ type: 'info', payload: log }) + '\n';
            controller.enqueue(encoder.encode(json));
          }, 2000);
          setTimeout(() => { clearInterval(interval); controller.close(); }, 300000);
        }
      });
      return new Response(stream, {
        headers: { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' }
      });
    }
  }

  // ─── PUT endpoints ─────────────────────────────────────────────────
  if (method === 'PUT') {
    if (path.startsWith('/proxies/') && path.includes('/delay')) {
      return mockResponse({ delay: Math.floor(Math.random() * 300 + 50) });
    }
    if (path.startsWith('/proxies/') && !path.includes('/delay')) {
      const proxyName = decodeURIComponent(path.replace(/^\/proxies\//, ''));
      try {
        const body = JSON.parse(init?.body || '{}');
        const selectedName = body.name;
        if (selectedName && proxyState.proxies[proxyName]) {
          proxyState.proxies[proxyName].now = selectedName;
          selectedProxy = selectedName;
          // Emit tray event for proxy change
          emitTauriEvent('tray-proxy-changed', { group: proxyName, name: selectedName });
        }
      } catch {}
      return mockResponse(null);
    }
    if (path.startsWith('/configs')) {
      try {
        const body = JSON.parse(init?.body || '{}');
        if (body.mode) {
          currentMode = body.mode;
          emitTauriEvent('tray-mode-changed', { mode: currentMode });
        }
        Object.assign(configState, body);
      } catch {}
      return mockResponse(null);
    }
  }

  // ─── PATCH endpoints ───────────────────────────────────────────────
  if (method === 'PATCH') {
    if (path === '/configs') {
      try {
        const body = JSON.parse(init?.body || '{}');
        if (body.mode) {
          currentMode = body.mode;
          emitTauriEvent('tray-mode-changed', { mode: currentMode });
        }
        if (body.tun) {
          tunEnabled = body.tun.enable === true;
        }
        Object.assign(configState, body);
      } catch {}
      return mockResponse(null);
    }
  }

  // ─── DELETE endpoints ──────────────────────────────────────────────
  if (method === 'DELETE') {
    if (path.startsWith('/connections/')) {
      const connId = path.replace(/^\/connections\//, '');
      connections.delete(connId);
      return mockResponse(null);
    }
    if (path === '/connections') {
      connections.clear();
      // film-v4: like a real client, the apps reconnect a moment later (a mode switch closes every connection)
      clearTimeout(window.__demoReconnect);
      window.__demoReconnect = setTimeout(() => { if (connections.size === 0) initConnections(); }, 1200);
      return mockResponse(null);
    }
  }

  return mockResponse(null);
};

function mockResponse(data) {
  return new Response(JSON.stringify(data), {
    status: 200,
    headers: { 'Content-Type': 'application/json' }
  });
}

// ═══════════════════════════════════════════════════════════════════════════
//  Simulated Periodic Events
// ═══════════════════════════════════════════════════════════════════════════

// Simulate core-download-status event (progress)
setTimeout(() => {
  emitTauriEvent('core-download-status', { status: 'done', progress: 100 });
}, 2000);

console.log(`[Mock API] v3 initialized — ${Object.keys(INVOKE_HANDLERS).length} handlers, event system active, JSON traffic stream`);
