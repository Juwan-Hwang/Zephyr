//! Offline adapter for bench/kernel. Accept only generated fixtures in private
//! directories, never paths or URLs from the YAML itself.
use std::{collections::BTreeMap, env, error::Error, fs, path::Path};
use zephyr_kernel::{extension::pinned_plan, managed, KernelKind};
use zephyr_kernel_install::{
    read_provider_file, write_new_private_file, ProbedBuild, StagedBuild, VerifiedBuild,
};

fn render(
    directory: &Path,
    controller_port: u16,
    build: ProbedBuild,
) -> Result<(), Box<dyn Error>> {
    let source = fs::read_to_string(directory.join("config.yaml"))?;
    let host = managed::Host {
        profile_id: "loopback",
        controller_port,
        secret: "abcdefghijklmnopqrstuvwxyz012345",
    };
    let scope = [1; 32];
    let plan = managed::ProviderPlan::collect(&source, host.profile_id, scope)
        .map_err(|issue| format!("collect {issue:?}"))?;
    let mut bodies = BTreeMap::new();
    for key in plan.requests().keys() {
        if !matches!(&key.source, managed::ProviderSource::File(path) if path == "nodes.yaml") {
            return Err("unexpected fixture dependency".into());
        }
        let body = read_provider_file(directory, "nodes.yaml", 65536, &|| true)?;
        bodies.insert(key.clone(), body.into());
    }
    let providers = plan
        .bind(bodies)
        .map_err(|issue| format!("bind {issue:?}"))?;
    let config = managed::prepare(
        &source,
        build.evidence.features(),
        providers,
        managed::NativeTrust::Unconfirmed,
        &host,
        None,
        scope,
    )
    .map_err(|issue| format!("prepare {issue:?}"))?
    .bind(BTreeMap::new())
    .map_err(|issue| format!("rules {issue:?}"))?
    .finish(&[])
    .map_err(|issue| format!("audit {issue:?}"))?;
    let checked = build.check_managed(&config, &|| true)?;
    checked.verify()?;
    let bytes = fs::read(checked.path())?;
    if !config.files().is_empty() || bytes != config.bytes() {
        return Err("expected a self-contained, checked configuration".into());
    }
    write_new_private_file(&directory.join("config.json"), &bytes)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let mode = args.next().ok_or("missing port or operation")?;
    let first = args.next().ok_or("missing fixture")?;
    if mode == "rollback" {
        let dir = Path::new(&first);
        let original = read_provider_file(dir, "config.yaml", 65536, &|| true)?;
        let ports = zephyr_kernel::mihomo::RollbackPorts::prepare(&original)
            .ok_or("cannot isolate rollback")?;
        write_new_private_file(&dir.join("closed.yaml"), ports.closed())?;
        write_new_private_file(
            &dir.join("ports.json"),
            &serde_json::to_vec(&ports.open().body)?,
        )?;
        return Ok(());
    }
    let port = mode.to_str().ok_or("invalid port")?.parse()?;
    let home = tempfile::tempdir()?;
    let kind = KernelKind::SingBox;
    let plan = pinned_plan(kind)?;
    let name = plan
        .url
        .path()
        .rsplit('/')
        .next()
        .ok_or("missing filename")?;
    let releases = env::var_os("ZEPHYR_RELEASE_DIR").ok_or("missing release directory")?;
    let archive = fs::read(Path::new(&releases).join(name))?;
    let build = StagedBuild::pinned(home.path(), kind, &archive)?.install()?;
    render(Path::new(&first), port, build)?;
    for directory in args {
        let build = VerifiedBuild::open(home.path(), kind)?.probe()?;
        render(Path::new(&directory), port, build)?;
    }
    Ok(())
}
