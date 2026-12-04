---
files:
  - "apps/desktop/src-tauri/src/**/*.rs"
  - "!**/*_tests.rs"
  - "!**/tests.rs"
  - "!apps/desktop/src-tauri/src/core/start_lock_test.rs"
  - "!apps/desktop/src-tauri/src/core/subscription_scheduler_test.rs"
---

# Tauri IPC 命令必须先校验前端传入的参数

`#[tauri::command]` 的参数全部来自 WebView，等同于不可信输入（插件脚本、订阅内容、被注入的页面都可能调用 IPC）。每个新增或修改的命令，在把参数用于文件路径、持久化、HTTP 请求或核心配置之前，都必须走仓库已有的校验函数。历史上多次修复的都是同一类遗漏：某个模块的命令校验了，另一个模块里处理同一参数的命令却忘了（见 `.jules/sentinel.md`）。

## 要求

按参数类型，在命令入口（或命令无条件调用、且一定会执行校验的辅助函数）里完成：

- **插件 ID / 覆写 ID 等用于拼路径的标识符**：`validate_plugin_id`、`validate_override_id` 或 `validate_safe_identifier`（`prism/types.rs`）。不要自己写只查 `..` 和 `/` 的过滤，它挡不住 `:`、控制字符、`CON`/`NUL` 等 Windows 设备名和结尾的点/空格。
- **拼出来的路径在删除、写入、读取前**：用 `zephyr_core::config::sanitizer::validate_path_within_dir` 确认仍在目标目录内，且要在产生副作用（卸载插件、改元数据）之前检查。不要用字符串 `starts_with` 比较路径。
- **配置文件名**：`sanitize_config_file_name`；Prism 规则文件名用 `sanitize_filename`。
- **文本大小**：节点名、分组名、KV 键等标识类字符串用 `check_name_size`；脚本、YAML 等大段文本用 `check_input_size`。
- **URL**：只接受 `http`/`https` 并限制长度，覆写 URL 用 `validate_override_url`，更新器等安全边界要求 `https`。
- **会写入 HTTP 头或设置的字符串**（如 User-Agent）：用 `validate_user_agent` 或同等规则限制长度并拒绝 `\r`、`\n`、`\0`。
- **会落盘或交给内核的 YAML**：持久化前必须去掉危险键（`script`、`external-controller-*`、`external-ui`、provider 的 `path`），即调用 `remove_dangerous_keys` / `remove_dangerous_keys_internal_pub`，或已有的封装 `sanitize_rule_yaml`、`sanitize_override_yaml`、`sanitize_config_content`。`create`/`update` 这类底层 CRUD 命令与 `import` 一样需要。

修改已有校验函数时，不得放宽现有规则；收紧规则时要考虑已经存在于磁盘或旧备份里的数据是否仍能读取和删除。

## 示例

错误：直接用前端传入的 ID 拼路径并删除。

```rust
#[tauri::command]
pub fn plugin_delete(state: State<PrismState>, plugin_id: String) -> Result<(), String> {
    let plugin_path = plugins_dir(&state)?.join(&plugin_id);
    std::fs::remove_dir_all(&plugin_path).map_err(|e| format!("Delete failed: {e}"))?;
    Ok(())
}
```

正确：先校验标识符，再在任何副作用前确认路径边界。

```rust
#[tauri::command]
pub fn plugin_delete(state: State<PrismState>, plugin_id: String) -> Result<(), String> {
    validate_plugin_id(&plugin_id)?;
    let dir = plugins_dir(&state)?;
    let plugin_path = dir.join(&plugin_id);
    zephyr_core::config::sanitizer::validate_path_within_dir(&plugin_path, &dir)
        .map_err(|e| format!("Delete failed: {e}"))?;
    // ... 之后才卸载插件、删除目录
}
```

审查时对照同名参数在其他命令里的处理方式：例如 `smart_score` 对 `node_name` 调用了 `check_name_size`，那么 `failover_*`、`script_*` 等其他接收节点名或插件 ID 的命令也必须做同样的校验。
