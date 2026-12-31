<div align="center">

<h1>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="apps/desktop/src-tauri/icons/lockup-white.svg">
  <img src="apps/desktop/src-tauri/icons/lockup.svg" alt="Zephyr 多内核桌面代理客户端" width="420">
</picture>
</h1>

**安全至上 · 极简美学 · 轻量高效**

*多内核桌面代理客户端，默认使用 Mihomo。*

[![Stars](https://badgen.net/github/stars/Juwan-Hwang/Zephyr?icon=github&color=blue)](https://github.com/Juwan-Hwang/Zephyr/stargazers)
[![Release](https://badgen.net/github/release/Juwan-Hwang/Zephyr?icon=git&color=cyan)](https://github.com/Juwan-Hwang/Zephyr/releases)
[![License](https://badgen.net/badge/license/MIT/blue)](https://github.com/Juwan-Hwang/Zephyr/blob/main/LICENSE)
[![Platform](https://badgen.net/badge/Platform//Windows%20%7C%20macOS%20%7C%20Linux%20%7C%20ARM64/08C)](https://github.com/Juwan-Hwang/Zephyr/releases)
[![Downloads](https://img.shields.io/github/downloads/Juwan-Hwang/Zephyr/total.svg?style=flat&label=Downloads&color=08C&labelColor=555)](https://github.com/Juwan-Hwang/Zephyr/releases)
[![Security](https://badgen.net/badge/Security/CodeQL%20%7C%20Semgrep%20%7C%20cargo--deny%20%7C%20Clippy/green)](https://github.com/Juwan-Hwang/Zephyr/wiki/Security)
[![Rust Tests](https://img.shields.io/badge/dynamic/json?url=https://gist.githubusercontent.com/Juwan-Hwang/6f7cfd1b6927a9a224ffe8cb21f5e9d4/raw/rust-tests.json&query=$.message&label=Rust%20Tests&color=3C1&style=flat&labelColor=555)](https://github.com/Juwan-Hwang/Zephyr/actions)
[![JS Tests](https://img.shields.io/badge/dynamic/json?url=https://gist.githubusercontent.com/Juwan-Hwang/6f7cfd1b6927a9a224ffe8cb21f5e9d4/raw/js-tests.json&query=$.message&label=JS%20Tests&color=3C1&style=flat&labelColor=555)](https://github.com/Juwan-Hwang/Zephyr/actions)
[![Tauri](https://badgen.net/badge/Tauri/v2/24c8db)](https://tauri.app)
[![Rust](https://badgen.net/badge/Rust/1.95+/dea584)](https://www.rust-lang.org/)
[![OpenSSF Best Practices](https://www.bestpractices.dev/projects/13752/badge)](https://www.bestpractices.dev/projects/13752)

[简体中文](README.md) | [English](README_en.md)

</div>

---

## 快速上手

**五分钟，从零到通：**

1. **下载** — 前往 [GitHub Releases](https://github.com/Juwan-Hwang/Zephyr/releases) 获取最新版本
2. **安装** — 运行安装程序（便携版则解压即可）
3. **导入** — 通过 URL或文件添加订阅
4. **选节点** — 从列表中选定一个代理节点
5. **开代理** — 开启系统代理或 TUN 模式

至此，你的流量已通过所选节点转发。

> **透明声明**：本项目全部内容由 AI 生成（包括这段文字）。安全措施已部署——详见[安全设计](#安全设计)——但安全性、稳定性与性能均不应被视为已经充分验证。使用前请自行评估风险。如发现安全问题，欢迎提交 Issue。

---

## 演示视频

https://github.com/user-attachments/assets/a78d92ad-3b84-4696-bad3-3a069045a6bb

---

## 何以 Zephyr？

Zephyr 起于一念之不忿。市面上的 Mihomo GUI，竟无符合我审美的。故动手“vibe coding”。

**视觉体验。** 毛玻璃卡片，渐变图标，深色模式，动画细节，疏密有致的排版。一个代理客户端，应当是设计出来的，而非拼凑出来的。

**安全边界。** 订阅、配置、脚本、文件、更新、深链——每一处入口都有明确的约束。纵深设防。

**规则能力。** Prism Engine 带来声明式规则补丁、智能节点选择与脚本沙箱。更强的能力，更少的复杂。

完整功能清单见 [FEATURES.md](FEATURES.md)。

---

## 社区成长

Zephyr 正受到开发者与用户的关注。

<a href="https://www.star-history.com/?repos=Juwan-Hwang%2FZephyr&type=timeline&legend=top-left">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=Juwan-hwang/zephyr&type=date&theme=dark&legend=top-left&sealed_token=-MfgZENBGQk33mqI72bPomo_DYnwV5HR5eEIQ3-amxVkrI6KWYmyTSKoBY1pIqD1dkB8kBEUK__Vobo7d9jG765hv-V-ssqUn3v-A4PiBZigzHC5BmSv6w" />
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=Juwan-hwang/zephyr&type=date&legend=top-left&sealed_token=-MfgZENBGQk33mqI72bPomo_DYnwV5HR5eEIQ3-amxVkrI6KWYmyTSKoBY1pIqD1dkB8kBEUK__Vobo7d9jG765hv-V-ssqUn3v-A4PiBZigzHC5BmSv6w" />
    <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=Juwan-hwang/zephyr&type=date&legend=top-left&sealed_token=-MfgZENBGQk33mqI72bPomo_DYnwV5HR5eEIQ3-amxVkrI6KWYmyTSKoBY1pIqD1dkB8kBEUK__Vobo7d9jG765hv-V-ssqUn3v-A4PiBZigzHC5BmSv6w" width="450" />
  </picture>
</a>

---

## 功能特性

### 核心能力

- **内核管理** — 默认使用 Mihomo，按需安装 sing-box 和 Xray 扩展
- **多配置管理** — 创建、编辑、切换 YAML 配置
- **订阅管理** — URL、文件、拖拽导入，Base64 自动解码
- **代理模式切换** — 规则、全局、直连三种模式
- **系统代理** — Windows / macOS / Linux 原生系统代理管理
- **TUN 模式** — 系统级代理
- **连接与流量** — 实时连接列表、连接关闭、上下行速度、历史趋势

### 选择与切换内核

在**设置 → 内核**查看运行状态、配置覆盖和全局默认值。Full 仅随附 Mihomo，Lite 需已有内核资源。扩展独立运行。安装固定版本时，Zephyr 按 [kernels.toml](kernels.toml) 中的 SHA-256 校验下载包、可执行文件与配套库。更新到上游最新版时，Zephyr 用 GitHub 发布信息中的 SHA-256 校验下载包，再在本地计算解包文件的摘要。需要固定版本的运行模式可能拒绝这类更新。已安装不代表当前配置可用，本机握手成功也不代表外网可达。

- **托管配置**：从 Mihomo YAML 或订阅开始。有配置覆盖时，修改全局默认值不会切换当前内核。临时试用可选“仅切换，不改偏好”。可用选项取决于平台、权限和当前会话。
- **预览**：缺少扩展时可能触发下载。确认前请检查受影响的规则、节点选择和重连提示。跨进程切换可能中断现有连接。若显示“撤销上次切换”，撤销时仍需重新验证旧配置。
- **原生配置**：“原样运行 sing-box 配置”保留文件原始字节。仅选择可信文件，尤其要检查网络访问和外部日志输出。原生运行不自动设置系统代理，不提供托管 TUN 或提权；部分控制不可用。
- **按需辅助内核**：Windows、macOS 和 Linux 默认开启，可在内核设置中关闭。Mihomo 使用需要补齐节点的 TCP 配置时须已安装并核验 sing-box。只有选中或命中依赖节点才启动辅助进程，无会话和待处理请求且空闲 60 秒后回收。关闭会断开辅助连接；辅助核故障不回落直连。自动订阅可能追加一次 SFM 请求；只需首答时请选择仅主请求。

系统代理仅影响遵循代理设置的应用。Windows、macOS 和 Linux 的托管 TUN 默认启用全机断线保护。`protect_during_disconnect` 为 `true` 时必须建立系统保护，`false` 则明确关闭。无法核实时拒绝启动和下载。保护会在内核或界面退出后继续阻断直连；请在内核状态中确认解除后再卸载。解除会保存 `false`。

Windows 和 macOS 使用 v11 宿主协议，Linux 断线保护使用 v12。Windows 使用 WFP，全机保护绑定到启用它的账户。服务信任该账户下的进程，桌面确认框不能阻止同一账户的其他程序解除保护。切换到其他账户使用托管 TUN 前，请先用原账户解除保护。macOS 要求标准 PF 通配锚且无遗留状态；Linux 需要 nftables、cgroup v2、pkexec 和 root 安装的 `/usr/libexec/zephyr-service`（deb/rpm 随包，AppImage 需另装）。首次启用前请先安装内核并保留本地恢复入口。测试范围与中断测量见[本地验证说明](bench/kernel/README.md)。

Linux Full 版升级后，如果已启用 TUN 但本地 Mihomo 和固定版本不符，可在启动受阻时点“重试”。确认后会离线恢复随包版本并请求网络权限，可能降级 Mihomo。原文件保留在 `core/before-protected-tun-*/`，无需解除断线保护。

### Prism Engine

Zephyr 内置基于 `clash-prism-*` crate 的规则引擎，用以增强 Mihomo 的配置能力：

| 特性 | 说明 |
|------|------|
| **声明式规则补丁** | `.prism.yaml` 支持 `$prepend`、`$append`、`$filter`、`$override` 及 `__when__` 条件 |
| **规则库管理** | 增删改查、分组、导入、自动应用、文件监听 |
| **智能节点选择** | 基于延迟、成功率、稳定性的 EMA 评分与自适应调度 |
| **Failover** | 节点故障时自动切换，支持阈值、冷却与回退策略 |
| **脚本沙箱** | QuickJS 执行环境，设有时间、内存、字符串长度、循环与递归等资源限制 |
| **插件系统** | 插件发现、加载、生命周期钩子及细粒度权限控制 |
| **Override 系统** | Prism DSL + JavaScript 双引擎配置覆写，全局/逐配置作用域，拖拽排序，导入/导出 |
| **KV 存储** | 持久化键值存储 |

### 安全设计

Zephyr 采用纵深防御策略：

| 层级 | 防护手段 | 实现方式 |
|------|----------|----------|
| **加密** | 机器绑定加密 | 以硬件指纹派生密钥加密订阅元数据；代理配置支持可选加密（v2.3.7+） |
| **网络** | SSRF 防护 | 订阅与规则 URL 下载前进行 DNS 验证；重定向至内网地址将被拦截 |
| **网络** | DNS 路由 | 托管 Mihomo TUN 使用 `dns-hijack` 处理匹配的 DNS 请求 |
| **配置** | 配置清洗 | 递归移除危险 YAML 字段，限制 provider 路径遍历 |
| **脚本** | 运行时隔离 | 脚本运行时不提供网络、文件系统、子进程与 Worker 等宿主 API，并受时间、内存等资源限制约束 |
| **输入** | 输入验证 | IPC 命令入口进行长度、格式及 UTF-8 安全校验 |
| **限流** | 双重限流 | 常规命令固定冷却 + Prism 命令滑动窗口 |
| **文件** | 文件安全 | 安全权限、UUID 临时文件、压缩包路径遍历防护、符号链接拒绝、压缩炸弹检测 |
| **更新** | 更新完整性 | SHA256 校验 + Minisign Ed25519 签名验证、可信主机限制、原子更新与自动回滚 |
| **深链** | 深链安全 | 限制 `clash://` 协议入口与 URL scheme |
| **构建** | CSP 与加固 | 限制脚本与连接来源，release 启用 LTO、strip、`panic=abort` |

### 系统集成

- 系统托盘状态图标与快捷菜单
- 全局快捷键：窗口唤出、系统代理、TUN、代理模式切换
- `clash://` 深链订阅导入
- Windows UWP 环回免除
- Mihomo 核心、GeoIP / GeoSite 数据及 Zephyr 客户端更新
- 开机自启、系统通知、配置目录打开

### 网络优化

- 三层优化体系：Mihomo 配置默认值（tcp-concurrent、keep-alive、fake-ip 持久化）+ OS TCP 调优（Fast Open、ECN、buffer）+ DNS 优化
- 独立 UI：手动 Apply / Revert / Status 查看
- Linux 持久化至 `/etc/sysctl.d/`

### 轻量模式

- 关闭窗口时销毁 WebView 释放内存，仅保留系统托盘
- 设置入口：Settings → General → Lightweight Mode

### UI / UX

- 透明无边框窗口，自定义标题栏
- **UI 缩放**：1x – 1.5x 界面缩放，适配不同分辨率
- 虚拟滚动日志，分级过滤，正则搜索
- CodeMirror 6 编辑器，支持 Prism DSL 语法高亮与补全
- 代理节点卡片 3D 交互效果
- 主题系统：预设主题与自定义颜色
- i18n：14 种语言（en、zh、ja、ko、ru、es、fa、tk、my、ar、ur、sw、tr、vi），RTL 布局支持，CLDR 复数规则验证
- 前端事件总线、集中式状态与缓存层

---

## 技术栈

| 层级 | 技术 | 说明 |
|:---:|:---:|:---|
| 桌面框架 | Tauri v2 | 轻量桌面应用框架 |
| 后端 | Rust 1.95+ | IPC、系统集成、核心管理、安全边界 |
| 前端 | 原生 JavaScript | 无前端框架依赖 |
| 样式 | UnoCSS presetWind4 | 即时原子化 CSS 引擎 |
| 编辑器 | CodeMirror 6 | Prism DSL 编辑体验 |
| 规则引擎 | clash-prism-* | 规则补丁、插件、脚本沙箱、智能选择 |
| 包管理 | pnpm workspace | `apps/*` + `packages/*` monorepo |
| 代理核心 | Mihomo、sing-box、Xray | 独立进程；只有 Mihomo 随 Full 分发 |

---

## 安装

### 系统要求

| 平台 | 架构 | 最低版本 |
|:--------:|:--------:|----------------|
| Windows | x64 / ARM64 | Windows 10 1809+ |
| macOS | x64 / ARM64 (Apple Silicon) | macOS 10.13 (High Sierra)+ |
| Linux | x64 / ARM64 | glibc 2.31+（Ubuntu 20.04+、Debian 11+、Fedora 34+） |

**硬件**：约 300MB 内存，约 50MB 磁盘空间（完整版）

### 下载

前往 [GitHub Releases](https://github.com/Juwan-Hwang/Zephyr/releases) 下载对应平台的安装包。

| 类型 | 说明 | 适用场景 |
|:---:|------|---------|
| **Full** | 含 Mihomo 核心及 GeoIP / GeoSite 数据 | 首次安装、离线使用 |
| **Lite** | 体积更小，不含核心资源 | 已有本地核心资源 |
| **Portable** | 解压即用，数据存储于程序目录 | U 盘携带、多设备使用 |

### 便携版使用

1. 下载 `Zephyr_x64-portable.zip` / `Zephyr_arm64-portable.zip` 或 `Zephyr-linux-x64-portable.tar.gz` / `Zephyr-linux-arm64-portable.tar.gz`
2. 解压至任意目录
3. 在目录中创建名为 `.portable` 的空文件（首次运行时会自动创建）
4. 运行可执行文件

> **便携版限制**：不支持开机自启及客户端内更新。详见 [PORTABLE.md](PORTABLE.md)。

---

## 从源码构建

### 前置要求

- Rust 1.95 或更高版本（仓库固定工具链 1.100.1）
- Node.js 22.13+、24.x 或 26+
- pnpm 12（仓库通过 packageManager 固定；需 Corepack 0.34.5+，Node 26+ 不再自带 Corepack，需先 `npm i -g corepack` 并 `corepack enable`，或直接安装 package.json 中 packageManager 指定的 pnpm 版本）
- 对应平台的 Tauri 系统依赖

### 开发模式

```bash
pnpm install
pnpm run dev
```

### 构建

```bash
pnpm run build
```

### 验证命令

```bash
pnpm run typecheck
pnpm run test
pnpm run lint
pnpm run check:i18n
```

桌面包亦可单独执行：

```bash
pnpm --filter @zephyr/desktop typecheck
pnpm --filter @zephyr/desktop test
pnpm --filter @zephyr/desktop lint
pnpm --filter @zephyr/desktop build:frontend   # 生成 CSS 与 CodeMirror / Lenis 打包（src/cm6.bundle.js、src/lenis.bundle.js 需随代码提交）
```

Rust 侧验证：

```bash
cd apps/desktop/src-tauri
cargo check
cargo test
cargo clippy --all-targets --all-features
```

---

## 项目结构

```text
.
├── apps/
│   └── desktop/                 # Tauri 桌面应用
│       ├── src/                 # 原生 JS 前端、样式、UI 模块
│       └── src-tauri/           # Rust 后端、IPC、系统集成、Prism 能力
├── crates/
│   ├── core/                    # zephyr-core — 跨平台纯业务逻辑 (rlib)
│   │   └── build_ios.sh         # iOS XCFramework 构建脚本
│   └── core-ffi/                # zephyr-core-ffi — UniFFI 移动端绑定入口 (cdylib)
├── packages/
│   ├── shared/                  # 前端共享代码
│   ├── scripts/                 # 项目脚本，如 i18n 检查
│   └── tokens/                  # Design Token 系统 (Style Dictionary)
│       └── src/                 # Primitive / Semantic / Component token 定义
├── FEATURES.md                  # 功能清单
├── package.json                 # workspace 根脚本
└── pnpm-workspace.yaml          # pnpm workspace 配置
```

---

## FAQ


<details>
<summary><strong>使用安全吗？</strong></summary>

Zephyr 采用了纵深防御策略：SSRF 防护、脚本沙箱、更新完整性校验等。代码库在 CI 中由 CodeQL 与 Semgrep 扫描。详见[安全设计](#安全设计)。

但请注意：本项目全部内容由 AI 生成，安全性、稳定性与性能均不应被视为已经充分验证。使用前请自行评估风险。如发现安全问题，请参照 [SECURITY.md](https://github.com/Juwan-Hwang/Zephyr/blob/main/SECURITY.md) 反馈。
</details>

<details>
<summary><strong>我的 PR 会被合并吗？</strong></summary>

本项目首先服务于个人使用场景，PR 不保证合并。如有不同需求，Fork 后直接改通常更快。
</details>

<details>
<summary><strong>Full 和 Lite 有什么区别？</strong></summary>

**Full** 含 Mihomo 核心及 GeoIP/GeoSite 数据，适合首次安装或离线使用。**Lite** 体积更小，但需已有本地核心资源。
</details>


---

## 社区

- [GitHub Issues](https://github.com/Juwan-Hwang/Zephyr/issues) — Bug 反馈与功能请求
- [GitHub Releases](https://github.com/Juwan-Hwang/Zephyr/releases) — 更新日志与下载

> **注意**：本项目首先服务于个人使用场景。PR 不保证合并。如有特定需求，Fork 通常更快。

---

## 贡献

欢迎提交：

- 可复现的 Bug 报告
- 安全问题反馈
- 边界清楚的小修复
- 不改变项目方向的质量改进

---

## License

本项目使用 [MIT License](LICENSE)。

---

## Sponsors

<table>
  <tr>
    <td align="center" valign="middle">
      <a href="https://signpath.org/">
        <img src="https://avatars.githubusercontent.com/u/34448643?s=200&v=4" width="50" alt="SignPath">
      </a>
    </td>
    <td valign="middle">
      Free code signing provided by <a href="https://about.signpath.io/">SignPath.io</a>, certificate by <a href="https://signpath.org/">SignPath Foundation</a>.<br>
      <sub>Windows 发布版本经 SignPath Foundation 证书数字签名。详见 <a href="CODE_SIGNING_POLICY.md">Code Signing Policy</a>。</sub>
    </td>
  </tr>
  <tr>
    <td align="center" valign="middle">
      <a href="https://mergestorm.ai/?ref=zephyr">
        <img src="https://avatars.githubusercontent.com/u/290165854?s=200&v=4" width="50" alt="Mergestorm">
      </a>
    </td>
    <td valign="middle">
      Free AI code review provided by <a href="https://mergestorm.ai/?ref=zephyr">Mergestorm</a>.<br>
      <sub>所有拉取请求在合并前由 Mergestorm 自动评审。</sub>
    </td>
  </tr>
</table>

---

## 致谢



- [Mihomo](https://github.com/MetaCubeX/mihomo) — 核心
- [Tauri](https://tauri.app) — 框架
- [UnoCSS](https://unocss.dev) — 即时原子化 CSS 引擎
- [CodeMirror](https://codemirror.net) — 编辑器
- [Style Dictionary](https://styledictionary.com/) — Design Token 系统
- [clash-prism-*](https://github.com/Juwan-Hwang/Clash-Prism-Engine) — 规则

## 贡献者

<!-- ALL-CONTRIBUTORS-LIST:START - Do not remove or modify this section -->
<!-- prettier-ignore-start -->
<!-- markdownlint-disable -->
<!-- Avatar-only layout, maintained by hand from .all-contributorsrc -->
<table>
  <tbody>
    <tr>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/Juwan-Hwang" title="Juwan"><img src="https://avatars.githubusercontent.com/u/180104975?v=4&s=100" width="80" height="80" alt="Juwan-Hwang"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/MatrixNeoKozak" title="KozakLordOfMatrix"><img src="https://avatars.githubusercontent.com/u/261791209?v=4&s=100" width="80" height="80" alt="MatrixNeoKozak"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/meta-muse-ai" title="meta-muse-ai[bot]"><img src="https://avatars.githubusercontent.com/in/5063603?v=4&s=100" width="80" height="80" alt="meta-muse-ai[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/google-ai-studio" title="google-ai-studio[bot]"><img src="https://avatars.githubusercontent.com/in/1690828?v=4&s=100" width="80" height="80" alt="google-ai-studio[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/codebuddy-connector" title="codebuddy-connector[bot]"><img src="https://avatars.githubusercontent.com/in/2695408?v=4&s=100" width="80" height="80" alt="codebuddy-connector[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/gemini-code-assist" title="gemini-code-assist[bot]"><img src="https://avatars.githubusercontent.com/in/956858?v=4&s=100" width="80" height="80" alt="gemini-code-assist[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/traeagent" title="traeagent"><img src="https://avatars.githubusercontent.com/u/272135137?v=4&s=100" width="80" height="80" alt="traeagent"/></a></td>
    </tr>
    <tr>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/coderabbitai" title="coderabbitai[bot]"><img src="https://avatars.githubusercontent.com/in/347564?v=4&s=100" width="80" height="80" alt="coderabbitai[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/sourcery-ai" title="sourcery-ai[bot]"><img src="https://avatars.githubusercontent.com/in/48477?v=4&s=100" width="80" height="80" alt="sourcery-ai[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/qodo-code-review" title="qodo-code-review[bot]"><img src="https://avatars.githubusercontent.com/in/484649?v=4&s=100" width="80" height="80" alt="qodo-code-review[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/qodo-free-for-open-source-projects" title="qodo-free-for-open-source-projects[bot]"><img src="https://avatars.githubusercontent.com/in/1068000?v=4&s=100" width="80" height="80" alt="qodo-free-for-open-source-projects[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/chatgpt-codex-connector" title="chatgpt-codex-connector[bot]"><img src="https://avatars.githubusercontent.com/in/1144995?v=4&s=100" width="80" height="80" alt="chatgpt-codex-connector[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/copilot-pull-request-reviewer" title="Copilot"><img src="https://avatars.githubusercontent.com/in/946600?v=4&s=100" width="80" height="80" alt="Copilot"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/greptile-apps" title="greptile-apps[bot]"><img src="https://avatars.githubusercontent.com/in/867647?v=4&s=100" width="80" height="80" alt="greptile-apps[bot]"/></a></td>
    </tr>
    <tr>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/gitar-bot" title="gitar-bot[bot]"><img src="https://avatars.githubusercontent.com/in/827041?v=4&s=100" width="80" height="80" alt="gitar-bot[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/mergestorm-vortex" title="mergestorm-vortex[bot]"><img src="https://avatars.githubusercontent.com/in/3924858?v=4&s=100" width="80" height="80" alt="mergestorm-vortex[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/cubic-dev-ai" title="cubic-dev-ai[bot]"><img src="https://avatars.githubusercontent.com/in/1082092?v=4&s=100" width="80" height="80" alt="cubic-dev-ai[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/llamapreview" title="llamapreview[bot]"><img src="https://avatars.githubusercontent.com/in/1023541?v=4&s=100" width="80" height="80" alt="llamapreview[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/graphite-app" title="graphite-app[bot]"><img src="https://avatars.githubusercontent.com/in/158384?v=4&s=100" width="80" height="80" alt="graphite-app[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/sonarqubecloud" title="sonarqubecloud[bot]"><img src="https://avatars.githubusercontent.com/in/12526?v=4&s=100" width="80" height="80" alt="sonarqubecloud[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/snyk" title="snyk[bot]"><img src="https://avatars.githubusercontent.com/in/23347?v=4&s=100" width="80" height="80" alt="snyk[bot]"/></a></td>
    </tr>
    <tr>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/gitguardian" title="gitguardian[bot]"><img src="https://avatars.githubusercontent.com/in/46505?v=4&s=100" width="80" height="80" alt="gitguardian[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/github-advanced-security" title="github-advanced-security[bot]"><img src="https://avatars.githubusercontent.com/in/57789?v=4&s=100" width="80" height="80" alt="github-advanced-security[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/pre-commit-ci" title="pre-commit-ci[bot]"><img src="https://avatars.githubusercontent.com/in/68672?v=4&s=100" width="80" height="80" alt="pre-commit-ci[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/codecov" title="codecov[bot]"><img src="https://avatars.githubusercontent.com/in/254?v=4&s=100" width="80" height="80" alt="codecov[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/dependabot" title="dependabot[bot]"><img src="https://avatars.githubusercontent.com/in/29110?v=4&s=100" width="80" height="80" alt="dependabot[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/imgbot" title="imgbot[bot]"><img src="https://avatars.githubusercontent.com/in/4706?v=4&s=100" width="80" height="80" alt="imgbot[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/allcontributors" title="allcontributors[bot]"><img src="https://avatars.githubusercontent.com/in/23186?v=4&s=100" width="80" height="80" alt="allcontributors[bot]"/></a></td>
    </tr>
    <tr>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/google-integrations" title="google-integrations[bot]"><img src="https://avatars.githubusercontent.com/in/1153133?v=4&s=100" width="80" height="80" alt="google-integrations[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/fossa-integration" title="fossa-integration[bot]"><img src="https://avatars.githubusercontent.com/in/1014311?v=4&s=100" width="80" height="80" alt="fossa-integration[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/qoderai" title="qoderai[bot]"><img src="https://avatars.githubusercontent.com/in/1396158?v=4&s=100" width="80" height="80" alt="qoderai[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/tencent-buddy-agent" title="tencent-buddy-agent[bot]"><img src="https://avatars.githubusercontent.com/in/3780970?v=4&s=100" width="80" height="80" alt="tencent-buddy-agent[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/opencode-console" title="opencode-console[bot]"><img src="https://avatars.githubusercontent.com/in/1734192?v=4&s=100" width="80" height="80" alt="opencode-console[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/trae-ai" title="trae-ai[bot]"><img src="https://avatars.githubusercontent.com/in/1095633?v=4&s=100" width="80" height="80" alt="trae-ai[bot]"/></a></td>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/google-labs-jules" title="google-labs-jules[bot]"><img src="https://avatars.githubusercontent.com/in/842251?v=4&s=100" width="80" height="80" alt="google-labs-jules[bot]"/></a></td>
    </tr>
    <tr>
      <td align="center" valign="top" width="14.28%"><a href="https://github.com/apps/copilot-swe-agent" title="copilot-swe-agent[bot]"><img src="https://avatars.githubusercontent.com/in/1143301?v=4&s=100" width="80" height="80" alt="copilot-swe-agent[bot]"/></a></td>
    </tr>
  </tbody>
</table>
<!-- markdownlint-restore -->
<!-- prettier-ignore-end -->

<!-- ALL-CONTRIBUTORS-LIST:END -->

---

---

**Conjured by Juwan**

[返回顶部](#zephyr)
