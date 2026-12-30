use super::*;
use crate::kernel::install::{list_kernels, selected_build, updates, Installations};
use zephyr_kernel::extension::LatestRelease;
use zephyr_kernel_install::{transfer::Failure, BuildReceipt};

const TAG: &str = "v1.14.12";
const RESUME: &str = "ZEPHYR_TEST_VERSION_RESUME";
// Fixed upstream asset metadata for the offline integration fixture only.
#[cfg(target_arch = "aarch64")]
const ASSET: (u64, &str) = (
    27862088,
    "7dcf7445d816d8a0069255625a70836bb1ff5750c7422d8a13ce74c0a3a19ff6",
);
#[cfg(not(target_arch = "aarch64"))]
const ASSET: (u64, &str) = (
    30321950,
    "46c37c49897680f296d2af2b142ddc02fce6f9db139ffbf51b61389f6c22be2a",
);

fn update(
    host: &tauri::AppHandle,
    home: &Path,
) -> Result<BuildReceipt, Box<dyn std::error::Error>> {
    let (size, digest) = ASSET;
    let target = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let name = zephyr_kernel::manifest::Manifest::embedded()?
        .kernels
        .get(&NATIVE)
        .and_then(|entry| entry.assets.get(&target))
        .ok_or("asset template")?
        .name
        .replace("{ver}", TAG.trim_start_matches('v'));
    let release: LatestRelease = serde_json::from_value(serde_json::json!({
        "tag_name": TAG, "draft": false, "prerelease": false,
        "assets": [{"name": name, "size": size, "digest": format!("sha256:{digest}")}]
    }))?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let bytes = fs::read(Path::new(&releases).join(name))?;
    let receipt = updates::publish(
        &host.state::<Installations>(),
        home,
        NATIVE,
        &release,
        TAG,
        &bytes,
    )?;
    let selected = selected_build(host, NATIVE, TAG, digest).map_err(Failure::code)?;
    assert_eq!(selected.as_ref(), Some(&receipt));
    Ok(receipt)
}

async fn inventory(host: &tauri::AppHandle, active: &str) -> TestResult {
    let rows = serde_json::to_value(list_kernels(host.clone()).await?)?;
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == NATIVE.id())
        .unwrap();
    assert_eq!(row["installedArchives"][TAG], ASSET.1);
    assert_eq!(row["activeArchive"], active);
    Ok(())
}

fn version(run: RunRef, tag: &str, archive: &str) -> Result<check::Intent, serde_json::Error> {
    Ok(check::Intent::Version {
        kind: NATIVE,
        tag: tag.into(),
        archive: archive.into(),
        run: serde_json::from_value(serde_json::to_value(run)?)?,
    })
}

async fn change(
    host: &tauri::AppHandle,
    run: RunRef,
    tag: &str,
    archive: &str,
) -> Result<RunRef, Box<dyn std::error::Error>> {
    let intent = version(run, tag, archive)?;
    let ready = check::preflight(host.clone(), intent, tauri::ipc::Channel::new(|_| Ok(())))
        .await
        .map_err(|error| io::Error::other(serde_json::to_string(&error).unwrap()))?;
    assert_eq!(ready.version, tag);
    assert_eq!(
        host.state::<CoreState>().0.lock().unwrap().run_ref(),
        Some(run)
    );
    let id = Uuid::parse_str(&ready.plan_id)?;
    let handle = host.clone();
    let result = tokio::task::spawn_blocking(move || {
        let plan = Switch::prepare(&handle, id, |message| message.contains(&ready.version))
            .map_err(|issue| io::Error::other(format!("prepare {issue:?}")))?;
        plan.run(&handle)
            .map_err(|issue| io::Error::other(format!("handoff {issue:?}")))
    })
    .await??;
    let HandoffResult::Observing { run: next } = result else {
        return Err("unexpected version rollback".into());
    };
    assert!(next.instance > run.instance);
    inventory(host, archive).await?;
    Ok(next)
}

#[tokio::test]
#[ignore = "requires isolated XDG homes, Xvfb, pinned Linux builds and official 1.14.12 archive"]
async fn official_version_install_crash_resume_and_rollback() -> TestResult {
    if let Ok(args) = std::env::var(RESUME) {
        let (dir, mixed, destination): (std::path::PathBuf, u16, std::net::SocketAddr) =
            serde_json::from_str(&args)?;
        let app = application(&dir)?;
        return resume(app.handle(), &dir.join("kernels"), mixed, destination).await;
    }
    let (dir, app) = fixture(NATIVE)?;
    let host = app.handle();
    let home = dir.path().join("kernels");
    let pin = pinned_plan(NATIVE)?;
    let (receivers, original) = start_source(host, NATIVE).await?;
    let source = resolve_app_paths(host)?.profiles_dir.join("test.yaml");
    let bytes = fs::read(&source)?;
    let stream = source_stream(&receivers).await?;
    update(host, &home)?;
    inventory(host, pin.expected_sha256.as_str()).await?;
    prove_stream(stream).await?;
    wait_for_stable(&home).await?;
    let trial = change(host, original, TAG, ASSET.1).await?;
    let state = host.state::<CoreState>();
    crash_extension(&state.0, trial)?;
    verify_restored(host, &receivers, trial, NATIVE, &home).await?;
    inventory(host, pin.expected_sha256.as_str()).await?;
    let restored = state.0.lock().unwrap().run_ref().ok_or("not restored")?;
    change(host, restored, TAG, ASSET.1).await?;
    wait_for_stable(&home).await?;
    inventory(host, ASSET.1).await?;
    delivered(receivers.mixed, b"one.invalid", &receivers.first)
        .await
        .map_err(io::Error::other)?;
    // Release the child without writing a user stop. A fresh process must
    // resolve the exact stable build with no in-memory installation evidence.
    let stop = state
        .0
        .lock()
        .unwrap()
        .extension_session()
        .unwrap()
        .stop_request();
    stop.interrupt(&state.0)?;
    let args =
        serde_json::to_string(&(dir.path(), receivers.mixed, receivers.first.local_addr()?))?;
    drop(receivers);
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--ignored",
            "--nocapture",
            "--exact",
            std::thread::current().name().ok_or("test name")?,
        ])
        .env(RESUME, args)
        .status()?;
    assert!(status.success());
    assert_eq!(
        zephyr_kernel_install::recovery::Store::acquire(&home)?
            .read()?
            .resume(),
        zephyr_kernel::recovery::Resume::Stopped
    );
    assert_eq!(fs::read(source)?, bytes);
    Ok(())
}

async fn resume(
    host: &tauri::AppHandle,
    home: &Path,
    mixed: u16,
    destination: std::net::SocketAddr,
) -> TestResult {
    let receiver = TcpListener::bind(destination).await?;
    host.state::<SettingsState>().0.lock().unwrap().kernel.kind = NATIVE;
    init_prism(host).await?;
    startup::begin(host, true);
    assert!(
        tokio::time::timeout(Duration::from_secs(45), startup::wait_for_ordinary(host))
            .await?
            .is_err()
    );
    let run = host
        .state::<CoreState>()
        .0
        .lock()
        .unwrap()
        .run_ref()
        .ok_or("cold recovery")?;
    inventory(host, ASSET.1).await?;
    delivered(mixed, b"one.invalid", &receiver)
        .await
        .map_err(io::Error::other)?;
    wait_for_stable(home).await?;
    let pin = pinned_plan(NATIVE)?;
    change(host, run, &pin.version.raw, pin.expected_sha256.as_str()).await?;
    wait_for_stable(home).await?;
    delivered(mixed, b"one.invalid", &receiver)
        .await
        .map_err(io::Error::other)?;
    let update = selected_build(host, NATIVE, TAG, ASSET.1)
        .map_err(Failure::code)?
        .ok_or("update")?;
    let build = update
        .lookup(home)
        .map_err(Failure::code)?
        .ok_or("missing")?;
    fs::write(
        build.executable().with_file_name("libcronet.so"),
        b"changed",
    )?;
    drop(build);
    let current = host
        .state::<CoreState>()
        .0
        .lock()
        .unwrap()
        .run_ref()
        .unwrap();
    let intent = version(current, TAG, ASSET.1)?;
    assert!(matches!(
        check::preflight(host.clone(), intent, tauri::ipc::Channel::new(|_| Ok(()))).await,
        Err(check::Blocked::State(crate::kernel::prepared::Issue::Build))
    ));
    assert_eq!(
        host.state::<CoreState>().0.lock().unwrap().run_ref(),
        Some(current)
    );
    stop_extension(host, home)
}
