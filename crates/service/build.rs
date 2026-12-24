//! Embeds a Windows version resource into `zephyr-service.exe`.
//!
//! The service ships inside the Windows installers and is code signed before
//! it is bundled. The signing policy only signs binaries whose product name
//! and product version match the app's, so the resource takes both from the
//! app's `tauri.conf.json` (the release workflow writes the tag's version
//! there before anything is built). Other targets get nothing.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if let Err(error) = embed_version_info() {
        println!("cargo:warning=zephyr-service version resource: {error}");
        std::process::exit(1);
    }
}

fn embed_version_info() -> Result<(), String> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
        .map_err(|error| format!("CARGO_MANIFEST_DIR: {error}"))?;
    let conf = PathBuf::from(manifest_dir).join("../../apps/desktop/src-tauri/tauri.conf.json");
    println!("cargo:rerun-if-changed={}", conf.display());

    let text = std::fs::read_to_string(&conf)
        .map_err(|error| format!("reading {}: {error}", conf.display()))?;
    let json: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("parsing {}: {error}", conf.display()))?;
    let version = json
        .get("version")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("{} has no \"version\"", conf.display()))?;
    let product = json
        .get("productName")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("{} has no \"productName\"", conf.display()))?;
    let numeric = numeric_version(version)?;

    let mut res = tauri_winres::WindowsResource::new();
    res.set("ProductName", product)
        .set("ProductVersion", version)
        .set("FileVersion", version)
        .set("FileDescription", "Zephyr TUN service")
        .set("InternalName", "zephyr-service")
        .set("OriginalFilename", "zephyr-service.exe")
        .set_version_info(tauri_winres::VersionInfo::PRODUCTVERSION, numeric)
        .set_version_info(tauri_winres::VersionInfo::FILEVERSION, numeric);
    res.compile()
        .map_err(|error| format!("compiling the resource: {error}"))
}

/// `MAJOR.MINOR.PATCH[-pre][+build]` packed as the four 16-bit words of a
/// Windows `VS_FIXEDFILEINFO` version, as tauri-build packs the app's: the
/// fourth word is the build metadata when it is a 16-bit number, else 0.
fn numeric_version(version: &str) -> Result<u64, String> {
    let (without_build, build) = version.split_once('+').unwrap_or((version, ""));
    let core = without_build.split('-').next().unwrap_or(without_build);
    let mut packed = 0_u64;
    let mut parts = core.split('.');
    for shift in [48_u32, 32, 16] {
        let part = parts
            .next()
            .ok_or_else(|| format!("version {version:?} is not MAJOR.MINOR.PATCH"))?;
        let value: u16 = part
            .parse()
            .map_err(|error| format!("version {version:?}: {part:?}: {error}"))?;
        packed |= u64::from(value) << shift;
    }
    if parts.next().is_some() {
        return Err(format!("version {version:?} is not MAJOR.MINOR.PATCH"));
    }
    Ok(packed | build.parse::<u16>().map(u64::from).unwrap_or(0))
}
