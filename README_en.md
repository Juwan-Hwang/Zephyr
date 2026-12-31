<div align="center">

<h1>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="apps/desktop/src-tauri/icons/lockup-white.svg">
  <img src="apps/desktop/src-tauri/icons/lockup.svg" alt="Zephyr multi-kernel desktop proxy client" width="420">
</picture>
</h1>

**Secure by Design · Light by Nature · Beautiful by Choice**

*A desktop proxy client with multiple kernels. Mihomo is the default.*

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

[English](README_en.md) | [简体中文](README.md)

</div>

---

## Quick Start

**5 minutes to get started:**

1. **Download** — Get the latest release from [GitHub Releases](https://github.com/Juwan-Hwang/Zephyr/releases)
2. **Install** — Run the installer (or extract Portable version)
3. **Import** — Add your subscription via URL or file
4. **Select** — Choose a proxy node from the list
5. **Enable** — Toggle System Proxy or TUN Mode

That's it. Your traffic is now routed through the selected proxy.

> **Transparency Notice**: All content in this project is AI-generated (including this text). Security measures are implemented—see [Security Design](#security-design)—but should not be assumed to be fully verified. Please assess risks before use. If you discover security issues, please submit an Issue.

---

## Demo Video

https://github.com/user-attachments/assets/b933c9b7-d91a-4f80-8bca-10b7cd706358

---

## Why Zephyr?

Zephyr was born from frustration. None of the Mihomo GUIs on the market matched my aesthetics. So I started "vibe coding".

**Visual Experience.** Frosted glass cards. Gradient icons. Dark mode. Animation details. Typography that breathes. A proxy client that feels designed, not assembled.

**Security Boundaries.** Explicit constraints on subscriptions, configs, scripts, files, updates, and deep links. Defense in depth.

**Rule Capabilities.** Prism Engine brings declarative rule patches, smart node selection, and script sandbox. More power, less complexity.

See [FEATURES.md](FEATURES.md) for the complete feature list.

---

## Growing Community

Zephyr is gaining attention from developers and users.

<a href="https://www.star-history.com/?repos=Juwan-Hwang%2FZephyr&type=timeline&legend=top-left">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=Juwan-hwang/zephyr&type=date&theme=dark&legend=top-left&sealed_token=-MfgZENBGQk33mqI72bPomo_DYnwV5HR5eEIQ3-amxVkrI6KWYmyTSKoBY1pIqD1dkB8kBEUK__Vobo7d9jG765hv-V-ssqUn3v-A4PiBZigzHC5BmSv6w" />
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=Juwan-hwang/zephyr&type=date&legend=top-left&sealed_token=-MfgZENBGQk33mqI72bPomo_DYnwV5HR5eEIQ3-amxVkrI6KWYmyTSKoBY1pIqD1dkB8kBEUK__Vobo7d9jG765hv-V-ssqUn3v-A4PiBZigzHC5BmSv6w" />
    <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=Juwan-hwang/zephyr&type=date&legend=top-left&sealed_token=-MfgZENBGQk33mqI72bPomo_DYnwV5HR5eEIQ3-amxVkrI6KWYmyTSKoBY1pIqD1dkB8kBEUK__Vobo7d9jG765hv-V-ssqUn3v-A4PiBZigzHC5BmSv6w" width="450" />
  </picture>
</a>

---

## Features

### Core Capabilities

- **Kernel management**: Use Mihomo by default or install sing-box and Xray on demand.
- **Multi-Config Management** — Create, edit, switch YAML configurations
- **Subscription Management** — URL, file, drag-and-drop import, Base64 auto-decoding
- **Proxy Mode Switching** — Rule, Global, Direct modes
- **System Proxy** — Native system proxy management for Windows / macOS / Linux
- **TUN Mode** — System-level proxy
- **Connections & Traffic** — Real-time connection list, connection termination, up/down speeds, historical trends

### Choosing a kernel

Open **Settings → Kernels** to compare the running kernel, profile override and global default. Full bundles only Mihomo. Lite requires existing local resources. Extensions run in separate processes. For pinned releases, Zephyr checks archives, executables and companion libraries against the SHA-256 hashes in [kernels.toml](kernels.toml). For updates to the latest upstream release, Zephyr checks the archive against the SHA-256 digest in GitHub release metadata and computes the extracted file hashes locally. Modes that require a pinned build may reject these updates. Installation does not validate a profile, and a local handshake does not prove Internet access.

- **Managed profiles**: Start with a subscription or Mihomo YAML. Changing the global default leaves an active override in effect. Choose **Switch without saving** for a temporary change. Available choices depend on the platform, permissions and current session.
- **Preview**: This may download missing extensions. Review affected rules, node selections and reconnection costs before confirming. Switching processes can interrupt connections. When **Undo last switch** is available, Zephyr revalidates the previous configuration before restoring it.
- **Native profiles**: **Run native sing-box config** preserves the original bytes. Only open trusted files. Check network access and external log destinations. Native sessions do not request elevation, manage TUN or set the system proxy automatically. Some controls are unavailable.
- **On-demand helper**: Enabled by default on Windows, macOS and Linux. Eligible Mihomo TCP profiles with dependent nodes require a verified sing-box installation. Only a selection or rule match starts the helper. It exits after 60 idle seconds without sessions or pending requests. Turning it off disconnects helper sessions. Failure never redirects them to DIRECT. Automatic subscription downloads can add a second SFM request; choose the primary request only to avoid it.

The system proxy covers only applications that respect it. Managed TUN enables system-wide disconnect protection by default on Windows, macOS and Linux. `protect_during_disconnect: true` requires protection; `false` opts out. Failed verification blocks startup and downloads. Direct traffic stays blocked after the core or GUI exits. Confirm release in kernel status before uninstalling. This saves `false`.

Windows and macOS use host protocol v11. Linux disconnect protection uses v12. On Windows, system-wide WFP protection belongs to the account that enabled it. The service trusts processes running under that account. The desktop confirmation dialog cannot prevent another program running as that user from releasing protection. Release it from that account before using managed TUN from another account. macOS requires the standard PF wildcard anchor and no pre-existing states. Linux needs nftables, cgroup v2, pkexec and a root-installed `/usr/libexec/zephyr-service` (included in deb/rpm, separate for AppImage). Install the kernel first and keep local console access. See the [local verification guide](bench/kernel/README.md) for coverage and handoff measurements.

After a Linux Full upgrade, a local Mihomo build that differs from the pinned version can block startup with TUN enabled. Select Retry to confirm offline restoration of the bundled build and authorize its network capabilities. This may downgrade Mihomo. The original stays in `core/before-protected-tun-*/` and you do not need to release disconnect protection.

### Prism Engine

Zephyr includes a rule engine based on `clash-prism-*` crates to enhance Mihomo configuration:

| Feature | Description |
|---------|-------------|
| **Declarative Rule Patches** | `.prism.yaml` supports `$prepend`, `$append`, `$filter`, `$override`, and `__when__` conditions |
| **Rule Library Management** | CRUD operations, grouping, import, auto-apply, file watching |
| **Smart Node Selection** | EMA scoring and adaptive scheduling based on latency, success rate, stability |
| **Failover** | Automatic node switching on failure, with thresholds, cooldown, and rollback strategies |
| **Script Sandbox** | QuickJS execution environment with time, memory, string length, loop, and recursion limits |
| **Plugin System** | Plugin discovery, loading, lifecycle hooks, and fine-grained permission control |
| **Override System** | Prism DSL + JavaScript dual-engine config overrides, global/per-profile scope, drag-reorder, import/export |
| **KV Storage** | Persistent key-value storage capabilities |

### Security Design

Zephyr implements defense-in-depth security measures:

| Layer | Protection | Implementation |
|-------|------------|----------------|
| **Encryption** | Machine-bound encryption | Hardware fingerprint-derived keys for subscription metadata; proxy configs support optional encryption (v2.3.7+) |
| **Network** | SSRF Protection | DNS validation before subscription/rule URL downloads; redirects to private addresses blocked |
| **Network** | DNS routing | Managed Mihomo TUN uses `dns-hijack` for matching DNS queries |
| **Config** | Config Sanitization | Recursive removal of dangerous YAML fields, provider path traversal limits |
| **Script** | Runtime Isolation | The script runtime exposes no network, filesystem, child-process, or worker API, and runs under time, memory, and other resource limits |
| **Input** | Input Validation | IPC command entry points with length, format, and UTF-8 safety checks |
| **Rate Limit** | Dual Rate Limiting | Fixed cooldown for standard commands + sliding window for Prism commands |
| **File** | File Security | Secure permissions, UUID temp files, archive path traversal protection, symlink rejection, zip bomb detection |
| **Update** | Update Integrity | SHA256 verification + Minisign Ed25519 signature verification, trusted host restrictions, atomic updates with auto-rollback |
| **Deep Link** | Deep Link Security | Restricted `clash://` protocol entry points and URL schemes |
| **Build** | CSP & Hardening | Limited script and connection sources; release builds with LTO, strip, `panic=abort` |

### System Integration

- System tray status icon and quick menu
- Global hotkeys: Window show, system proxy, TUN, proxy mode switching
- `clash://` deep link subscription import
- Windows UWP loopback exemption
- Mihomo core, GeoIP/GeoSite data, and Zephyr client updates
- Auto-start on boot, system notifications, config directory access

### Network Optimization

- Three-layer optimization: Mihomo config defaults (tcp-concurrent, keep-alive, fake-ip persistence) + OS TCP tuning (Fast Open, ECN, buffer) + DNS optimization
- Standalone UI: manual Apply / Revert / Status view
- Linux persistence to `/etc/sysctl.d/`

### Lightweight Mode

- Destroys WebView on window close to free memory, keeps only system tray
- Settings entry: Settings → General → Lightweight Mode

### UI / UX

- Transparent frameless window with custom title bar
- **UI Scaling**: 1x - 1.5x interface scaling for different resolutions
- Virtual scrolling logs with level filtering and regex search
- CodeMirror 6 editor with Prism DSL highlighting and completion
- Proxy node card 3D interaction effects
- Theme system: preset themes and custom colors
- i18n: 14 languages (en, zh, ja, ko, ru, es, fa, tk, my, ar, ur, sw, tr, vi), RTL layout support, CLDR plural rule validation
- Frontend event bus, centralized state, and caching layer

---

## Tech Stack

| Layer | Technology | Description |
|:---:|:---:|:---|
| Desktop Framework | Tauri v2 | Lightweight desktop application framework |
| Backend | Rust 1.95+ | IPC, system integration, core management, security boundaries |
| Frontend | Native JavaScript | No frontend framework dependencies |
| Styling | UnoCSS presetWind4 | Instant atomic CSS engine |
| Editor | CodeMirror 6 | Prism DSL editing experience |
| Rule Engine | clash-prism-* | Rule patches, plugins, script sandbox, smart selection |
| Package Manager | pnpm workspace | `apps/*` + `packages/*` monorepo |
| Proxy kernels | Mihomo, sing-box, Xray | Separate processes; only Mihomo ships with Full |

---

## Installation

### System Requirements

| Platform | Architecture | Minimum Version |
|:--------:|:--------:|----------------|
| Windows | x64 / ARM64 | Windows 10 1809+ |
| macOS | x64 / ARM64 (Apple Silicon) | macOS 10.13 (High Sierra)+ |
| Linux | x64 / ARM64 | glibc 2.31+ (Ubuntu 20.04+, Debian 11+, Fedora 34+) |

**Hardware**: ~300MB RAM, ~50MB disk space (Full version)

### Download

Get the appropriate package from [GitHub Releases](https://github.com/Juwan-Hwang/Zephyr/releases).

| Type | Description | Use Case |
|:---:|------|---------|
| **Full** | Includes Mihomo core and GeoIP/GeoSite data | First-time install, offline use |
| **Lite** | Smaller size, no core resources | Already have local core resources |
| **Portable** | Unzip and run, data stored in program directory | USB drive use, multi-device use |

### Portable Version Usage

1. Download `Zephyr_x64-portable.zip` / `Zephyr_arm64-portable.zip` or `Zephyr-linux-x64-portable.tar.gz` / `Zephyr-linux-arm64-portable.tar.gz`
2. Extract to any directory
3. Create an empty file named `.portable` in the directory (or it will be auto-created on first run)
4. Run the executable

> **Portable Limitations**: No auto-start on boot or in-client updates. See [PORTABLE.md](PORTABLE.md) for details.

---

## Running from Source

### Prerequisites

- Rust 1.95 or higher (the repository pins toolchain 1.100.1)
- Node.js 22.13+, 24.x, or 26+
- pnpm 12 (pinned via packageManager; needs Corepack 0.34.5+ — Node 26+ no longer bundles it, so run `npm i -g corepack` then `corepack enable`, or directly install the pnpm version that packageManager in package.json pins)
- Platform-specific Tauri system dependencies

### Development Mode

```bash
pnpm install
pnpm run dev
```

### Build

```bash
pnpm run build
```

### Verification Commands

```bash
pnpm run typecheck
pnpm run test
pnpm run lint
pnpm run check:i18n
```

Desktop package commands:

```bash
pnpm --filter @zephyr/desktop typecheck
pnpm --filter @zephyr/desktop test
pnpm --filter @zephyr/desktop lint
pnpm --filter @zephyr/desktop build:frontend   # CSS + CodeMirror / Lenis bundles (src/cm6.bundle.js, src/lenis.bundle.js are committed)
```

Rust-side verification:

```bash
cd apps/desktop/src-tauri
cargo check
cargo test
cargo clippy --all-targets --all-features
```

---

## Project Structure

```text
.
├── apps/
│   └── desktop/                 # Tauri desktop application
│       ├── src/                 # Native JS frontend, styles, UI modules
│       └── src-tauri/           # Rust backend, IPC, system integration, Prism capabilities
├── crates/
│   ├── core/                    # zephyr-core — cross-platform pure business logic (rlib)
│   │   └── build_ios.sh         # iOS XCFramework build script
│   └── core-ffi/                # zephyr-core-ffi — UniFFI mobile binding entry (cdylib)
├── packages/
│   ├── shared/                  # Frontend shared code
│   ├── scripts/                 # Project scripts, e.g., i18n check
│   └── tokens/                  # Design Token system (Style Dictionary)
│       └── src/                 # Primitive / Semantic / Component token definitions
├── FEATURES.md                  # Feature list
├── package.json                 # Workspace root scripts
└── pnpm-workspace.yaml          # pnpm workspace configuration
```

---

## FAQ


<details>
<summary><strong>Is it safe to use?</strong></summary>

Zephyr implements defense-in-depth security: SSRF protection, script sandboxing, update integrity verification, and more. The codebase is scanned by CodeQL and Semgrep in CI. See [Security Design](#security-design) for details.

However, all content is AI-generated. Security, stability, and performance should not be assumed to be fully verified—please assess risks before use. If you discover security issues, please refer to [SECURITY.md](https://github.com/Juwan-Hwang/Zephyr/blob/main/SECURITY.md).
</details>

<details>
<summary><strong>Will my PR be merged?</strong></summary>

This project serves personal use cases first. PRs are not guaranteed to be merged. If you have different needs, forking and modifying directly is usually faster.
</details>

<details>
<summary><strong>What's the difference between Full and Lite?</strong></summary>

**Full** includes Mihomo core and GeoIP/GeoSite data—ready for first-time install or offline use. **Lite** is smaller but requires existing local core resources.
</details>


---

## Community

- [GitHub Issues](https://github.com/Juwan-Hwang/Zephyr/issues) — Bug reports & feature requests
- [GitHub Releases](https://github.com/Juwan-Hwang/Zephyr/releases) — Changelog & download

> **Note**: This project serves personal use cases first. PRs are not guaranteed to be merged. For specific needs, forking is often faster.

---

## Contributing

Welcome contributions:

- Reproducible bug reports
- Security issue feedback
- Clear, well-scoped small fixes
- Quality improvements that don't change project direction

---

## License

This project uses [MIT License](LICENSE).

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
      <sub>Windows release binaries are digitally signed via SignPath Foundation. See <a href="CODE_SIGNING_POLICY.md">Code Signing Policy</a>.</sub>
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
      <sub>Every pull request is reviewed by Mergestorm before it merges.</sub>
    </td>
  </tr>
</table>

---

## Acknowledgments



- [Mihomo](https://github.com/MetaCubeX/mihomo) — the core
- [Tauri](https://tauri.app) — the framework
- [UnoCSS](https://unocss.dev) — instant atomic CSS engine
- [CodeMirror](https://codemirror.net) — the editor
- [Style Dictionary](https://styledictionary.com/) — Design Token system
- [clash-prism-*](https://github.com/Juwan-Hwang/Clash-Prism-Engine) — the rules

## Contributors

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

[Back to Top](#zephyr)
