---
files:
  - "apps/desktop/src-tauri/src/**/*.rs"
  - "!**/*_tests.rs"
  - "!**/tests.rs"
  - "!apps/desktop/src-tauri/src/core/start_lock_test.rs"
  - "!apps/desktop/src-tauri/src/core/subscription_scheduler_test.rs"
---

# async 函数里不能做阻塞 I/O

桌面端的 `async fn`（包括 `#[tauri::command] pub async fn`）运行在 Tokio 工作线程上。在里面直接做阻塞的文件或进程操作会占住工作线程，慢磁盘、杀毒软件扫描或等待用户输入密码时会让其他命令和后台任务一起卡住。#2598 一次清理了 49 处这类调用，之后的审查仍发现了漏网的 `Path::exists()`；间接形式（同步辅助函数、`Path` 的磁盘探测方法）最容易被忽略。

## 要求

在 `async fn` 或 `async` 块中：

- 不直接调用 `std::fs::*`、`std::fs::File` 的读写，也不调用会访问文件系统的 `Path` 方法：`exists()`、`is_file()`、`is_dir()`、`metadata()`、`canonicalize()`、`read_dir()`。改用 `tokio::fs`（如 `tokio::fs::try_exists`、`tokio::fs::metadata`、`tokio::fs::read_to_string`）。
- 不直接运行 `std::process::Command` 的 `output()` / `status()` / `wait()`（如 `pkexec`、`whoami`），改用 `tokio::process::Command` 或放进 `spawn_blocking`。
- 调用内部包含上述操作的**同步辅助函数**（例如读写 YAML、计算 SHA256、解压、签名校验、`overrides_store::*`、`validate_path_within_dir` 这类会探测磁盘的函数）时，整体放进 `tokio::task::spawn_blocking`，或用 `updater.rs` 里的 `run_blocking`。
- `spawn_blocking` 的 `JoinError` 要转成错误返回，不能 `unwrap`。
- 用 `tokio::fs::File` 写入时，需要立刻得知失败或随后要删除文件的，写完要 `flush`（Windows 无法删除仍被打开的文件），参考 `write_download_chunk`。
- 交给 `spawn_blocking` 的工作在调用方 future 被取消后仍会继续运行。临时文件的清理和回滚要放在阻塞任务内部完成，不要依赖 `.await` 之后的代码或调用方持有的 `Drop` 守卫。

同步的 Tauri 命令同样要遵守：没有 `async` 的 `#[tauri::command] fn` 在主线程上执行，阻塞 I/O 会直接卡住界面。新增或修改的同步命令如果直接或经由同步辅助函数（如 `write_file_secure`、`overrides_store::*`）读写磁盘或运行进程，要改成 `async fn` 并按上面的方式处理。只改成 `#[tauri::command(async)]` 不够：那样函数体会跑在 Tokio 工作线程上，同样适用上面的要求。

其他同步 `fn`（在 `spawn_blocking`、`run_blocking` 或独立线程中运行的辅助函数，以及不做 I/O 的命令）不受此限制。

## 示例

错误：`exists()` 和 `std::fs` 都在 async 上下文中阻塞工作线程。

```rust
async fn restart_as_root(config_file: &Path) -> Result<String, String> {
    if !config_file.exists() {
        return Err("run_config.yaml not found".into());
    }
    let content = std::fs::read_to_string(config_file).map_err(|e| e.to_string())?;
    // ...
}
```

正确：

```rust
async fn restart_as_root(config_file: &Path) -> Result<String, String> {
    if !tokio::fs::try_exists(config_file).await.unwrap_or(false) {
        return Err("run_config.yaml not found".into());
    }
    let content = tokio::fs::read_to_string(config_file)
        .await
        .map_err(|e| e.to_string())?;
    // ...
}
```

同步辅助函数整体移到阻塞线程池：

```rust
let app = state.app.clone();
tokio::task::spawn_blocking(move || overrides_store::delete_item(&app.state::<PrismState>(), &id))
    .await
    .map_err(|error| format!("Override delete task failed: {error}"))?
```
