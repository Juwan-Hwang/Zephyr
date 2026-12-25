//! Exercise the production readiness sampler against a verified subprocess.
use super::{ProcessOwner, Supervisor};
use crate::kernel::control::ready::{initial, Start};
use std::{collections::BTreeMap, fs, net::TcpListener, path::Path, time::Duration};
use tokio::time::Instant;
use zephyr_kernel::{control::Fact, extension::pinned_plan, managed, KernelKind};
use zephyr_kernel_install::StagedBuild;

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_checked_child_retains_lease_until_exit() -> Result<(), Box<dyn std::error::Error>>
{
    let root = tempfile::tempdir()?;
    let kind = KernelKind::SingBox;
    let plan = pinned_plan(kind)?;
    let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let archive = fs::read(Path::new(&releases).join(filename))?;
    let probed = StagedBuild::pinned(root.path(), kind, &archive)?.install()?;
    let controller = TcpListener::bind("127.0.0.1:0")?;
    let proxy = TcpListener::bind("127.0.0.1:0")?;
    let port = controller.local_addr()?.port();
    let mixed = proxy.local_addr()?.port();
    let host = managed::Host {
        profile_id: "test",
        controller_port: port,
        secret: "abcdefghijklmnopqrstuvwxyz012345",
    };
    let source = format!("mixed-port: {mixed}\nexternal-controller: 127.0.0.1:{port}\nsecret: {}\nproxies: []\nproxy-groups: [{{name: G, type: select, proxies: [DIRECT]}}]\nrules: ['MATCH,G']\n", host.secret);
    let config = managed::prepare(
        &source,
        probed.evidence.features(),
        managed::Providers::default(),
        managed::NativeTrust::Unconfirmed,
        &host,
        None,
        [1; 32],
    )
    .map_err(|_issue| "translation")?
    .bind(BTreeMap::new())
    .map_err(|_issue| "binding")?
    .finish(&[])
    .map_err(|_issue| "audit")?;
    let checked = probed.check_managed(&config, &|| true)?;
    let file = checked.path();
    let (supervisor, mut exits) = Supervisor::channel();
    let owner = ProcessOwner::primary(17);
    drop((controller, proxy));
    let child = supervisor.start_checked(checked, owner)?;
    let identity = child.identity().ok_or("missing process identity")?;
    let deadline = Instant::now() + Duration::from_secs(45);
    let facts = loop {
        if let Some(sample) = initial(&child, &config, Start::Spawn, deadline).await {
            break sample;
        }
        if child.try_wait()?.is_some() || Instant::now() >= deadline {
            return Err("owned controller did not become ready".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(matches!(facts.endpoint, Fact::Observed(Some(value)) if value.port == mixed));
    assert!(file.is_file());
    assert_eq!(
        zephyr_kernel_install::uninstall(root.path(), kind)
            .err()
            .map(|error| error.kind()),
        Some(std::io::ErrorKind::WouldBlock)
    );
    child.terminate()?;
    let exit = exits.try_recv()?.report;
    assert!(exit.requested);
    assert_eq!(exit.kind, kind);
    assert_eq!(exit.owner.run, owner.run);
    assert_eq!(exit.process, Some(identity));
    assert!(!file.exists());
    assert!(exits.try_recv().is_err());
    zephyr_kernel_install::uninstall(root.path(), kind)?.cleanup()?;
    Ok(())
}
