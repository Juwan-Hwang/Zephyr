# Zephyr 宣传片 · 制作工程（v4）

成片：`deliver/Zephyr-promo-v4.mp4`、英文版 `deliver/Zephyr-promo-v4-en.mp4`（1920×1080 · 30fps · 47s · 124 BPM · −14 LUFS）。v4 与 v3 镜头、时间线、字幕、配乐完全相同，只是 UI 实录换成 v2.6.1 界面（main 2da9a9a）。

所有 UI 镜头均为真实应用实录：控制台及其余页面窗口 **1082×691**，简洁首页 **930×680**（2× DPR）。品牌使用 Argon v9 logo，字体 PingFang-SF。

## 流程

| 步骤 | 文件 | 说明 |
|---|---|---|
| 环境 | `provision.sh` | Playwright/Chromium、音频库；启动 app(8765) 与合成页(8766) 静态服务 |
| 实录 | `capture.py` `capture2.py` | Chromium 虚拟时间 / 实时慢放录制真实前端（demo 分支 mock 后端），输出 webp 序列 + 鼠标轨迹/点击/DOM 测量 |
| 3D | `film/z3d.html` `r3d.py` `r3d_seq.py` | three.js 0.170 渲染 Argon v9 Z 标（开场与结尾），3× 子帧运动模糊 |
| 动效 | `film/mspring.js` | 移植自 motiondivision/motion（MIT）的 spring / cubic-bezier / backOut / anticipate / circ |
| 合成 | `film/comp2.html` | 可 seek 的时间线：连续路径镜头、元素承接转场、字幕、托盘、安全清单、平台页 |
| 渲染 | `render_film.py` `stills.py` | 多 worker 逐帧截图（含镜头运动模糊）；`stills.py` 出检查拼图 |
| 声音 | `film/music2.py` `film/sound2.py` | 程序化配乐（124 BPM，按时间线编曲）+ earshot 音效按事件对位混音 |

## 复现

```bash
sh reproduce.sh              # 用分支内已提交的实录素材与 3D 帧，按原参数重新合成中英两版、配乐、编码
RECAPTURE=1 sh reproduce.sh  # 额外从 app/ 快照重新录制 UI、重新渲染 3D
```

分支内已包含 v4 的全部输入，因此可以完整复现：

- `app/`：录制用的前端快照，由 `refresh_app.sh [仓库路径] [提交]` 生成（默认 `/workspace/work/Zephyr` 的 `origin/main`）：`git archive` 导出该提交，`pnpm install --frozen-lockfile` 并执行 `build:css` 重新生成令牌与 UnoCSS 样式，用 `apps/desktop/src` 替换 `app/`，再叠加 `app-overlay/`（Argon v9 logo、字体、`pf-override.css`、demo mock 与引导），来源提交写入 `app/.source-commit`。2026-12-03 已按 main 2da9a9a（v2.6.1 界面，含国旗字体度量与关闭按钮居中修正）刷新。**mock 请在 `app-overlay/demo/` 修改**，`app/demo/` 每次刷新都会被覆盖。
- 简洁首页镜头（minimal）预热改为 80s、不发送指针事件：v2.6 简洁首页在虚拟时间下 30s 预热会在第 ~50 帧卡死（截图超时）。
- 录制前可用 `DRY_RUN=1 python3 capture2.py <镜头…>` 实时回放并只输出检查图到 `/tmp/capture-dry/<语言>/`；`CAP_LANG=en` 录制英文版到 `footage2-en/`。
- `footage2/`、`footage2-en/`：中英两版 UI 实录序列（2026-12-03 按 app/ 2da9a9a 重录），含鼠标轨迹、点击时刻与 DOM 测量。
- `film/frames/`：3D 开场（176 帧，5.85s）与结尾（198 帧，6.6s）帧，v4 沿用 v3 渲染结果。
- `film/fonts/PingFangSF.ttf`。重新渲染 3D 需要 `film/node_modules/three@0.170.0`（`cd film && npm install`，未提交）。

配乐与音效使用固定随机种子，`requirements.txt` 锁定了各依赖的版本。渲染帧 `film/out2/frames/`、`film/out2-en/frames/`（各 1414 帧）不入库（.gitignore），`deliver/` 存有成片。

## demo mock 修复（`patches/demo-mock-api.patch`，针对 `demo` 分支）

- 补上 `switch_mode`（之前未实现 → 控制台切换全局/规则无效）。
- `get_tray_proxy_status` 按 `tray.rs` 返回 `"tun" | "running"`（之前返回对象，托盘同步会把 TUN 周期性复位为关闭）。
- TUN 开关同步写入 `configState.tun`；补充宣传片演示数据（连接、Prism 示例脚本）。

## 镜头结构

3D 光线→Z 落定 → Z 化为标题 logo → 控制台（系统代理、测速、模式、TUN）→ 14 种语言（含 RTL）→ 窗口形变为简洁首页 → 节点名承接到代理页 → 光标定点切到 Prism（智能补全）→ 编辑行化为光线 → 十三层安全 → 窗口自光线升起（深色）→ 关窗收入托盘 → 平台信息折叠成光线 → 3D 收尾。

English cut: comp2-en.html + footage2-en/ (UI recorded in English), sound2-en.py, deliver/Zephyr-promo-v4-en.mp4.
