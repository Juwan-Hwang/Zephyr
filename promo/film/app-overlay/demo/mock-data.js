/**
 * Zephyr Demo — Comprehensive Mock Data
 */

const OS_PATHS = {
  windows: { config_dir: 'C:\\Users\\Demo\\.config\\mihomo', config_file: 'C:\\Users\\Demo\\.config\\mihomo\\config.yaml' },
  macos: { config_dir: '/Users/demo/.config/mihomo', config_file: '/Users/demo/.config/mihomo/config.yaml' },
  linux: { config_dir: '/etc/mihomo', config_file: '/etc/mihomo/config.yaml' },
};
export const getOSPaths = (os) => OS_PATHS[os] || OS_PATHS.windows;

// ═══════════════════════════════════════════════════════════════════════════
//  Proxy data per profile — each subscription has different nodes
// ═══════════════════════════════════════════════════════════════════════════

const PROXY_SETS = {
  'config.yaml': {
    proxies: {"GLOBAL": {"name": "GLOBAL", "type": "Selector", "now": "🚀 节点选择", "all": ["🚀 节点选择", "♻️ 自动选择", "🇭🇰 香港 01", "🇭🇰 香港 02", "🇭🇰 香港 03 IPLC", "🇯🇵 日本 东京 01", "🇯🇵 日本 大阪 02", "🇸🇬 新加坡 01", "🇸🇬 新加坡 02", "🇹🇼 台湾 01", "🇺🇸 美国 硅谷 01", "🇺🇸 美国 洛杉矶 02", "🇰🇷 韩国 首尔 01", "🇬🇧 英国 伦敦 01", "DIRECT"]}, "🚀 节点选择": {"name": "🚀 节点选择", "type": "Selector", "now": "🇭🇰 香港 03 IPLC", "all": ["♻️ 自动选择", "🇭🇰 香港 01", "🇭🇰 香港 02", "🇭🇰 香港 03 IPLC", "🇯🇵 日本 东京 01", "🇯🇵 日本 大阪 02", "🇸🇬 新加坡 01", "🇸🇬 新加坡 02", "🇹🇼 台湾 01", "🇺🇸 美国 硅谷 01", "🇺🇸 美国 洛杉矶 02", "🇰🇷 韩国 首尔 01", "🇬🇧 英国 伦敦 01", "DIRECT"]}, "♻️ 自动选择": {"name": "♻️ 自动选择", "type": "URLTest", "now": "🇭🇰 香港 03 IPLC", "all": ["🇭🇰 香港 01", "🇭🇰 香港 02", "🇭🇰 香港 03 IPLC", "🇯🇵 日本 东京 01", "🇯🇵 日本 大阪 02", "🇸🇬 新加坡 01", "🇸🇬 新加坡 02", "🇹🇼 台湾 01", "🇺🇸 美国 硅谷 01", "🇺🇸 美国 洛杉矶 02", "🇰🇷 韩国 首尔 01", "🇬🇧 英国 伦敦 01"], "history": [{"delay": 21}]}, "🤖 AI 服务": {"name": "🤖 AI 服务", "type": "Selector", "now": "🇯🇵 日本 东京 01", "all": ["🇯🇵 日本 东京 01", "🇺🇸 美国 硅谷 01", "🇸🇬 新加坡 01"]}, "🇭🇰 香港 01": {"name": "🇭🇰 香港 01", "type": "Shadowsocks", "udp": true, "history": [{"delay": 38}]}, "🇭🇰 香港 02": {"name": "🇭🇰 香港 02", "type": "Trojan", "udp": true, "history": [{"delay": 42}]}, "🇭🇰 香港 03 IPLC": {"name": "🇭🇰 香港 03 IPLC", "type": "VLESS", "udp": true, "history": [{"delay": 21}]}, "🇯🇵 日本 东京 01": {"name": "🇯🇵 日本 东京 01", "type": "VMess", "udp": true, "history": [{"delay": 64}]}, "🇯🇵 日本 大阪 02": {"name": "🇯🇵 日本 大阪 02", "type": "Hysteria2", "udp": true, "history": [{"delay": 58}]}, "🇸🇬 新加坡 01": {"name": "🇸🇬 新加坡 01", "type": "Trojan", "udp": true, "history": [{"delay": 76}]}, "🇸🇬 新加坡 02": {"name": "🇸🇬 新加坡 02", "type": "VLESS", "udp": true, "history": [{"delay": 81}]}, "🇹🇼 台湾 01": {"name": "🇹🇼 台湾 01", "type": "Shadowsocks", "udp": true, "history": [{"delay": 47}]}, "🇺🇸 美国 硅谷 01": {"name": "🇺🇸 美国 硅谷 01", "type": "VLESS", "udp": true, "history": [{"delay": 152}]}, "🇺🇸 美国 洛杉矶 02": {"name": "🇺🇸 美国 洛杉矶 02", "type": "Hysteria2", "udp": true, "history": [{"delay": 139}]}, "🇰🇷 韩国 首尔 01": {"name": "🇰🇷 韩国 首尔 01", "type": "TUIC", "udp": true, "history": [{"delay": 55}]}, "🇬🇧 英国 伦敦 01": {"name": "🇬🇧 英国 伦敦 01", "type": "Trojan", "udp": true, "history": [{"delay": 198}]}, "DIRECT": {"name": "DIRECT", "type": "Direct", "udp": true, "history": [{"delay": 2}]}, "REJECT": {"name": "REJECT", "type": "Reject", "udp": false, "history": []}}
  },
  'subscription.yaml': {
    proxies: {
      GLOBAL: { name: 'GLOBAL', type: 'Selector', now: '🇹🇼 台湾-02', all: ['🇹🇼 台湾-02', '🇰🇷 韩国-首尔-01', '🇯🇵 日本-大阪-01', '🇩🇪 德国-法兰克福-01', '🇬🇧 英国-伦敦-01', '🇫🇷 法国-巴黎-01', '🇨🇦 加拿大-多伦多-01', 'DIRECT'] },
      '🇹🇼 台湾-02': { name: '🇹🇼 台湾-02', type: 'Shadowsocks', udp: true, history: [{ delay: 45 }] },
      '🇰🇷 韩国-首尔-01': { name: '🇰🇷 韩国-首尔-01', type: 'VMess', udp: true, history: [{ delay: 72 }] },
      '🇯🇵 日本-大阪-01': { name: '🇯🇵 日本-大阪-01', type: 'Trojan', udp: true, history: [{ delay: 55 }] },
      '🇩🇪 德国-法兰克福-01': { name: '🇩🇪 德国-法兰克福-01', type: 'VLESS', udp: true, history: [{ delay: 210 }] },
      '🇬🇧 英国-伦敦-01': { name: '🇬🇧 英国-伦敦-01', type: 'Shadowsocks', udp: true, history: [{ delay: 195 }] },
      '🇫🇷 法国-巴黎-01': { name: '🇫🇷 法国-巴黎-01', type: 'VMess', udp: true, history: [{ delay: 220 }] },
      '🇨🇦 加拿大-多伦多-01': { name: '🇨🇦 加拿大-多伦多-01', type: 'Trojan', udp: true, history: [{ delay: 185 }] },
      DIRECT: { name: 'DIRECT', type: 'Direct', udp: true, history: [{ delay: 5 }] },
      REJECT: { name: 'REJECT', type: 'Reject', udp: false, history: [] },
    }
  },
  'backup-sub.yaml': {
    proxies: {
      GLOBAL: { name: 'GLOBAL', type: 'Selector', now: '🇺🇸 美国-洛杉矶-01', all: ['🇺🇸 美国-洛杉矶-01', '🇺🇸 美国-纽约-01', '🇦🇺 澳大利亚-悉尼-01', '🇮🇳 印度-孟买-01', '🇧🇷 巴西-圣保罗-01', '🇮🇳 印度-孟买-01', 'DIRECT'] },
      '🇺🇸 美国-洛杉矶-01': { name: '🇺🇸 美国-洛杉矶-01', type: 'VLESS', udp: true, history: [{ delay: 165 }] },
      '🇺🇸 美国-纽约-01': { name: '🇺🇸 美国-纽约-01', type: 'Shadowsocks', udp: true, history: [{ delay: 180 }] },
      '🇦🇺 澳大利亚-悉尼-01': { name: '🇦🇺 澳大利亚-悉尼-01', type: 'VMess', udp: true, history: [{ delay: 280 }] },
      '🇮🇳 印度-孟买-01': { name: '🇮🇳 印度-孟买-01', type: 'Trojan', udp: true, history: [{ delay: 310 }] },
      '🇧🇷 巴西-圣保罗-01': { name: '🇧🇷 巴西-圣保罗-01', type: 'VLESS', udp: true, history: [{ delay: 350 }] },
      DIRECT: { name: 'DIRECT', type: 'Direct', udp: true, history: [{ delay: 5 }] },
      REJECT: { name: 'REJECT', type: 'Reject', udp: false, history: [] },
    }
  }
};

export const MOCK_PROXIES = PROXY_SETS['config.yaml'];

export function getProxySet(configName) {
  return PROXY_SETS[configName] || PROXY_SETS['config.yaml'];
}

export const MOCK_CONFIG = {
  mode: 'rule', 'log-level': 'info', 'mixed-port': 7890, 'allow-lan': false,
  'external-controller': '127.0.0.1:9090', secret: '',
  tun: { enable: false, stack: 'system', 'auto-route': true },
  dns: { enable: true, 'fake-ip-range': '198.18.0.1/16', nameserver: ['223.5.5.5'] }
};

export const MOCK_RULES = {
  rules: [
    { type: 'DOMAIN-SUFFIX', payload: 'openai.com', proxy: '🤖 AI 服务' },
    { type: 'DOMAIN-SUFFIX', payload: 'google.com', proxy: '🎯 流媒体' },
    { type: 'GEOIP', payload: 'CN', proxy: 'DIRECT' },
    { type: 'MATCH', payload: '', proxy: 'GLOBAL' },
  ]
};

export const MOCK_SETTINGS = {
  last_config: 'config.yaml', auto_start: false, language: 'zh-CN', theme: 'dark'
};

export const MOCK_VERSION = { meta: true, version: '1.19.0' };

// film-v4: timestamps relative to now; the active profile carries a subscription-userinfo header
// (sub_info, utils/sub-info.js) so the console's usage card shows real-looking numbers.
const _NOW_S = Math.floor(Date.now() / 1000);
export const MOCK_CONFIG_LIST = [
  { name: 'config.yaml', size: 48213, modified: new Date((_NOW_S - 3 * 3600) * 1000).toString(), is_active: true, url_display: 'https://sub.example.com/api/v1/client/subscribe', last_updated: _NOW_S - 3 * 3600, auto_update_interval: 43200, node_count: 15,
    sub_info: `upload=2952790016; download=58411892736; total=214748364800; expire=${_NOW_S + 187 * 86400}` },
  { name: 'subscription.yaml', size: 1024, modified: new Date((_NOW_S - 2 * 86400) * 1000).toString(), is_active: false, url_display: 'https://example.com/subscription', last_updated: _NOW_S - 2 * 86400, auto_update_interval: 86400 },
  { name: 'backup-sub.yaml', size: 2048, modified: new Date((_NOW_S - 9 * 86400) * 1000).toString(), is_active: false, url_display: 'https://backup.example.com/sub', last_updated: _NOW_S - 9 * 86400, auto_update_interval: 0 }
];

// Traffic generator (smooth, deterministic)
let trafficCounter = 0;
export const generateTrafficTick = () => {
  const k = trafficCounter++;
  const w = 0.5 + 0.5 * Math.sin(k * 0.55) * Math.cos(k * 0.21);
  const burst = (k % 9 === 4) ? 1.35 : 1;
  return { up: Math.floor((420000 + 380000 * w) * burst), down: Math.floor((8600000 + 7400000 * w) * burst) };
};

// Log generator
export const generateLogLine = () => {
  const domains = ['google.com', 'github.com', 'api.openai.com'];
  const domain = domains[Math.floor(Math.random() * domains.length)];
  return `[INFO] ${new Date().toISOString()} connection: ${domain} => 日本-东京-01`;
};


// ═══════════════════════════════════════════════════════════════════════════
//  film-v4: English dataset for the English cut (footage2-en)
//  The v3 English footage used English node/group/override names; that dataset
//  was not committed, so it lives here now. Active when the page's language is
//  English (localStorage 'lang', else navigator.language) at mock load time.
// ═══════════════════════════════════════════════════════════════════════════
export const DEMO_EN = /^en\b/i.test((typeof localStorage !== 'undefined' && localStorage.getItem('lang')) || (typeof navigator !== 'undefined' && navigator.language) || '');
// longest first, so '日本 东京' wins over '日本'
const EN_NAMES = [
  ['🚀 节点选择', '🚀 Node Select'], ['♻️ 自动选择', '♻️ Auto Select'], ['🤖 AI 服务', '🤖 AI Services'], ['🎯 流媒体', '🎯 Streaming'],
  ['香港 03 IPLC', 'Hong Kong 03 IPLC'], ['日本 东京', 'Tokyo'], ['日本 大阪', 'Osaka'], ['美国 硅谷', 'Silicon Valley'], ['美国 洛杉矶', 'Los Angeles'],
  ['韩国 首尔', 'Seoul'], ['英国 伦敦', 'London'], ['香港', 'Hong Kong'], ['新加坡', 'Singapore'], ['台湾', 'Taiwan'],
  ['日本-大阪', 'Osaka'], ['日本-东京', 'Tokyo'], ['韩国-首尔', 'Seoul'], ['德国-法兰克福', 'Frankfurt'], ['英国-伦敦', 'London'], ['法国-巴黎', 'Paris'],
  ['加拿大-多伦多', 'Toronto'], ['美国-洛杉矶', 'Los Angeles'], ['美国-纽约', 'New York'], ['澳大利亚-悉尼', 'Sydney'], ['印度-孟买', 'Mumbai'], ['巴西-圣保罗', 'São Paulo'],
  ['分流增强', 'Split Enhancer'], ['广告拦截', 'Ad Block'], ['AI 服务规则', 'AI Services Rules'], ['流媒体规则', 'Streaming Rules'], ['默认分组', 'Default Group'],
  ['默认订阅', 'Default Subscription'], ['备用订阅', 'Backup Subscription'],
];
/** Translate the film dataset's Chinese names when the English cut is recorded (identity otherwise). */
export function demoText(str) {
  if (!DEMO_EN || typeof str !== 'string') return str;
  let out = str;
  for (const [zh, en] of EN_NAMES) out = out.split(zh).join(en);
  return out;
}
/** Deep-translate a JSON-able value. */
export function demoData(v) { return DEMO_EN ? JSON.parse(demoText(JSON.stringify(v))) : v; }
