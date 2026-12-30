//! Run the first session in a separate process so no in-memory startup
//! state, process handle or stop counter can help the reopened application.
use super::{
    application, init_prism, install, selector_source, startup, wait_for_stable, TestResult,
};
use crate::{
    core_manager::{core::core_process, resolve_app_paths, CoreState},
    SettingsState,
};
use serde_json::{json, Value};
use std::{fs, io, path::Path, time::Duration};
use tauri::{
    ipc::{CallbackFn, InvokeResponse},
    webview::InvokeRequest,
    Manager as _, WebviewWindow,
};
use zephyr_kernel::{recovery::Resume, KernelKind};
use zephyr_kernel_install::recovery::Store;

async fn invoke(window: &WebviewWindow, cmd: &str, body: Value) -> Result<Value, String> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let request = InvokeRequest {
        cmd: cmd.to_owned(),
        callback: CallbackFn(1),
        error: CallbackFn(2),
        url: window.url().unwrap(),
        body: body.into(),
        headers: tauri::http::HeaderMap::new(),
        invoke_key: window.app_handle().invoke_key().to_owned(),
    };
    window.clone().on_message(
        request,
        Box::new(move |_, _, response, _, _| {
            tx.try_send(response).unwrap();
        }),
    );
    match rx.recv().await.unwrap() {
        InvokeResponse::Ok(body) => Ok(body.deserialize().unwrap()),
        InvokeResponse::Err(error) => Err(error.0.to_string()),
    }
}

async fn launch(window: &WebviewWindow, explicit: bool, force: bool) -> Result<Value, String> {
    invoke(
        window,
        "start_core",
        json!({
            "configPath": "test.yaml", "customArgs": [], "force": force, "explicitStart": explicit,
        }),
    )
    .await
}

async fn exercise(window: &WebviewWindow, first: bool) -> TestResult {
    let app = window.app_handle();
    let paths = resolve_app_paths(app)?;
    let home = paths.app_data_dir.join("kernels");
    init_prism(app).await?;
    app.state::<SettingsState>().0.lock().unwrap().kernel.kind = KernelKind::Xray;
    if first {
        install(&home, KernelKind::Xray)?;
        let mixed = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        fs::write(
            paths.profiles_dir.join("test.yaml"),
            selector_source(mixed, 30001, 30002),
        )?;
    }
    startup::begin(app, true);
    assert!(startup::wait_for_scheduler(app).await);
    if first {
        assert_eq!(launch(window, false, false).await?["managed"], true);
        wait_for_stable(&home).await?;
        invoke(window, "stop_core", json!({})).await?;
    }
    assert!(launch(window, false, false).await.is_err());
    assert!(launch(window, false, true).await.is_err());
    assert!(app
        .state::<CoreState>()
        .0
        .lock()
        .unwrap()
        .run_ref()
        .is_none());
    assert_eq!(Store::acquire(&home)?.read()?.resume(), Resume::Stopped);
    let live = launch(window, true, first).await?;
    assert_eq!(live["managed"], true);
    assert!(live["run"].is_object());
    assert!(launch(window, true, true).await.is_err());
    wait_for_stable(&home).await?;
    if first {
        core_process::kill_cores_on_exit(app);
        assert!(Store::acquire(&home)?.stop_requested()?);
        return Ok(());
    }
    resume_bundled(window, &home, &live).await
}

async fn resume_bundled(window: &WebviewWindow, home: &Path, live: &Value) -> TestResult {
    let app = window.app_handle();
    let paths = resolve_app_paths(app)?;
    invoke(window, "stop_core", json!({})).await?;
    app.state::<SettingsState>().0.lock().unwrap().kernel.kind = KernelKind::Mihomo;
    assert!(launch(window, true, true).await.is_err());
    assert_eq!(Store::acquire(home)?.read()?.resume(), Resume::Stopped);
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    fs::copy(
        Path::new(&releases).join("mihomo"),
        paths.core_dir.join(core_process::core_binary_name()),
    )?;
    let bundled = launch(window, true, true).await?;
    assert!(bundled["run"].is_object());
    assert_ne!(live["run"], bundled["run"]);
    assert!(startup::is_ordinary(app));
    assert!(Store::acquire(home)?.read()?.active().is_none());
    invoke(window, "stop_core", json!({})).await?;
    Ok(())
}

#[allow(
    deprecated,
    reason = "pump the real WebView event loop with a bounded async test"
)]
fn session(dir: &Path, first: bool) -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let _entered = runtime.enter();
    let mut app = application(dir)?;
    let window = tauri::WebviewWindowBuilder::new(
        &app,
        "main",
        tauri::WebviewUrl::External("tauri://localhost/index.html".parse()?),
    )
    .visible(false)
    .on_web_resource_request(|_, response| {
        *response = tauri::http::Response::builder()
            .header("Content-Type", "text/html")
            .body(std::borrow::Cow::Borrowed(b"<!doctype html>".as_slice()))
            .unwrap();
    })
    .build()?;
    let test = async {
        while !crate::kernel::commands::main_document(window.label(), &window.url()?) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        exercise(&window, first).await
    };
    let mut pending = std::pin::pin!(tokio::time::timeout(Duration::from_secs(180), test));
    runtime.block_on(async {
        loop {
            app.run_iteration(|_, _| {});
            tokio::select! {
                result = &mut pending => return result?,
                () = tokio::time::sleep(Duration::from_millis(10)) => (),
            }
        }
    })
}

#[test]
#[ignore = "requires isolated XDG_DATA_HOME, Xvfb, Xray and mihomo"]
fn official_explicit_start_after_stop_and_reopen() -> TestResult {
    const FIRST: &str = "ZEPHYR_STOP_FIRST_SESSION";
    if let Some(dir) = std::env::var_os(FIRST) {
        return session(Path::new(&dir), true);
    }
    let data = std::env::var_os("XDG_DATA_HOME").ok_or("isolated data home")?;
    let dir = tempfile::Builder::new()
        .prefix("org.zephyr.test.")
        .tempdir_in(data)?;
    let name =
        "kernel::prepared::switch::live::stopped::official_explicit_start_after_stop_and_reopen";
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--ignored", "--exact", name])
        .env(FIRST, dir.path())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("first session failed").into());
    }
    session(dir.path(), false)
}
