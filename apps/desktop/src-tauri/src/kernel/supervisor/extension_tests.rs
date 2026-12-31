//! Exercise the production readiness sampler against a verified subprocess.
use super::retry::FallbackCheck;
use super::{signal::Dispatch, ManagedChild, ProcessOwner, ProcessRole, RunRef, Supervisor};
use crate::core_manager::core::session::{RecoveryAccess, RecoverySource};
use crate::kernel::control::ready::{initial, Start};
use std::{collections::BTreeMap, fs, net::TcpListener, path::Path, sync::Arc, time::Duration};
use tokio::{
    net::UdpSocket,
    time::{timeout, Instant},
};
use zephyr_kernel::{control::Fact, extension::pinned_plan, managed, KernelKind};
use zephyr_kernel_install::StagedBuild;

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(in crate::kernel) mod continuity;

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(45)
}

// Each generation has the same controller, proxy listener and proxy group.
// Only its DNS upstream changes. Prove the packet reaches the right receiver.
async fn check_dns(listen: u16, servers: &[UdpSocket; 3], index: usize) -> TestResult {
    let client = UdpSocket::bind("127.0.0.1:0").await?;
    client
        .connect((std::net::Ipv4Addr::LOCALHOST, listen))
        .await?;
    let mut query =
        b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x01a\x07invalid\x00\x00\x01\x00\x01"
            .to_vec();
    query[13] = b'a' + u8::try_from(index)?;
    client.send(&query).await?;
    let mut packet = [0; 2048];
    let (size, peer) = timeout(
        Duration::from_secs(5),
        servers[index].recv_from(&mut packet),
    )
    .await??;
    assert!(size >= query.len());
    assert_eq!(&packet[12..query.len()], &query[12..]);
    let mut answer = query.clone();
    answer[..2].copy_from_slice(&packet[..2]);
    answer[2..4].copy_from_slice(&[0x81, 0x80]);
    answer[7] = 1;
    answer.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 127, 0, 0, 42]);
    servers[index].send_to(&answer, peer).await?;
    let count = timeout(Duration::from_secs(5), client.recv(&mut packet)).await??;
    assert_eq!(&packet[..2], &query[..2]);
    assert!(packet[..count].ends_with(&[127, 0, 0, 42]));
    for (i, server) in servers.iter().enumerate() {
        if i != index {
            assert_eq!(
                server.try_recv(&mut packet).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }
    Ok(())
}

async fn reload(
    child: &ManagedChild,
    owner: ProcessOwner,
    next: ProcessOwner,
    template: &managed::AuditedConfig,
    file: &Path,
) -> TestResult {
    for wrong in [
        ProcessOwner {
            role: ProcessRole::Helper,
            ..owner
        },
        ProcessOwner {
            operation: owner.operation + 3,
            ..owner
        },
        ProcessOwner::primary(999),
    ] {
        assert!(child
            .prepare_signal(wrong, next, template, &|| true)
            .is_err());
    }
    let plan = child.prepare_signal(owner, next, template, &|| true)?;
    let pair = plan.candidate();
    assert!(fs::read(file)? == pair.previous().bytes());
    assert!(initial(
        child,
        pair.next(),
        Start::Signal {
            previous: pair.previous()
        },
        deadline()
    )
    .await
    .is_none());
    let expected = Arc::clone(pair.next());
    assert_eq!(child.dispatch_signal(plan)?, Dispatch::AwaitingEvidence);
    assert!(child.reconcile_signal(next, Instant::now()).await.is_none());
    assert!(child.reconcile_signal(owner, deadline()).await.is_none());
    assert!(child
        .prepare_signal(owner, next, template, &|| true)
        .is_err());
    assert!(fs::read(file)? == expected.bytes());
    let late = child
        .reconcile_signal(next, deadline())
        .await
        .ok_or("missing new generation")?;
    let proof = child
        .reconcile_signal(next, deadline())
        .await
        .ok_or("lost new generation")?;
    let (confirmed, facts) = child.commit_signal(proof).ok_or("stale commit")?;
    assert!(Arc::ptr_eq(&expected, &confirmed));
    assert!(matches!(facts.endpoint, Fact::Observed(Some(_))));
    assert!(child.commit_signal(late).is_none());
    assert!(child
        .prepare_signal(owner, next, template, &|| true)
        .is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_checked_child_retains_lease_until_exit() -> TestResult {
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
    let dns = TcpListener::bind("127.0.0.1:0")?;
    let listener = UdpSocket::bind(dns.local_addr()?).await?;
    let listen = dns.local_addr()?.port();
    let servers = [
        UdpSocket::bind("127.0.0.1:0").await?,
        UdpSocket::bind("127.0.0.1:0").await?,
        UdpSocket::bind("127.0.0.1:0").await?,
    ];
    let make = |server: &UdpSocket| -> Result<_, Box<dyn std::error::Error>> {
        let text = format!(
            "{source}dns: {{enable: true, listen: '127.0.0.1:{listen}', nameserver: ['{}']}}\n",
            server.local_addr()?
        );
        Ok(managed::prepare(
            &text,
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
        .map_err(|_issue| "audit")?)
    };
    let config = Arc::new(make(&servers[0])?);
    let second = make(&servers[1])?;
    let third = make(&servers[2])?;
    let checked = probed.check_managed(&config, &|| true)?;
    let file = checked.path();
    let (supervisor, mut exits) = Supervisor::channel();
    let owner = ProcessOwner::primary(17);
    drop((controller, proxy, dns, listener));
    // The initiating thread has actually retired before the first connection.
    let child = std::thread::spawn(move || supervisor.start_checked(checked, owner))
        .join()
        .map_err(|_panic| "launch worker")??;
    let identity = child.identity().ok_or("missing process identity")?;
    let facts = child
        .confirm_managed(owner, config, deadline())
        .await
        .ok_or("initial observation")?;
    assert!(matches!(facts.endpoint, Fact::Observed(Some(value)) if value.port == mixed));
    let peer = child.primary_peer(owner.run);
    let groups = crate::kernel::control::ready::selectors(&peer, port, host.secret, || true)
        .await
        .ok_or("live group read")?;
    assert!(second.confirms_initial_groups(&groups));
    let refresh = child.refresh_handle(owner.run);
    check_idle(&refresh, mixed).await?;
    assert!(file.is_file());
    assert_eq!(
        zephyr_kernel_install::uninstall(root.path(), kind)
            .err()
            .map(|error| error.kind()),
        Some(std::io::ErrorKind::WouldBlock)
    );
    let change = |apply| ProcessOwner {
        run: RunRef::new(17, apply),
        operation: 100 + apply,
        ..owner
    };
    check_dns(listen, &servers, 0).await?;
    reload(&child, owner, change(1), &second, &file).await?;
    assert!(!peer.current());
    assert!(refresh.pending().is_none());
    assert!(refresh.tick().await.is_none());
    check_dns(listen, &servers, 1).await?;
    reload(&child, change(1), change(2), &third, &file).await?;
    check_dns(listen, &servers, 2).await?;
    assert_eq!(child.identity(), Some(identity));
    child.terminate()?;
    let exit = exits.try_recv()?.report;
    assert!(exit.requested);
    assert_eq!(exit.kind, kind);
    assert_eq!(exit.owner, change(2));
    assert_eq!(exit.process, Some(identity));
    assert!(!file.exists());
    assert!(exits.try_recv().is_err());
    zephyr_kernel_install::uninstall(root.path(), kind)?.cleanup()?;
    Ok(())
}

async fn fake_address(listen: u16, label: u8) -> Result<[u8; 4], Box<dyn std::error::Error>> {
    let client = UdpSocket::bind("127.0.0.1:0").await?;
    client
        .connect((std::net::Ipv4Addr::LOCALHOST, listen))
        .await?;
    let mut query =
        *b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x01a\x07invalid\x00\x00\x01\x00\x01";
    query[13] = label;
    client.send(&query).await?;
    let mut packet = [0; 2048];
    let size = timeout(Duration::from_secs(5), client.recv(&mut packet)).await??;
    assert!(size >= query.len() + 16);
    assert_eq!(packet[..2], query[..2]);
    assert_eq!(packet[2] & 0xfa, 0x80);
    assert_eq!(packet[3] & 15, 0);
    assert_eq!(&packet[4..8], &[0, 1, 0, 1]);
    assert_eq!(packet[12..query.len()], query[12..]);
    let answer = query.len()
        + if packet[query.len()] == 0xc0 {
            assert_eq!(packet[query.len() + 1], 12);
            2
        } else {
            assert_eq!(
                &packet[query.len()..query.len() * 2 - 16],
                &query[12..query.len() - 4]
            );
            query.len() - 16
        };
    assert!(size >= answer + 14);
    assert_eq!(&packet[answer..answer + 4], &[0, 1, 0, 1]);
    assert_eq!(&packet[answer + 8..answer + 11], &[0, 4, 198]);
    Ok(packet[answer + 10..answer + 14].try_into()?)
}

// Accept the permitted CONNECT rather than triggering a kernel's retry policy.
// The receiver and client verify the actual domain and end-to-end response.
async fn read_headers(
    stream: &mut tokio::net::TcpStream,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    use tokio::io::AsyncReadExt as _;
    let mut bytes = Vec::new();
    let until = Instant::now() + Duration::from_secs(4);
    while !bytes.ends_with(b"\r\n\r\n") {
        assert!(bytes.len() < 8192);
        bytes.push(tokio::time::timeout_at(until, stream.read_u8()).await??);
    }
    Ok(bytes)
}

async fn verify_old_address(
    mixed: u16,
    receiver: &tokio::net::TcpListener,
    address: [u8; 4],
    forwarded: bool,
) -> TestResult {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let target = std::net::Ipv4Addr::from(address);
    let mut client = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, mixed)).await?;
    client
        .write_all(
            format!("GET http://{target}:8080/ HTTP/1.1\r\nHost: {target}:8080\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await?;
    if forwarded {
        let (mut upstream, _) = timeout(Duration::from_secs(4), receiver.accept()).await??;
        assert!(read_headers(&mut upstream)
            .await?
            .starts_with(b"CONNECT b.invalid:8080 HTTP/"));
        upstream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        assert!(read_headers(&mut upstream)
            .await?
            .starts_with(b"GET / HTTP/"));
        upstream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
    }
    let mut status = [0; 12];
    timeout(Duration::from_secs(5), client.read_exact(&mut status)).await??;
    assert_eq!(
        &status,
        if forwarded {
            b"HTTP/1.1 200"
        } else {
            b"HTTP/1.1 502"
        }
    );
    assert!(timeout(Duration::from_millis(150), receiver.accept())
        .await
        .is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_fake_addresses_follow_profile_across_checked_restarts() -> TestResult {
    use zephyr_kernel_install::VerifiedBuild;
    let root = tempfile::tempdir()?;
    let kind = KernelKind::SingBox;
    let plan = pinned_plan(kind)?;
    let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let archive = fs::read(Path::new(&releases).join(filename))?;
    let build = StagedBuild::pinned(root.path(), kind, &archive)?.install()?;
    let controller = TcpListener::bind("127.0.0.1:0")?;
    let proxy = TcpListener::bind("127.0.0.1:0")?;
    let dns = TcpListener::bind("127.0.0.1:0")?;
    let listener = UdpSocket::bind(dns.local_addr()?).await?;
    let upstream = UdpSocket::bind("127.0.0.1:0").await?;
    let replacement = UdpSocket::bind("127.0.0.1:0").await?;
    let receiver = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let outbound = receiver.local_addr()?.port();
    let listen = dns.local_addr()?.port();
    let port = controller.local_addr()?.port();
    let mixed = proxy.local_addr()?.port();
    let make = |profile_id: &str,
                persist: bool,
                generation: u64|
     -> Result<_, Box<dyn std::error::Error>> {
        let secret = format!("{generation:032}");
        let host = managed::Host {
            profile_id,
            controller_port: port,
            secret: &secret,
        };
        let pool = if generation == 6 { 19 } else { 18 };
        let prefix = match generation {
            8 => 17,
            9 => 15,
            _ => 16,
        };
        // Change only the upstream on the first restart. A new database
        // here would swap A and B when they are queried in reverse order.
        let resolver = if generation == 2 {
            &replacement
        } else {
            &upstream
        };
        let text = format!("mixed-port: {mixed}\nexternal-controller: 127.0.0.1:{port}\nsecret: '{secret}'\nproxies: [{{name: E, type: http, server: 127.0.0.1, port: {outbound}}}]\nrules: ['DOMAIN,a.invalid,REJECT','DOMAIN,b.invalid,E','MATCH,REJECT']\nprofile: {{store-fake-ip: {persist}}}\ndns: {{enable: true, enhanced-mode: fake-ip, fake-ip-range: '198.{pool}.0.1/{prefix}', listen: '127.0.0.1:{listen}', nameserver: ['{}']}}\n", resolver.local_addr()?);
        Ok(Arc::new(
            managed::prepare(
                &text,
                build.evidence.features(),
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
            .map_err(|_issue| "audit")?,
        ))
    };
    let check = |config: &managed::AuditedConfig| {
        VerifiedBuild::open(root.path(), kind)?
            .probe_reusing(&|| true, Some(build.evidence.clone()))?
            .check_managed(config, &|| true)
    };
    let (supervisor, mut exits) = Supervisor::channel();
    drop((controller, proxy, dns, listener));
    let first = make("primary", true, 1)?;
    let checked = check(&first)?;
    let original = checked.path();
    let database = first.fake_ip_database().ok_or("missing database")?;
    let home = root.path().join(".fake-ip");
    assert!(!home.exists());
    let owner = ProcessOwner::primary(1);
    let child = supervisor.start_checked(checked, owner)?;
    child
        .confirm_managed(owner, Arc::clone(&first), deadline())
        .await
        .ok_or("initial")?;
    let a = fake_address(listen, b'a').await?;
    let b = fake_address(listen, b'b').await?;
    assert_ne!(a, b);
    assert_eq!(&a[..2], &[198, 18]);
    verify_old_address(mixed, &receiver, a, false).await?;
    verify_old_address(mixed, &receiver, b, true).await?;
    assert!(zephyr_kernel_install::BundledPool::new(
        root.path(),
        root.path(),
        [198, 18, 0, 1, 16],
        false
    )
    .reserve()
    .is_err());
    verify_old_address(mixed, &receiver, a, false).await?;
    let other = make("other", true, 3)?;
    let transient = make("primary", false, 5)?;
    for overlap in [
        Arc::clone(&other),
        Arc::clone(&transient),
        make("primary", true, 8)?,
        make("primary", true, 9)?,
    ] {
        let blocked = check(&overlap).err().ok_or("overlapping cache accepted")?;
        assert!(zephyr_kernel_install::CheckedConfig::cache_unavailable(
            &blocked
        ));
        assert_eq!(fake_address(listen, b'b').await?, b);
        verify_old_address(mixed, &receiver, a, false).await?;
        verify_old_address(mixed, &receiver, b, true).await?;
    }
    let second = make("primary", true, 2)?;
    let mut restart = check(&second)?;
    assert_ne!(restart.path(), original);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let files = restart.verify_for_admission()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o750))?;
        assert!(restart.verify_cache_policy().is_err());
        assert!(files.confirm().is_err());
        verify_old_address(mixed, &receiver, a, false).await?;
        verify_old_address(mixed, &receiver, b, true).await?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        files.confirm()?;
    }
    assert!(!restart.working_directory().join(database).exists());
    assert_eq!(
        restart.run_command().err().map(|error| error.kind()),
        Some(std::io::ErrorKind::WouldBlock)
    );
    assert_eq!(fake_address(listen, b'a').await?, a);
    child.terminate()?;
    assert!(exits.try_recv()?.report.requested);
    assert!(!original.exists());
    assert!(home.join(database).metadata()?.len() > 0);
    let previous_contents = fs::read(home.join(database))?;
    for overlap in [other, transient] {
        let blocked = check(&overlap).err().ok_or("stale client address reused")?;
        assert!(zephyr_kernel_install::CheckedConfig::cache_unavailable(
            &blocked
        ));
    }
    let rollback = make("primary", true, 4)?;
    let different_pool = make("primary", true, 6)?;
    let original_pool = make("primary", true, 7)?;
    let mut y_first = a;
    let mut y_second = b;
    y_first[1] = 19;
    y_second[1] = 19;
    for (id, receipt, config, expected) in [
        (2, restart, second, [b, a]),
        (4, check(&rollback)?, rollback, [b, a]),
        (
            6,
            check(&different_pool)?,
            different_pool,
            [y_first, y_second],
        ),
        (7, check(&original_pool)?, original_pool, [b, a]),
    ] {
        let owner = ProcessOwner::primary(id);
        let child = supervisor.start_checked(receipt, owner)?;
        child
            .confirm_managed(owner, config, deadline())
            .await
            .ok_or("restart")?;
        assert_eq!(
            [
                fake_address(listen, b'b').await?,
                fake_address(listen, b'a').await?
            ],
            expected,
            "generation {id}"
        );
        if matches!(id, 2 | 4 | 7) {
            verify_old_address(mixed, &receiver, a, false).await?;
            verify_old_address(mixed, &receiver, b, true).await?;
        }
        if id == 7 {
            let third = fake_address(listen, b'c').await?;
            assert!(third != a && third != b);
        }
        child.terminate()?;
        assert_eq!(exits.try_recv()?.report.owner, owner);
    }
    let path = home.join(database);
    let latest = fs::read(&path)?;
    assert!(latest != previous_contents);
    for stale in [b"".as_slice(), previous_contents.as_slice()] {
        let mut pending = check(&first)?;
        let files = pending.verify_for_admission()?;
        fs::write(&path, stale)?;
        assert!(files.confirm().is_err());
        assert!(pending.primary_command().is_err());
        let denied = check(&first).err().ok_or("stale assignments admitted")?;
        assert!(zephyr_kernel_install::CheckedConfig::cache_unavailable(
            &denied
        ));
        fs::write(&path, &latest)?;
    }
    drop(check(&first)?);
    assert!(exits.try_recv().is_err());
    for server in [upstream, replacement] {
        assert_eq!(
            server.try_recv(&mut [0; 512]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    Ok(())
}

// Keep an idle TCP tunnel open. A flat traffic graph alone must not trigger
// a restart. Verify the tunnel survived before releasing it for quiet sampling.
async fn check_idle(refresh: &super::idle::RefreshHandle, mixed: u16) -> TestResult {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use zephyr_kernel::reload::{
        idle::{Decision, Refresh},
        ReloadCause,
    };
    let request = Refresh {
        operation: 1,
        cause: ReloadCause::SubscriptionUpdate,
    };
    let next = Refresh {
        operation: 2,
        cause: ReloadCause::RuleSetRefresh,
    };
    assert!(refresh.tick().await.is_none());
    let receiver = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = receiver.local_addr()?;
    let mut client = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, mixed)).await?;
    client
        .write_all(format!("CONNECT {address} HTTP/1.1\r\nHost: {address}\r\n\r\nhello").as_bytes())
        .await?;
    let (mut server, _) = timeout(Duration::from_secs(5), receiver.accept()).await??;
    let mut packet = [0; 5];
    timeout(Duration::from_secs(5), server.read_exact(&mut packet)).await??;
    assert_eq!(&packet, b"hello");
    assert_eq!(refresh.submit(request), Some(Decision::Waiting));
    for _ in 0..6 {
        assert_eq!(refresh.tick().await, Some(Decision::Waiting));
        tokio::time::sleep(Duration::from_millis(850)).await;
    }
    client.write_all(b"again").await?;
    timeout(Duration::from_secs(5), server.read_exact(&mut packet)).await??;
    assert_eq!(&packet, b"again");
    drop((server, client));
    assert_eq!(refresh.submit(next), Some(Decision::Waiting));
    assert_eq!(refresh.defer(request.operation), Some(Decision::Stale));
    let start = Instant::now();
    timeout(Duration::from_secs(20), async {
        loop {
            match refresh.tick().await {
                Some(Decision::Apply(actual)) => {
                    assert_eq!(actual, next);
                    break;
                }
                other => assert_eq!(other, Some(Decision::Waiting)),
            }
            tokio::time::sleep(Duration::from_millis(850)).await;
        }
    })
    .await?;
    assert!(start.elapsed() >= Duration::from_secs(3));
    assert_eq!(
        refresh.submit(Refresh {
            operation: 3,
            ..request
        }),
        Some(Decision::Waiting)
    );
    assert_eq!(refresh.defer(3), Some(Decision::Deferred));
    assert!(refresh.tick().await.is_none());
    Ok(())
}

async fn reject_damaged_handoffs(
    root: &Path,
    store: &mut zephyr_kernel_install::recovery::Store,
    key: &[u8; 32],
    first: &ManagedChild,
    source: &zephyr_kernel_install::NativeAttachment,
    binding: &super::recovery::NativeBinding,
    prior: &super::recovery::NativeBinding,
) -> TestResult {
    use super::recovery::NativeCandidate;
    use zephyr_kernel::recovery::Resume;
    use zephyr_kernel_install::VerifiedBuild;
    let old = root
        .join(".recovery")
        .join(format!("snapshot.v1-{}", "01".repeat(16)));
    let hidden = root.join("removed");
    for (damage, missing) in [(true, false), (false, true), (true, true)] {
        let stable = store.read()?;
        let base = stable.active().unwrap().current();
        let build = VerifiedBuild::open(root, KernelKind::SingBox)?;
        let checked = source
            .check(build, &|| true)
            .map_err(|_issue| "failed check")?;
        let config = checked.path();
        let candidate = NativeCandidate::prepare(
            source,
            checked,
            key,
            ProcessOwner::primary(3),
            binding.clone(),
        )?;
        let reserved = candidate.reserve(store, &stable, base, None)?;
        if missing {
            fs::rename(&old, &hidden)?;
        }
        if damage && missing {
            fs::remove_file(&config)?;
        }
        let previous = RecoverySource {
            snapshot: base.unwrap(),
            access: RecoveryAccess::Native(prior.clone()),
        };
        let verified = reserved.preflight(
            store,
            &FallbackCheck {
                root,
                key,
                source: Some(&previous),
                authorize: &|_| Ok(()),
            },
        );
        if missing {
            assert!(verified.is_err());
            fs::rename(&hidden, &old)?;
        } else {
            // Edit after the expensive pass, during the lifecycle lock wait.
            let ready = verified?;
            fs::write(&config, b"[]")?;
            assert!(ready.begin(store, first.identity()).is_err());
        }
        assert_eq!(store.read()?.resume(), Resume::Normal);
        assert_eq!(store.read()?.active(), stable.active());
        assert_eq!(
            first
                .confirm_native(ProcessOwner::primary(1), deadline())
                .await,
            Some(super::native::NativeObservation::LocalHandshakes(1))
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_native_recovery() -> TestResult {
    use super::native::NativeObservation;
    use super::recovery::{NativeBinding, Rollback, SessionHost};
    use crate::core_manager::core::session::NativeOwner;
    use std::io;
    use zephyr_kernel::recovery::{Journal, Resume, Snapshot};
    use zephyr_kernel_install::{recovery::Store, NativeSource, VerifiedBuild};
    let root = tempfile::tempdir()?;
    let kind = KernelKind::SingBox;
    let plan = pinned_plan(kind)?;
    let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let archive = fs::read(Path::new(&releases).join(filename))?;
    drop(StagedBuild::pinned(root.path(), kind, &archive)?.install()?);
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let bytes = format!("{{ // keep comment\r\n\"inbounds\":[{{\"type\":\"mixed\",\"listen\":\"127.0.0.1\",\"listen_port\":{port}}}],\r\n}}");
    let original = root.path().join("selected.jsonc");
    let prepare = |text: &str| -> Result<_, Box<dyn std::error::Error>> {
        fs::write(&original, text)?;
        let (source, _) = NativeSource::select(&original)
            .and_then(|doc| doc.attach(&[]))
            .map_err(|_issue| "selection")?;
        fs::remove_file(&original)?;
        let checked = source
            .check(VerifiedBuild::open(root.path(), kind)?, &|| true)
            .map_err(|_issue| "check")?;
        Ok((source, checked))
    };
    let (old, checked) = prepare(&bytes)?;
    let (second, other) = prepare("{}")?;
    let (supervisor, mut exits) = Supervisor::channel();
    let mut store = Store::acquire(root.path())?;
    let key = [8; 32];
    let owner = ProcessOwner::primary(1);
    let next = ProcessOwner::primary(3);
    let restored = ProcessOwner {
        operation: next.operation,
        ..ProcessOwner::primary(5)
    };
    let run = restored.run.durable()?;
    let a = Snapshot {
        id: [1; 16],
        run: owner.run.durable()?,
    };
    assert!(old.seal_native(&other, &key, a.id, b"a").is_err());
    let prior = NativeBinding {
        profile: "older".to_owned(),
        source_revision: checked.native_revision().ok_or("revision")?,
        intent_revision: 1,
    };
    let previous = prior.seal(&old, &checked, &key, a.id)?;
    assert!(prior.seal(&second, &other, &key, a.id).is_err());
    let binding = NativeBinding {
        profile: "trial".to_owned(),
        source_revision: other.native_revision().ok_or("revision")?,
        intent_revision: 2,
    };
    let candidate =
        super::recovery::NativeCandidate::prepare(&second, other, &key, next, binding.clone())?;
    drop((old, listener));
    let first = supervisor.start_checked(checked, owner)?;
    assert!(store.require_retired().is_err());
    assert!(!first.primary_peer(owner.run).current());
    assert!(first
        .confirm_native(ProcessOwner::primary(2), deadline())
        .await
        .is_none());
    let evidence = NativeObservation::LocalHandshakes(1);
    assert_eq!(
        first.confirm_native(owner, deadline()).await,
        Some(evidence)
    );
    // A monitor holding the process lock must neither cause a false exit
    // nor allow the handshake to overrun its deadline.
    let process = Arc::clone(&first.0);
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (unlock, release) = std::sync::mpsc::channel();
    let holder = tokio::task::spawn_blocking(move || {
        let guard = super::lock(&process);
        locked.send(()).unwrap();
        release.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(guard);
    });
    ready.await?;
    let short = Instant::now() + Duration::from_millis(25);
    assert!(first.confirm_native(owner, short).await.is_none());
    assert!(Instant::now() >= short);
    let (observed, ()) = tokio::join!(first.confirm_native(owner, deadline()), async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        unlock.send(()).unwrap();
    });
    holder.await?;
    assert_eq!(observed, Some(evidence));
    let initial = zephyr_kernel::recovery::Change {
        operation: owner.operation,
        target: a,
    };
    let pending = store.reserve(&Journal::default(), initial, None, &[previous])?;
    let starting = store.update(&pending, |j| j.apply(initial, None))?;
    let watching = store.update(&starting, |j| j.verified(initial))?;
    let since = std::time::Instant::now();
    let mut samples = zephyr_kernel::recovery::Observation::new(initial, since);
    samples.sample(initial, since + Duration::from_secs(10), true)?;
    store.update(&watching, |j| j.promote(&samples))?;
    reject_damaged_handoffs(
        root.path(),
        &mut store,
        &key,
        &first,
        &second,
        &binding,
        &prior,
    )
    .await?;
    drop(second);
    let stable = store.read()?;
    let reservation = candidate.reserve(&mut store, &stable, Some(a), None)?;
    assert_eq!(
        first.confirm_native(owner, deadline()).await,
        Some(evidence)
    );
    let delivery = reservation
        .preflight(
            &mut store,
            &FallbackCheck {
                root: root.path(),
                key: &key,
                source: Some(&RecoverySource {
                    snapshot: a,
                    access: RecoveryAccess::Native(prior.clone()),
                }),
                authorize: &|older| {
                    assert!(older == &prior);
                    Ok(())
                },
            },
        )?
        .begin(&mut store, first.identity())?;
    let change = delivery.change();
    assert_eq!(store.read()?.resume(), Resume::RollBack);
    let slot = std::sync::Mutex::new(crate::core_manager::CoreData::new());
    let base = super::recovery::NativeRun {
        child: first,
        owner,
        started_at: std::time::Instant::now(),
        snapshot: a,
        binding: prior.clone(),
        evidence,
    };
    assert!(slot.lock().unwrap().publish_extension(0, base, ()).is_ok());
    let (published, mut writer, monitor, mut window, mut late_window) =
        tokio::task::spawn_blocking(move || {
            let allowed = |current: &NativeBinding| {
                assert_eq!(current.intent_revision, 2);
                assert_eq!(current.profile, "trial");
                Ok(())
            };
            assert!(NativeOwner::capture(&slot, 0, &|| false, &allowed).is_err());
            let mut applying = NativeOwner::capture(&slot, 1, &|| false, &allowed)?;
            assert_eq!(applying.snapshot(), Some(a));
            let mut unrelated = *store.read()?.active().unwrap();
            unrelated.displaced = None;
            assert!(applying.retire(&unrelated).is_err());
            let trial = delivery.launch(&mut store, &supervisor, &mut applying)?;
            assert_eq!(trial.evidence, NativeObservation::ProcessOnly);
            let window = super::observe::StabilityWindow::native(&trial).unwrap();
            let late = super::observe::StabilityWindow::native(&trial).unwrap();
            applying.publish(trial)?;
            assert_eq!(slot.lock().unwrap().run_ref(), Some(next.run));
            Ok::<_, io::Error>((slot, store, supervisor, window, late))
        })
        .await??;
    let watching = writer.read()?;
    assert_eq!(watching.resume(), Resume::VerifyTarget);
    assert_eq!(window.change(), change);
    assert_eq!(
        window.tick().await,
        Some(zephyr_kernel::recovery::Health::Pending)
    );
    assert!(window.promote(&mut writer).is_err());
    assert_eq!(writer.read()?, watching);
    // Drop a probe while it is still waiting for process-only evidence. The
    // full ten seconds must be observed on the new network, including after
    // a successful probe that happened just before a wake.
    let (decision, reset_at) = tokio::join!(window.wait(), async {
        tokio::time::sleep(Duration::from_millis(850)).await;
        super::network::invalidate();
        Instant::now()
    });
    assert_eq!(decision, Some(zephyr_kernel::recovery::Health::Stable));
    assert!(reset_at.elapsed() >= Duration::from_secs(10));
    assert!(window.evidence_current());
    super::network::invalidate();
    assert!(!window.evidence_current());
    assert!(window.promote(&mut writer).is_err());
    assert_eq!(writer.read()?, watching);
    let retired = published.lock().unwrap().retire_extension(next).unwrap();
    super::lock(&retired.0).stop(true)?;
    assert_eq!(
        late_window.tick().await,
        Some(zephyr_kernel::recovery::Health::Restore)
    );
    drop(writer);
    let (mut reopened, interrupted) = Store::startup(root.path())?.ok_or("missing transition")?;
    assert_eq!(interrupted.resume(), Resume::VerifyTarget);
    struct Host {
        retired: ManagedChild,
        prior: NativeBinding,
        committed: bool,
    }
    impl SessionHost for Host {
        fn stopping(&self) -> bool {
            false
        }
        fn retire(&mut self, transition: &zephyr_kernel::recovery::Transition) -> io::Result<()> {
            assert_eq!(transition.change.target.run.instance, 3);
            assert!(self.retired.try_wait()?.is_some());
            Ok(())
        }
        fn authorize(&self, previous: &NativeBinding) -> io::Result<()> {
            assert!(previous == &self.prior);
            Ok(())
        }
        fn commit(&mut self, live: &super::recovery::NativeRun) -> io::Result<()> {
            self.authorize(&live.binding)?;
            assert!(!self.committed);
            self.committed = true;
            Ok(())
        }
    }
    let home = root.path().to_owned();
    let (live, supervisor) = tokio::task::spawn_blocking(move || {
        let mut host = Host {
            retired,
            prior,
            committed: false,
        };
        let live = Rollback {
            store: &mut reopened,
            expected: &interrupted,
            owner: restored,
            supervisor: &monitor,
        }
        .native(&home, &key, &mut host, false)
        .expect("verified recovery");
        assert!(host.committed);
        assert!(late_window.promote(&mut reopened).is_err());
        let done = reopened.read()?;
        assert_eq!(done.resume(), Resume::Normal);
        assert_eq!(
            done.active().unwrap().stage,
            zephyr_kernel::recovery::Stage::Restored(run)
        );

        Ok::<_, io::Error>((live, monitor))
    })
    .await??;
    assert_eq!(live.owner, restored);
    assert_eq!(live.snapshot, Snapshot { run, ..a });
    assert_eq!(live.evidence, evidence);
    let file = super::lock(&live.child.0).checked.as_ref().unwrap().path();
    assert!(fs::read(file)? == bytes.as_bytes());
    let mut state = crate::core_manager::CoreData::new();
    state.set_last_port(Some(9090));
    state.set_last_secret("old credential".to_owned());
    state.set_last_config_path(Some("previous.yaml".to_owned()));
    state.set_speed_test_group_owned(Some(true));
    let stale = state
        .publish_extension(1, live, ())
        .expect_err("wrong revision");
    assert_eq!(state.last_port(), Some(9090));
    assert!(state.publish_extension(0, *stale, ()).is_ok());
    state.set_last_secret("late credential".to_owned());
    state.set_last_port(Some(9090));
    state.set_confirmed_runtime_config(Some("mode: direct".to_owned()));
    assert_eq!(state.run_ref(), Some(restored.run));
    assert_eq!(state.kernel(), kind);
    assert!(state.last_secret().is_empty());
    assert!(state.last_config_path().is_none());
    assert!(state.last_port().is_none());
    assert!(state.last_proxy_endpoint().is_none());
    assert!(state.speed_test_group_owned().is_none());
    assert!(state.confirmed_runtime_config().is_none());
    assert!(!state.accepts_revision(Some(999)));
    assert!(state.retire_extension(next).is_none());
    for expected in [owner, next] {
        let exit = exits.try_recv()?.report;
        assert!(exit.requested);
        assert_eq!(exit.owner, expected);
    }
    // Simulate an unexpected OS termination after rollback. A delayed stop
    // from this generation must not be able to retire its replacement.
    let late = state.native_session().unwrap().stop_request();
    let process = state.process().unwrap();
    super::lock(&process.0).child.kill()?;
    let exit = timeout(Duration::from_secs(5), exits.recv())
        .await?
        .unwrap()
        .report;
    assert_eq!(exit.owner, restored);
    assert!(exit.abrupt_primary());
    let writer = Store::acquire(root.path())?;
    let retry = super::retry::RetryRequest::schedule(&writer, &exit).unwrap();
    drop(writer);
    let due = retry.due().unwrap();
    tokio::time::sleep_until(due.into()).await;
    let state_lock = std::sync::Mutex::new(state);
    let path = root.path().to_owned();
    let (restarted_slot, replacement) = tokio::task::spawn_blocking(move || {
        let plan = retry
            .prepare(Store::acquire(&path)?, &path, &key, &|| true)
            .unwrap();
        let mut store = Store::acquire(&path)?;
        let mut host =
            NativeOwner::capture(&state_lock, restored.run.instance, &|| false, &|_| Ok(()))?;
        assert_eq!(Some(plan.previous()), host.snapshot());
        let admission = plan.admit(&mut store, &supervisor, &mut host).unwrap();
        let current = admission.launch(&mut host).unwrap();
        let replacement = current.owner;
        assert_eq!(current.snapshot.id, a.id);
        assert_eq!(current.evidence, evidence);
        assert!(replacement.run.instance > restored.run.instance);
        host.publish(current)?;
        assert!(super::retry::RetryRequest::schedule(&store, &exit).is_err());
        Ok::<_, io::Error>((state_lock, replacement))
    })
    .await??;
    let stop = restarted_slot
        .lock()
        .unwrap()
        .native_session()
        .unwrap()
        .stop_request();
    let mut stopping = Store::acquire(root.path())?;
    assert_eq!(stopping.read()?.resume(), Resume::Normal);
    assert!(late.execute(&mut stopping, &restarted_slot).is_err());
    assert!(stopping.require_retired().is_err());
    stop.execute(&mut stopping, &restarted_slot)?;
    stopping.require_retired()?;
    let stopped = stopping.read()?;
    assert_eq!(stopped.resume(), Resume::Stopped);
    assert_eq!(stopping.read()?, stopped);
    let idle = restarted_slot.into_inner().unwrap();
    assert!(idle.run_ref().is_none());
    assert!(idle.native_session().is_none());
    assert!(idle.instance_revision() > restored.run.instance);
    let final_exit = exits.try_recv()?.report;
    assert!(final_exit.requested);
    assert_eq!(final_exit.owner, replacement);
    assert!(exits.try_recv().is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_cold_recovery_stop_during_last_authorization() -> TestResult {
    use super::{recovery::NativeBinding, retry::RetryRequest};
    use crate::core_manager::{core::session::NativeOwner, CoreData};
    use std::{cell::Cell, io, sync::Mutex};
    use zephyr_kernel::recovery::{Change, Journal, Observation, Resume, Snapshot};
    use zephyr_kernel_install::{recovery::Store, NativeSource};

    let root = tempfile::tempdir()?;
    let kind = KernelKind::SingBox;
    let plan = pinned_plan(kind)?;
    let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let archive = fs::read(Path::new(&releases).join(filename))?;
    let build = StagedBuild::pinned(root.path(), kind, &archive)?.install()?;
    drop(archive);
    let original = root.path().join("selected.jsonc");
    let bytes = b"{ // original native document
}";
    fs::write(&original, bytes)?;
    let (source, _) = NativeSource::select(&original)
        .and_then(|doc| doc.attach(&[]))
        .map_err(|_issue| "selection")?;
    fs::remove_file(&original)?;
    drop(build);
    let checked = source
        .check(
            zephyr_kernel_install::VerifiedBuild::open(root.path(), kind)?,
            &|| true,
        )
        .map_err(|_issue| "check")?;
    let key = [55; 32];
    let mut run = ProcessOwner::primary(91).run.durable()?;
    run.session[0] ^= 1;
    let target = Snapshot { id: [9; 16], run };
    let change = Change {
        operation: 17,
        target,
    };
    let binding = NativeBinding {
        profile: uuid::Uuid::new_v4().to_string(),
        source_revision: checked.native_revision().ok_or("revision")?,
        intent_revision: change.operation,
    };
    let image = binding.seal(&source, &checked, &key, target.id)?;
    drop((checked, source));
    let mut writer = Store::acquire(root.path())?;
    let pending = writer.reserve(&Journal::default(), change, None, &[image])?;
    let applying = writer.update(&pending, |j| j.apply(change, None))?;
    let watching = writer.update(&applying, |j| j.verified(change))?;
    let now = std::time::Instant::now();
    let mut window = Observation::new(change, now);
    window.sample(change, now + Duration::from_secs(10), true)?;
    writer.update(&watching, |j| j.promote(&window))?;
    drop(writer);
    let (store, stable) = Store::startup(root.path())?.unwrap();
    let retry = RetryRequest::startup(&store, stable, &key).unwrap();
    drop(store);
    tokio::time::sleep_until(retry.due().unwrap().into()).await;
    let (supervisor, mut exits) = Supervisor::channel();
    let home = root.path().to_owned();
    let owner = tokio::task::spawn_blocking(move || {
        let prepared = retry
            .prepare(Store::acquire(&home)?, &home, &key, &|| true)
            .unwrap();
        let mut writer = Store::acquire(&home)?;
        let slot = Mutex::new(CoreData::new());
        let stopped = Cell::new(false);
        let armed = Cell::new(false);
        let stopping = || stopped.get();
        let authorize = |actual: &NativeBinding| {
            assert!(actual == &binding);
            if armed.get() {
                Store::request_stop(&home)?;
                stopped.set(true);
            }
            Ok(())
        };
        let mut host = NativeOwner::capture(&slot, 0, &stopping, &authorize)?;
        let admitted = prepared.admit(&mut writer, &supervisor, &mut host).unwrap();
        let live = admitted.launch(&mut host).unwrap();
        let owner = live.owner;
        assert_eq!(owner.run.instance, 1);
        assert_ne!(live.snapshot.run.session, target.run.session);
        assert_eq!(live.snapshot.id, target.id);
        let file = super::lock(&live.child.0).checked.as_ref().unwrap().path();
        assert!(fs::read(file)? == bytes);
        assert!(writer.require_retired().is_err());
        armed.set(true);
        assert!(host.publish(live).is_err());
        assert!(stopped.get());
        assert!(slot.lock().unwrap().process().is_none());
        Ok::<_, io::Error>(owner)
    })
    .await??;
    let exit = timeout(Duration::from_secs(5), exits.recv())
        .await?
        .unwrap()
        .report;
    assert!(exit.requested);
    assert_eq!(exit.owner, owner);
    let (lease, record) = Store::startup(root.path())?.unwrap();
    assert_eq!(record.resume(), Resume::Stopped);
    assert!(RetryRequest::startup(&lease, record, &key).is_err());
    Ok(())
}

type ManagedSlot<'a> =
    crate::core_manager::core::session::SessionOwner<'a, super::recovery::managed::ManagedRun>;

struct ManagedHost<'a> {
    slot: ManagedSlot<'a>,
    commits: Vec<u64>,
}

impl
    super::recovery::SessionHost<
        crate::kernel::providers::recovery::Binding,
        super::recovery::managed::ManagedRun,
    > for ManagedHost<'_>
{
    fn stopping(&self) -> bool {
        false
    }

    fn retire(&mut self, transition: &zephyr_kernel::recovery::Transition) -> std::io::Result<()> {
        self.slot.retire(transition)
    }

    fn authorize(
        &self,
        binding: &crate::kernel::providers::recovery::Binding,
    ) -> std::io::Result<()> {
        self.slot.authorize(binding)
    }

    fn commit(&mut self, live: &super::recovery::managed::ManagedRun) -> std::io::Result<()> {
        assert!(live.current());
        assert!(matches!(live.facts.endpoint, Fact::Observed(Some(_))));
        self.slot.commit(live)?;
        self.commits.push(live.owner.run.instance);
        if live.owner.run.instance == 5 {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
}

fn assert_rotation(previous: &managed::AuditedConfig, current: &managed::AuditedConfig) {
    assert!(previous.host().unwrap().secret != current.host().unwrap().secret);
    assert!(previous.bytes() != current.bytes());
    assert_eq!(previous.effective_output(), current.effective_output());
    assert_eq!(previous.fake_ip_database(), current.fake_ip_database());
}

fn check_managed_foreground(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    archived: &managed::AuditedConfig,
    mixed: u16,
) -> std::io::Result<super::foreground::Capture> {
    use super::{foreground::Capture, network, observe::ExtensionWake};
    use crate::kernel::control::ready::write_primary;
    use zephyr_kernel::ClashRequest;
    let runtime = tokio::runtime::Handle::current();
    let (sample, peer, proxy, wake) = {
        let core = state.lock().unwrap();
        let net = network::revision();
        assert!(Capture::read(&core, net.wrapping_add(1)).is_none());
        assert!(ExtensionWake::capture(&core, net.wrapping_add(1)).is_none());
        (
            Capture::read(&core, net).unwrap(),
            core.process()
                .unwrap()
                .primary_peer(core.run_ref().unwrap()),
            crate::kernel::providers::ManagedProxy::capture(&core).unwrap(),
            ExtensionWake::capture(&core, net).unwrap(),
        )
    };
    let host = archived.host().unwrap();
    let change = |request: ClashRequest| {
        runtime
            .block_on(write_primary(
                &peer,
                host.controller_port,
                host.secret,
                &request,
                deadline(),
                || true,
            ))
            .unwrap();
    };
    let stream = runtime.block_on(preserved_stream(mixed))?;
    let initial = sample.delivered(deadline()).unwrap();
    assert!(initial
        .iter()
        .any(|s| s.pair().group == "GLOBAL" && s.pair().member == "DIRECT"));
    assert!(sample.delivered(Instant::now()).is_none());
    change(ClashRequest::select("GLOBAL", "REJECT"));
    assert!(sample.delivered(deadline()).is_none());
    assert!(runtime.block_on(wake.probe(deadline())));
    assert!(sample.delivered(deadline()).is_none());
    change(ClashRequest::select("GLOBAL", "DIRECT"));
    assert!(sample.delivered(deadline()).unwrap() == initial);
    change(ClashRequest::patch_mode("direct"));
    assert!(!runtime.block_on(wake.probe(Instant::now() + Duration::from_millis(300))));
    assert!(runtime.block_on(proxy.connect(deadline())).is_none());
    assert!(sample.delivered(deadline()).is_none());
    change(ClashRequest::patch_mode("rule"));
    assert!(runtime.block_on(wake.probe(deadline())));
    assert!(wake.current(&state.lock().unwrap()));
    assert!(sample.delivered(deadline()).unwrap() == initial);
    assert!(sample.current(&state.lock().unwrap()));
    runtime.block_on(prove_stream(stream))?;
    Ok(sample)
}

fn restore_evidence(
    core: &crate::core_manager::CoreData,
    run: RunRef,
) -> Result<Option<bool>, crate::kernel::prepared::Issue> {
    let expected = serde_json::from_value(serde_json::to_value(run).unwrap()).unwrap();
    crate::kernel::prepared::native::startup::restore_tun(core, &expected)
}

fn check_native_handoff(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    previous: &super::foreground::Capture,
) -> super::observe::ExtensionWake {
    let native = state.lock().unwrap();
    assert_eq!(
        restore_evidence(&native, native.run_ref().unwrap()),
        Err(crate::kernel::prepared::Issue::Unconfirmed)
    );
    drop(native);
    let wake =
        super::observe::ExtensionWake::capture(&state.lock().unwrap(), super::network::revision())
            .unwrap();
    assert!(tokio::runtime::Handle::current().block_on(wake.probe(deadline())));
    assert!(!previous.current(&state.lock().unwrap()));
    assert!(previous.delivered(deadline()).is_none());
    wake
}

fn check_retired_wake(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    wake: &super::observe::ExtensionWake,
) {
    assert!(!wake.current(&state.lock().unwrap()));
    assert!(!tokio::runtime::Handle::current().block_on(wake.probe(deadline())));
}

fn check_managed_publication(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    first_run: RunRef,
    mixed: u16,
    bytes: &[u8],
) -> crate::core_manager::core::session::ExtensionStop {
    use crate::core_manager::core::session::Mode;
    let mut active = state.lock().unwrap();
    assert_eq!(active.run_ref(), Some(first_run));
    assert_eq!(restore_evidence(&active, first_run), Ok(Some(false)));
    let different = RunRef {
        apply: first_run.apply + 1,
        ..first_run
    };
    assert_eq!(
        restore_evidence(&active, different),
        Err(crate::kernel::prepared::Issue::Stale)
    );
    assert!(active.native_session().is_none());
    let policy =
        crate::kernel::providers::Policy::session_fixture(&active, "fixture".into()).unwrap();
    assert!(!policy.local_only());
    assert!(active.take_process().is_none());
    active.set_last_secret("stale".to_owned());
    active.set_last_port(Some(1));
    active.set_started_at(None);
    active.mark_runtime_reload_unconfirmed();
    active.set_last_proxy_endpoint(None);
    assert!(active.last_secret().is_empty());
    assert!(active.last_port().is_none());
    assert_eq!(active.last_proxy_endpoint().unwrap().port, mixed);
    assert_eq!(active.run_ref(), Some(first_run));
    let session = active.extension_session().unwrap();
    let stop = session.stop_request();
    let Mode::Managed { audited, .. } = &session.mode else {
        panic!("lost managed state")
    };
    let config = Arc::clone(audited);
    let proxy = crate::kernel::providers::ManagedProxy::capture(&active).unwrap();
    drop(active);
    tokio::runtime::Handle::current().block_on(async {
        let (stream, scheme) = proxy.connect(deadline()).await.unwrap();
        assert_eq!(stream.peer_addr().unwrap().port(), mixed);
        crate::kernel::control::ready::handshake(stream, scheme)
            .await
            .unwrap();
    });
    assert!(config.bytes() == bytes);
    stop
}

// Exercise the cold decoder without borrowing the dead session's policy.
// The application-session fence is covered by the separate cold startup test.
fn check_managed_cold_plan(
    root: &Path,
    key: &[u8; 32],
    exit: &super::ExitReport,
    supervisor: &Supervisor,
) -> std::io::Result<()> {
    use super::retry::{Restart, RetryRequest};
    use crate::core_manager::core::session::ManagedAccess;
    use zephyr_kernel_install::{recovery::Store, VerifiedBuild};
    let before = Store::acquire(root)?.read()?;
    let request = || {
        let writer = Store::acquire(root).unwrap();
        RetryRequest::schedule(&writer, exit).unwrap()
    };
    let denied = request().prepare_cold(
        Store::acquire(root)?,
        root,
        key,
        |binding| {
            drop(Store::acquire(root)?);
            assert_eq!(binding.profile, "test");
            Err(std::io::ErrorKind::PermissionDenied.into())
        },
        &|| true,
    );
    assert!(matches!(denied, Err(super::recovery::Failure::Frozen)));
    let wrong_key = request().prepare_cold(
        Store::acquire(root)?,
        root,
        &[0; 32],
        |_| panic!("unauthenticated policy lookup"),
        &|| true,
    );
    assert!(matches!(wrong_key, Err(super::recovery::Failure::Frozen)));
    let home = root.to_owned();
    let prepared = request()
        .prepare_cold(
            Store::acquire(root)?,
            root,
            key,
            |binding| {
                assert_eq!(binding.profile, "test");
                Ok(ManagedAccess {
                    authorize: Arc::new(|_| Ok(())),
                    resolve: Arc::new(move |saved| {
                        VerifiedBuild::reopen(&home, &saved.build, None)
                    }),
                })
            },
            &|| true,
        )
        .unwrap();
    let Restart::Managed(plan, _) = prepared else {
        panic!("unexpected recovery protocol")
    };
    // Replacing even a byte-identical image during the admission wait
    // invalidates the receipt. The denied attempt cannot consume a retry.
    let image = root.join(".recovery").join(format!(
        "snapshot.v1-{}",
        uuid::Uuid::from_bytes(plan.previous().id).simple()
    ));
    let copy = root.join("replacement");
    fs::copy(&image, &copy)?;
    fs::rename(copy, image)?;
    let slot = std::sync::Mutex::new(crate::core_manager::CoreData::new());
    let mut host = ManagedSlot::capture(&slot, 0, &|| false, &|_| panic!("changed image"))?;
    let mut writer = Store::acquire(root)?;
    assert!(matches!(
        plan.admit(&mut writer, supervisor, &mut host),
        Err(super::recovery::Failure::Stale)
    ));
    assert_eq!(writer.read()?, before);
    Ok(())
}

pub(in crate::kernel) fn crash_extension(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    run: RunRef,
) -> std::io::Result<()> {
    crash_foreground(state, run, true)
}

pub(in crate::kernel) fn crash_foreground(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    run: RunRef,
    extension: bool,
) -> std::io::Result<()> {
    let slot = state.lock().unwrap();
    assert_eq!(
        slot.extension_session().map(|session| session.owner.run),
        extension.then_some(run)
    );
    assert_eq!(slot.run_ref(), Some(run));
    let child = Arc::clone(&slot.process().unwrap().0);
    drop(slot);
    let mut process = super::lock(&child);
    process.child.kill()
}

fn crash_primary(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    exits: &mut tokio::sync::mpsc::UnboundedReceiver<super::PendingExit>,
    owner: ProcessOwner,
) -> std::io::Result<super::ExitReport> {
    assert_eq!(
        state.lock().unwrap().extension_session().unwrap().owner,
        owner
    );
    crash_extension(state, owner.run)?;
    let exit = tokio::runtime::Handle::current().block_on(async {
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            let report = tokio::time::timeout_at(limit, exits.recv())
                .await
                .unwrap()
                .unwrap()
                .report;
            if report.owner == owner {
                break report;
            }
            assert!(report.requested);
        }
    });
    assert!(exit.abrupt_primary());
    Ok(exit)
}

/// The original provider file is gone. Restart the very same authenticated
/// recovery image, then reject its late exit and its stale stop request.
fn check_managed_restart(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    supervisor: &Supervisor,
    exits: &mut tokio::sync::mpsc::UnboundedReceiver<super::PendingExit>,
    root: &Path,
    key: &[u8; 32],
    previous: &managed::AuditedConfig,
    mixed: u16,
) -> std::io::Result<()> {
    use super::retry::{Restart, RetryRequest};
    use zephyr_kernel_install::recovery::Store;
    let (owner, snapshot, stop, policy) = {
        let slot = state.lock().unwrap();
        let session = slot.extension_session().unwrap();
        let target = (
            session.owner,
            session.snapshot,
            session.stop_request(),
            session.sources(),
        );
        drop(slot);
        target
    };
    let exit = crash_primary(state, exits, owner)?;
    if previous.fake_ip_database().is_some() {
        // SIGKILL cannot leave a sealed mapping history. Replaying the same
        // profile against an empty or unverified pool would risk reassignment.
        let writer = Store::acquire(root)?;
        let before = writer.read()?;
        let request = RetryRequest::schedule(&writer, &exit).unwrap();
        let attempt = request.prepare_current(
            writer,
            root,
            key,
            &policy,
            |_| panic!("live policy lost"),
            &|| true,
        );
        assert!(matches!(attempt, Err(super::recovery::Failure::Frozen)));
        let mut writer = Store::acquire(root)?;
        assert_eq!(writer.read()?, before);
        stop.execute(&mut writer, state)?;
        return writer.require_retired();
    }
    check_managed_cold_plan(root, key, &exit, supervisor)?;
    let request = RetryRequest::schedule(&Store::acquire(root)?, &exit).unwrap();
    std::thread::sleep(
        request
            .due()
            .unwrap()
            .saturating_duration_since(std::time::Instant::now()),
    );
    let Restart::Managed(plan, access) = request
        .prepare_current(
            Store::acquire(root)?,
            root,
            key,
            &policy,
            |_| panic!("live policy lost"),
            &|| true,
        )
        .unwrap()
    else {
        panic!("lost managed retry policy");
    };
    let mut host = ManagedSlot::capture(state, owner.run.instance, &|| false, &|_| Ok(()))?;
    assert_eq!(host.snapshot(), Some(plan.previous()));
    let mut writer = Store::acquire(root)?;
    let admission = plan.admit(&mut writer, supervisor, &mut host).unwrap();
    let replacement = admission.launch_managed(&mut host).unwrap();
    assert_eq!(replacement.snapshot.id, snapshot.id);
    let run = replacement.owner.run;
    assert!(run.instance > owner.run.instance);
    let current = Arc::clone(replacement.clash().0);
    assert_rotation(previous, &current);
    host.publish_with(replacement, access)?;
    assert!(RetryRequest::schedule(&writer, &exit).is_err());
    assert!(stop.execute(&mut writer, state).is_err());
    check_managed_publication(state, run, mixed, current.bytes()).execute(&mut writer, state)?;
    writer.require_retired()?;
    assert_eq!(
        writer.read()?.resume(),
        zephyr_kernel::recovery::Resume::Stopped
    );
    Ok(())
}

// Simulate power loss after the durable restore claim. A different session
// must authenticate the stable image, even with an unusable target, then
// consume the prepared check without resolving the build again under lock.
fn resume_managed_claim(
    root: &Path,
    key: &[u8; 32],
    old: zephyr_kernel_install::recovery::SealedSnapshot,
    archived: &managed::AuditedConfig,
    supervisor: &Supervisor,
) -> std::io::Result<()> {
    use super::retry::{Restart, RetryRequest};
    use crate::core_manager::{core::session::ManagedAccess, CoreData};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use zephyr_kernel::recovery::{Change, Journal, Resume, Snapshot, Stage};
    use zephyr_kernel_install::{
        recovery::{SealedSnapshot, Store},
        VerifiedBuild,
    };
    let mut previous = ProcessOwner::primary(1)
        .run
        .durable()
        .map_err(std::io::Error::other)?;
    previous.session[0] ^= 1;
    let base = Snapshot {
        id: [81; 16],
        run: previous,
    };
    let target = Snapshot {
        id: [82; 16],
        run: zephyr_kernel::recovery::Run {
            instance: 3,
            ..previous
        },
    };
    let change = Change {
        operation: 82,
        target,
    };
    let mut store = Store::acquire(root)?;
    let empty = store.update(&store.read()?, Journal::start_after_stop)?;
    let invalid = SealedSnapshot::seal(key, target.id, vec![0])?;
    let pending = store.reserve(&empty, change, Some(base), &[old, invalid])?;
    let applying = store.update(&pending, |j| j.apply(change, Some(base)))?;
    let retired = zephyr_kernel::recovery::Run {
        instance: 4,
        ..previous
    };
    store.update(&applying, |j| j.restore(change, retired, false))?;
    drop(store);

    let (reader, journal) = Store::startup(root)?.unwrap();
    assert_eq!(journal.resume(), Resume::VerifyRestore(retired));
    let request = RetryRequest::interrupted(&reader, journal.clone()).unwrap();
    assert!(request.due().is_none());
    let count = Arc::new(AtomicUsize::new(0));
    let resolves = Arc::clone(&count);
    let home = root.to_owned();
    let Restart::Managed(plan, access) = request
        .prepare_cold(
            reader,
            root,
            key,
            |binding| {
                drop(Store::acquire(root)?);
                assert_eq!(binding.profile, "test");
                Ok(ManagedAccess {
                    authorize: Arc::new(|_| Ok(())),
                    resolve: Arc::new(move |saved| {
                        assert_eq!(resolves.fetch_add(1, Ordering::SeqCst), 0);
                        drop(Store::acquire(&home)?);
                        VerifiedBuild::reopen(&home, &saved.build, None)
                    }),
                })
            },
            &|| true,
        )
        .unwrap()
    else {
        panic!("the stable image determines the recovery protocol")
    };
    let mut writer = Store::acquire(root)?;
    assert_eq!(writer.read()?, journal);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let slot = std::sync::Mutex::new(CoreData::new());
    let mut host = ManagedSlot::capture(&slot, 0, &|| false, access.authorize.as_ref())?;
    let admitted = plan.admit(&mut writer, supervisor, &mut host).unwrap();
    let restored = admitted.launch_managed(&mut host).unwrap();
    assert_eq!(restored.snapshot.id, base.id);
    assert_ne!(restored.snapshot.run.session, retired.session);
    assert_eq!(
        writer.read()?.active().unwrap().stage,
        Stage::Restored(restored.snapshot.run)
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_rotation(archived, restored.clash().0);
    host.publish_with(restored, access.clone())?;
    let stop = slot
        .lock()
        .unwrap()
        .extension_session()
        .unwrap()
        .stop_request();
    stop.execute(&mut writer, &slot)?;
    writer.require_retired()
}

fn managed_restore(
    state: &std::sync::Mutex<crate::core_manager::CoreData>,
    id: [u8; 16],
    instance: u64,
) -> (RunRef, Arc<managed::AuditedConfig>) {
    let slot = state.lock().unwrap();
    let session = slot.extension_session().unwrap();
    assert_eq!(session.snapshot.id, id);
    assert_eq!(session.owner.run.instance, instance);
    let crate::core_manager::core::session::Mode::Managed { audited, .. } = &session.mode else {
        panic!("expected managed fallback");
    };
    let published = (session.owner.run, Arc::clone(audited));
    drop(slot);
    published
}

fn verify_stability(
    store: &mut zephyr_kernel_install::recovery::Store,
    window: &mut super::observe::StabilityWindow,
) -> std::io::Result<()> {
    use zephyr_kernel::recovery::Health;
    let runtime = tokio::runtime::Handle::current();
    assert_eq!(runtime.block_on(window.tick()), Some(Health::Pending));
    super::network::invalidate();
    assert!(!window.evidence_current());
    assert!(window.promote(store).is_err());
    let since = std::time::Instant::now();
    assert_eq!(runtime.block_on(window.wait()), Some(Health::Stable));
    assert!(since.elapsed() >= Duration::from_secs(10));
    window.promote(store)?;
    Ok(())
}

// Use real, distinct sockets for the protected route and the positive
// control. A failed listener must never count as a successful rejection.
pub(in crate::kernel) async fn check_destination(
    mixed: u16,
    receiver: &tokio::net::TcpListener,
    allowed: bool,
) -> std::io::Result<()> {
    let expected = if allowed {
        b"HTTP/1.1 204"
    } else {
        b"HTTP/1.1 502"
    };
    check_http_route(mixed, receiver, expected).await
}

async fn check_http_route(
    mixed: u16,
    receiver: &tokio::net::TcpListener,
    expected: &[u8; 12],
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let destination = receiver.local_addr()?;
    let mut client = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, mixed)).await?;
    let request = format!("GET http://{destination}/verify HTTP/1.1\r\nHost: {destination}\r\nConnection: close\r\n\r\n");
    client.write_all(request.as_bytes()).await?;
    let limit = Instant::now() + Duration::from_secs(5);
    if expected == b"HTTP/1.1 204" {
        let (mut peer, _) = tokio::time::timeout_at(limit, receiver.accept()).await??;
        // Closing with unread request bytes can reset the socket before the
        // proxy receives the response. Drain the bounded GET headers first.
        let mut head = [0; 8192];
        let mut used = 0;
        while !head[..used].ends_with(b"\r\n\r\n") {
            let n = tokio::time::timeout_at(limit, peer.read(&mut head[used..])).await??;
            assert_ne!(n, 0, "missing or oversized request headers");
            used += n;
        }
        assert!(head[..used].starts_with(b"GET /verify "));
        peer.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .await?;
    }
    let mut status = [0; 12];
    let response = tokio::time::timeout_at(limit, client.read_exact(&mut status)).await;
    // An early close can coincide with a forbidden or duplicate dial. Check
    // the receiver even when the status line was missing or incomplete.
    if let Ok(arrival) = timeout(Duration::from_millis(150), receiver.accept()).await {
        arrival?;
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unexpected HTTP receiver connection",
        ));
    }
    response??;
    assert_eq!(&status, expected);
    Ok(())
}

#[tokio::test]
async fn incomplete_http_rejection_cannot_hide_a_forbidden_dial() -> std::io::Result<()> {
    use std::io::ErrorKind;
    use tokio::{
        io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
        net::{TcpListener, TcpStream},
    };

    for (dial, expected) in [
        (false, ErrorKind::UnexpectedEof),
        (true, ErrorKind::InvalidData),
    ] {
        let receiver = TcpListener::bind("127.0.0.1:0").await?;
        let proxy = TcpListener::bind("127.0.0.1:0").await?;
        let check = check_http_route(proxy.local_addr()?.port(), &receiver, b"HTTP/1.1 503");
        let reject = async {
            let mut client = BufReader::new(proxy.accept().await?.0);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert!(client.read_line(&mut head).await? > 0);
            }
            if dial {
                drop(TcpStream::connect(receiver.local_addr()?).await?);
            }
            client.get_mut().write_all(b"HTTP/1.1 ").await
        };
        let (result, sent) = tokio::join!(check, reject);
        sent?;
        assert_eq!(result.unwrap_err().kind(), expected);
    }
    Ok(())
}

fn native_direct(
    root: &Path,
    mixed: u16,
    key: &[u8; 32],
    owner: ProcessOwner,
) -> Result<super::recovery::NativeCandidate, Box<dyn std::error::Error>> {
    use super::recovery::{NativeBinding, NativeCandidate};
    use zephyr_kernel_install::{NativeSource, VerifiedBuild};
    let original = root.join("native.jsonc");
    let text = format!(
        r#"{{ // preserve this comment
        "inbounds":[{{"type":"mixed","listen":"127.0.0.1","listen_port":{mixed}}}],
        "outbounds":[{{"type":"direct","tag":"local"}}],
    }}"#
    );
    fs::write(&original, text)?;
    let (source, _) = NativeSource::select(&original)
        .and_then(|doc| doc.attach(&[]))
        .map_err(|_issue| "native selection")?;
    fs::remove_file(&original)?;
    let checked = source
        .check(VerifiedBuild::open(root, KernelKind::SingBox)?, &|| true)
        .map_err(|_issue| "native check")?;
    let binding = NativeBinding {
        profile: uuid::Uuid::new_v4().to_string(),
        source_revision: checked.native_revision().ok_or("native revision")?,
        intent_revision: owner.operation,
    };
    Ok(NativeCandidate::prepare(
        &source, checked, key, owner, binding,
    )?)
}

struct HandoffFixture {
    root: tempfile::TempDir,
    source: String,
    mixed: u16,
    protected: tokio::net::TcpListener,
    control: tokio::net::TcpListener,
    checked: crate::kernel::providers::Candidate,
    repeat: ManagedFixture,
}

struct ManagedFixture {
    input: Arc<crate::kernel::providers::Input>,
    evidence: zephyr_kernel_install::ProbeEvidence,
}

impl ManagedFixture {
    fn prepare(
        self,
        root: &Path,
        state: &std::sync::Mutex<crate::core_manager::CoreData>,
    ) -> std::io::Result<crate::kernel::providers::Candidate> {
        let policy = crate::kernel::providers::Policy::session_fixture(
            &state.lock().unwrap(),
            root.to_owned(),
        )
        .unwrap();
        assert!(policy.local_only());
        assert!(crate::kernel::providers::ManagedProxy::capture(&state.lock().unwrap()).is_none());
        let build = zephyr_kernel_install::VerifiedBuild::open(root, KernelKind::SingBox)?
            .probe_reusing(&|| true, Some(self.evidence))?;
        tokio::runtime::Handle::current()
            .block_on(crate::kernel::providers::Store::default().check(
                Arc::new(policy),
                self.input,
                build,
                Arc::new(|| true),
            ))
            .map_err(|_issue| std::io::Error::other("next delivery"))
    }
}

async fn handoff_fixture(fake_ip: bool) -> Result<HandoffFixture, Box<dyn std::error::Error>> {
    use crate::kernel::providers;
    let root = tempfile::tempdir()?;
    let kind = KernelKind::SingBox;
    let plan = pinned_plan(kind)?;
    let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let archive = fs::read(Path::new(&releases).join(filename))?;
    let build = StagedBuild::pinned(root.path(), kind, &archive)?.install()?;
    let controller = TcpListener::bind("127.0.0.1:0")?;
    let proxy = TcpListener::bind("127.0.0.1:0")?;
    let port = controller.local_addr()?.port();
    let mixed = proxy.local_addr()?.port();
    let resolver = UdpSocket::bind("127.0.0.1:0").await?;
    let dns = resolver.local_addr()?.port();
    let protected = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let control = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let blocked = protected.local_addr()?.port();
    let file = root.path().join("domains.yaml");
    fs::write(&file, b"payload: [local.invalid]\n")?;
    let policy = Arc::new(providers::Policy::local_fixture(
        root.path().to_owned(),
        "domains.yaml".to_owned(),
    ));
    let mode = if fake_ip { "fake-ip" } else { "redir-host" };
    let source = format!("mixed-port: {mixed}\nexternal-controller: 127.0.0.1:{port}\nsecret: abcdefghijklmnopqrstuvwxyz012345\nmode: rule\nprofile: {{store-fake-ip: {fake_ip}}}\ndns: {{enable: true, enhanced-mode: {mode}, listen: 127.0.0.1:{dns}, nameserver: [127.0.0.1:5353]}}\nproxies: []\nrule-providers:\n  local: {{type: file, behavior: domain, path: ./domains.yaml}}\nrules: ['RULE-SET,local,REJECT','DST-PORT,{blocked},REJECT','MATCH,DIRECT']\n");
    let input = Arc::new(providers::Input {
        source: source.clone().into(),
        controller_port: port,
        launch: providers::Launch::default(),
        secret: "abcdefghijklmnopqrstuvwxyz012345".to_owned(),
        approved_native_revision: None,
        speed: None,
        selections: providers::Selections::default(),
    });
    let pool = providers::Store::default();
    let prepare = |build| {
        pool.check(
            Arc::clone(&policy),
            Arc::clone(&input),
            build,
            Arc::new(|| true),
        )
    };
    let evidence = build.evidence.clone();
    let checked = prepare(build).await.map_err(|_error| "first delivery")?;
    assert_eq!(checked.audited().fake_ip_database().is_some(), fake_ip);
    drop((proxy, controller, resolver));
    Ok(HandoffFixture {
        root,
        source,
        mixed,
        protected,
        control,
        checked,
        repeat: ManagedFixture { input, evidence },
    })
}

fn reject_unavailable_fallback(
    store: &mut zephyr_kernel_install::recovery::Store,
    fallback: &FallbackCheck<'_>,
    archived: &managed::AuditedConfig,
    mixed: u16,
    pid: Option<super::OwnedPid>,
    conflicts: [super::recovery::NativeCandidate; 2],
    protected: &tokio::net::TcpListener,
) -> std::io::Result<()> {
    let observing = store.read()?;
    let trial_snapshot = observing.active().unwrap().change.target;
    let runtime = tokio::runtime::Handle::current();
    // B owns the shared mixed port. A separate process may have claimed
    // A's controller or DNS socket since it was last the stable primary.
    let api = archived.host().unwrap().controller_port;
    let dns = archived
        .loopback_bindings()
        .unwrap()
        .into_iter()
        .find(|(addr, transport)| {
            addr.port() != mixed && *transport == zephyr_kernel::NativeTransport::Udp
        })
        .unwrap()
        .0;
    for (index, candidate) in conflicts.into_iter().enumerate() {
        let early = (index == 0)
            .then(|| TcpListener::bind(("127.0.0.1", api)))
            .transpose()?;
        let store_state = store.read()?;
        let ready = candidate
            .reserve(store, &store_state, Some(trial_snapshot), None)?
            .preflight(store, fallback)?;
        let late = (index == 1)
            .then(|| std::net::UdpSocket::bind(dns))
            .transpose()?;
        assert_eq!(
            ready.begin(store, pid).err().map(|e| e.kind()),
            Some(std::io::ErrorKind::AddrInUse)
        );
        drop((early, late));
        let after = store.read()?;
        assert_eq!(after.active(), observing.active());
        assert_eq!(
            after.resume(),
            zephyr_kernel::recovery::Resume::VerifyTarget
        );
        runtime.block_on(check_destination(mixed, protected, true))?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_managed_handoff_rechecks_snapshot_after_commit_failure() -> TestResult {
    managed_handoff(true).await
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_managed_handoff_restarts_after_unexpected_exit() -> TestResult {
    managed_handoff(false).await
}

async fn managed_handoff(fake_ip: bool) -> TestResult {
    use super::recovery::{managed::ManagedCandidate, Rollback};
    use crate::kernel::providers::recovery::Binding;
    use sha2::{Digest as _, Sha256};
    use zephyr_kernel::recovery::{Health, Journal, Resume};
    use zephyr_kernel_install::recovery::Store;
    let HandoffFixture {
        root,
        source,
        mixed,
        protected,
        control,
        checked: first,
        repeat,
    } = handoff_fixture(fake_ip).await?;
    let file = root.path().join("domains.yaml");
    let bytes = first.audited().bytes().to_vec();
    let key = [4; 32];
    let binding = first.binding(Sha256::digest(source.as_bytes()).into(), None, 1);
    let backup = first.seal(source.as_bytes(), &binding, &key, [81; 16])?;
    let old = ManagedCandidate::prepare(
        source.as_bytes(),
        first,
        &key,
        ProcessOwner::primary(1),
        binding.clone(),
    )?;
    let middle = native_direct(root.path(), mixed, &key, ProcessOwner::primary(3))?;
    let conflicts = [
        native_direct(root.path(), mixed, &key, ProcessOwner::primary(5))?,
        native_direct(root.path(), mixed, &key, ProcessOwner::primary(5))?,
    ];
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let (supervisor, mut exits) = Supervisor::channel();
        use crate::core_manager::{core::session::NativeOwner, CoreData};
        let state = std::sync::Mutex::new(CoreData::new());
        let allowed = |binding: &Binding| {
            assert_eq!(binding.profile, "test");
            Ok(())
        };
        let mut host = ManagedHost {
            slot: ManagedSlot::capture(&state, 0, &|| false, &allowed)?,
            commits: Vec::new(),
        };
        let mut store = Store::acquire(root.path())?;
        let applying = old
            .reserve(&mut store, &Journal::default(), None, None)?
            .preflight(
                &mut store,
                &FallbackCheck {
                    root: root.path(),
                    key: &key,
                    source: None,
                    authorize: &|_| panic!("no fallback"),
                },
                false,
            )?
            .begin(&mut store, None, false)?;
        let live = applying.launch(&mut store, &supervisor, &mut host)?;
        let mut window = super::observe::StabilityWindow::managed(&live).unwrap();
        let base = live.snapshot;
        let first_run = live.owner.run;
        let archived = Arc::clone(live.clash().0);
        let access = crate::core_manager::core::session::ManagedAccess {
            authorize: Arc::new(allowed),
            resolve: Arc::new(|_| panic!("live retry must use its own receipt")),
        };
        host.slot.publish_with(live, access)?;
        let late_stop = check_managed_publication(&state, first_run, mixed, &bytes);
        assert!(NativeOwner::capture(&state, first_run.instance, &|| false, &|_| Ok(())).is_err());
        host.slot = ManagedSlot::capture(&state, first_run.instance, &|| false, &allowed)?;
        assert!(host.slot.stable(&store.read()?)?.is_none());
        let mut displaced = NativeOwner::capture_for(
            &state,
            first_run.instance,
            &|| false,
            &|_| Ok(()),
            Some(base),
        )?;
        let mut wrong = base;
        wrong.run.apply += 1;
        assert!(NativeOwner::capture_for(
            &state,
            first_run.instance,
            &|| false,
            &|_| Ok(()),
            Some(wrong)
        )
        .is_err());
        let runtime = tokio::runtime::Handle::current();
        verify_stability(&mut store, &mut window)?;
        let stable = store.read()?;
        assert_eq!(displaced.stable(&stable)?.unwrap().snapshot, base);
        assert_eq!(host.slot.stable(&stable)?.unwrap().snapshot, base);
        runtime.block_on(check_destination(mixed, &control, true))?;
        runtime.block_on(check_destination(mixed, &protected, false))?;
        let sample = check_managed_foreground(&state, &archived, mixed)?;
        runtime.block_on(check_destination(mixed, &protected, false))?;
        let retiring = state.lock().unwrap().process().unwrap().identity();
        // B has a different protocol, no controller and no managed rules.
        // Its timer remains pending when C supersedes it.
        let fallback = displaced.stable(&stable)?;
        let mut applying_middle = middle
            .reserve(&mut store, &stable, Some(base), None)?
            .preflight(
                &mut store,
                &FallbackCheck {
                    root: root.path(),
                    key: &key,
                    source: fallback.as_deref(),
                    authorize: &|_| panic!("wrong protocol"),
                },
            )?
            .begin(&mut store, retiring)?;
        let middle_standby = applying_middle.take_standby().unwrap();
        let trial = applying_middle.launch(&mut store, &supervisor, &mut displaced)?;
        let mut trial_window = super::observe::StabilityWindow::native(&trial).unwrap();
        let trial_snapshot = trial.snapshot;
        let pid = trial.child.identity();
        displaced.publish_replacing(trial, (), fallback)?;
        let native_wake = check_native_handoff(&state, &sample);
        let trial_stop = state
            .lock()
            .unwrap()
            .native_session()
            .unwrap()
            .stop_request();
        assert_eq!(runtime.block_on(trial_window.tick()), Some(Health::Pending));
        runtime.block_on(check_destination(mixed, &protected, true))?;
        let observing = store.read()?;
        assert_eq!(observing.resume(), Resume::VerifyTarget);
        host.slot = ManagedSlot::capture_for(
            &state,
            trial_snapshot.run.instance,
            &|| false,
            &allowed,
            Some(trial_snapshot),
        )?;
        let old_policy = host.slot.stable(&observing)?;
        assert_eq!(old_policy.as_ref().unwrap().snapshot, base);
        reject_unavailable_fallback(
            &mut store,
            &FallbackCheck {
                root: root.path(),
                key: &key,
                source: old_policy.as_deref(),
                authorize: &|_| panic!("wrong protocol"),
            },
            &archived,
            mixed,
            pid,
            conflicts,
            &protected,
        )?;
        let observing = store.read()?;
        // Capture the current private cache and dependencies after B is live.
        let next = ManagedCandidate::prepare(
            source.as_bytes(),
            repeat.prepare(root.path(), &state)?,
            &key,
            ProcessOwner::primary(5),
            binding,
        )?;
        let mut applying_next = next
            .reserve(&mut store, &observing, Some(trial_snapshot), None)?
            .preflight(
                &mut store,
                &FallbackCheck {
                    root: root.path(),
                    key: &key,
                    source: old_policy.as_deref(),
                    authorize: &|_| panic!("wrong protocol"),
                },
                false,
            )?
            .begin(&mut store, pid, false)?;
        let standby = applying_next.take_standby();
        assert!(standby.is_some());
        let operation = applying_next.change().operation;
        let failed = applying_next.launch(&mut store, &supervisor, &mut host);
        assert_eq!(
            failed.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::PermissionDenied)
        );
        standby.as_ref().unwrap().confirm(None)?;
        fs::remove_file(file)?;
        let journal = store.read()?;
        assert_eq!(journal.resume(), Resume::RollBack);
        let claim = Rollback {
            store: &mut store,
            expected: &journal,
            supervisor: &supervisor,
            owner: ProcessOwner {
                operation,
                ..ProcessOwner::primary(6)
            },
        }
        .claim(&mut host, false)
        .map_err(|failure| std::io::Error::other(format!("claim {failure:?}")))?;
        assert_eq!(host.commits, [1, 5]);
        drop(middle_standby);
        super::retry::Standby::restore(
            standby,
            claim,
            host.slot,
            &|_| panic!("wrong protocol"),
            &|elevated| {
                assert!(!elevated);
                Ok(())
            },
        )
        .map_err(|failure| std::io::Error::other(format!("restore {failure:?}")))?;
        let (restored, restored_config) = managed_restore(&state, base.id, 6);
        check_retired_wake(&state, &native_wake);
        assert_rotation(&archived, &restored_config);
        assert_eq!(store.read()?.resume(), Resume::Normal);
        runtime.block_on(check_destination(mixed, &control, true))?;
        runtime.block_on(check_destination(mixed, &protected, false))?;
        assert!(trial_stop.execute(&mut store, &state).is_err());
        assert!(trial_window.promote(&mut store).is_err());
        assert_eq!(runtime.block_on(trial_window.tick()), None);
        assert!(late_stop.execute(&mut store, &state).is_err());
        assert!(window.promote(&mut store).is_err());
        assert_eq!(runtime.block_on(window.tick()), None);
        assert_eq!(state.lock().unwrap().run_ref(), Some(restored));
        drop(store);
        check_managed_restart(
            &state,
            &supervisor,
            &mut exits,
            root.path(),
            &key,
            &restored_config,
            mixed,
        )?;
        if !fake_ip {
            resume_managed_claim(root.path(), &key, backup, &archived, &supervisor)?;
        }
        assert!(state.lock().unwrap().run_ref().is_none());
        Ok(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_observing_managed_exit_restores_native() -> TestResult {
    use super::{
        observe::StabilityWindow,
        recovery::{managed::ManagedCandidate, NativeBinding, Rollback},
        retry::{RetryRequest, Standby},
    };
    use crate::core_manager::{
        core::session::{ManagedAccess, NativeOwner},
        CoreData,
    };
    use sha2::{Digest as _, Sha256};
    use zephyr_kernel::recovery::{Health, Journal, Stage};
    use zephyr_kernel_install::recovery::Store;
    let HandoffFixture {
        root,
        source,
        mixed,
        protected,
        control,
        checked,
        ..
    } = handoff_fixture(true).await?;
    let key = [6; 32];
    let old = native_direct(root.path(), mixed, &key, ProcessOwner::primary(1))?;
    let owner = ProcessOwner::primary(3);
    let binding = checked.binding(
        Sha256::digest(source.as_bytes()).into(),
        None,
        owner.operation,
    );
    let target = ManagedCandidate::prepare(source.as_bytes(), checked, &key, owner, binding)?;
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let runtime = tokio::runtime::Handle::current();
        let (supervisor, mut exits) = Supervisor::channel();
        let state = std::sync::Mutex::new(CoreData::new());
        let mut store = Store::acquire(root.path())?;
        let mut native = NativeOwner::capture(&state, 0, &|| false, &|_| Ok(()))?;
        let applying = old
            .reserve(&mut store, &Journal::default(), None, None)?
            .preflight(
                &mut store,
                &FallbackCheck {
                    root: root.path(),
                    key: &key,
                    source: None,
                    authorize: &|_| panic!("no fallback"),
                },
            )?
            .begin(&mut store, None)?;
        let first = applying.launch(&mut store, &supervisor, &mut native)?;
        let base = first.snapshot;
        let saved = first.binding.clone();
        let pid = first.child.identity();
        let mut stable = StabilityWindow::native(&first).unwrap();
        native.publish(first)?;
        verify_stability(&mut store, &mut stable)?;
        runtime.block_on(check_destination(mixed, &protected, true))?;

        let mut host = ManagedSlot::capture_for(
            &state,
            base.run.instance,
            &|| false,
            &|_| Ok(()),
            Some(base),
        )?;
        let journal = store.read()?;
        let fallback = host.stable(&journal)?;
        let authorize = |binding: &NativeBinding| {
            assert!(*binding == saved);
            Ok(())
        };
        let mut applying = target
            .reserve(&mut store, &journal, Some(base), None)?
            .preflight(
                &mut store,
                &FallbackCheck {
                    root: root.path(),
                    key: &key,
                    source: fallback.as_deref(),
                    authorize: &authorize,
                },
                false,
            )?
            .begin(&mut store, pid, false)?;
        let standby = applying.take_standby();
        let live = applying.launch(&mut store, &supervisor, &mut host)?;
        let trial = live.snapshot;
        let mut window = StabilityWindow::managed(&live).unwrap();
        host.publish_replacing(
            live,
            ManagedAccess {
                authorize: Arc::new(|_| panic!("wrong protocol")),
                resolve: Arc::new(|_| panic!("wrong protocol")),
            },
            fallback,
        )?;
        runtime.block_on(check_destination(mixed, &control, true))?;
        runtime.block_on(check_destination(mixed, &protected, false))?;
        let exit = crash_primary(&state, &mut exits, owner)?;
        assert!(RetryRequest::schedule(&store, &exit).is_err());
        assert_eq!(runtime.block_on(window.tick()), Some(Health::Restore));

        let expected = store.read()?;
        let mut observing = NativeOwner::capture_for(
            &state,
            owner.run.instance,
            &|| false,
            &authorize,
            Some(trial),
        )?;
        let claim = Rollback {
            store: &mut store,
            expected: &expected,
            owner: ProcessOwner {
                operation: owner.operation,
                ..ProcessOwner::primary(5)
            },
            supervisor: &supervisor,
        }
        .claim(&mut observing, false)
        .unwrap();
        Standby::restore(standby, claim, observing, &authorize, &|_| {
            panic!("wrong protocol")
        })
        .unwrap();
        let (restored, stop) = {
            let slot = state.lock().unwrap();
            let session = slot.native_session().unwrap();
            assert_eq!(session.snapshot.id, base.id);
            assert_eq!(session.owner.run.instance, 5);
            assert!(session.sources().fallback.is_none());
            let current = (session.snapshot.run, session.stop_request());
            drop(slot);
            current
        };
        assert_eq!(
            store.read()?.active().unwrap().stage,
            Stage::Restored(restored)
        );
        assert!(RetryRequest::schedule(&store, &exit).is_err());
        assert!(window.promote(&mut store).is_err());
        runtime.block_on(check_destination(mixed, &protected, true))?;
        stop.execute(&mut store, &state)?;
        store.require_retired()
    })
    .await??;
    Ok(())
}

// Prime two installation-wide debits while there is no foreground process.
// The first cold launch will consume the third, forcing the next real exit
// through the single stable fallback without a test-only budget override.
fn seed_cold_limit(
    root: &Path,
    key: &[u8; 32],
    source: &str,
    checked: &crate::kernel::providers::Candidate,
) -> std::io::Result<()> {
    use sha2::{Digest as _, Sha256};
    use zephyr_kernel::recovery::{Change, Journal, Observation, Run, Snapshot};
    use zephyr_kernel_install::recovery::{RetryRole, Store};
    let mut store = Store::acquire(root)?;
    let mut session = ProcessOwner::primary(1)
        .run
        .durable()
        .map_err(std::io::Error::other)?
        .session;
    session[0] ^= 1;
    let run = |instance| Run {
        session,
        instance,
        apply: 0,
    };
    let old = Snapshot {
        id: [92; 16],
        run: run(5),
    };
    let change = Change {
        operation: 7,
        target: Snapshot {
            id: [93; 16],
            run: run(7),
        },
    };
    let seal = |snapshot: Snapshot| {
        let binding = checked.binding(
            Sha256::digest(source.as_bytes()).into(),
            None,
            snapshot.run.instance,
        );
        checked.seal(source.as_bytes(), &binding, key, snapshot.id)
    };
    let images = [seal(old)?, seal(change.target)?];
    for instance in [1, 3] {
        let ticket = store
            .retry(KernelKind::SingBox, RetryRole::Primary, run(instance))?
            .unwrap();
        std::thread::sleep(
            ticket
                .due()
                .saturating_duration_since(std::time::Instant::now()),
        );
        store.charge(ticket)?;
    }
    let pending = store.reserve(&Journal::default(), change, Some(old), &images)?;
    let applying = store.update(&pending, |j| j.apply(change, Some(old)))?;
    let observing = store.update(&applying, |j| j.verified(change))?;
    let now = std::time::Instant::now();
    let mut samples = Observation::new(change, now);
    samples
        .sample(change, now + Duration::from_secs(10), true)
        .map_err(std::io::Error::other)?;
    store.update(&observing, |j| j.promote(&samples))?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
async fn official_cold_retry_reauthorizes_previous_snapshot_at_limit() -> TestResult {
    use super::retry::{Restart, RetryRequest};
    use crate::core_manager::{core::session::ManagedAccess, CoreData};
    use zephyr_kernel::recovery::Stage;
    use zephyr_kernel_install::{recovery::Store, VerifiedBuild};
    let HandoffFixture {
        root: dir,
        source,
        mixed,
        protected,
        control,
        checked,
        ..
    } = handoff_fixture(false).await?;
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let key = [27; 32];
        let root = dir.path();
        seed_cold_limit(root, &key, &source, &checked)?;
        drop(checked);
        let (supervisor, mut exits) = Supervisor::channel();
        let slot = std::sync::Mutex::new(CoreData::new());
        let authorize = |revision| {
            let path = root.to_owned();
            ManagedAccess {
                authorize: Arc::new(move |saved| {
                    assert_eq!(saved.intent_revision, revision);
                    Ok(())
                }),
                resolve: Arc::new(move |saved| {
                    assert_eq!(saved.intent_revision, revision);
                    drop(Store::acquire(&path)?);
                    VerifiedBuild::reopen(&path, &saved.build, None)
                }),
            }
        };
        let (store, stable) = Store::startup(root)?.unwrap();
        let request = RetryRequest::startup(&store, stable, &key).unwrap();
        let fallback = request.cold_fallback();
        drop(store);
        std::thread::sleep(
            request
                .due()
                .unwrap()
                .saturating_duration_since(std::time::Instant::now()),
        );
        let Restart::Managed(plan, access) = request
            .prepare_cold(
                Store::acquire(root)?,
                root,
                &key,
                |saved| {
                    assert_eq!(saved.intent_revision, 7);
                    Ok(authorize(7))
                },
                &|| true,
            )
            .unwrap()
        else {
            panic!("expected managed restart")
        };
        let mut writer = Store::acquire(root)?;
        let mut host = ManagedSlot::capture(&slot, 0, &|| false, access.authorize.as_ref())?;
        let live = plan
            .admit(&mut writer, &supervisor, &mut host)
            .unwrap()
            .launch_managed(&mut host)
            .unwrap();
        let owner = live.owner;
        assert_eq!(live.snapshot.id, [93; 16]);
        let current = Arc::clone(live.clash().0);
        host.publish_retry(live, access.clone(), fallback)?;
        let sources = slot.lock().unwrap().extension_session().unwrap().sources();
        let exit = crash_primary(&slot, &mut exits, owner)?;
        let scheduled = RetryRequest::schedule(&writer, &exit).unwrap();
        assert!(scheduled.due().is_none());
        let denied = scheduled.prepare_current(
            writer,
            root,
            &key,
            &sources,
            |saved| {
                assert_eq!(saved.intent_revision, 5);
                Err(std::io::ErrorKind::PermissionDenied.into())
            },
            &|| true,
        );
        assert!(matches!(denied, Err(super::recovery::Failure::Frozen)));

        let reader = Store::acquire(root)?;
        assert_eq!(reader.read()?.active().unwrap().stage, Stage::Stable);
        let request = RetryRequest::schedule(&reader, &exit).unwrap();
        let Restart::Managed(plan, prior) = request
            .prepare_current(
                reader,
                root,
                &key,
                &sources,
                |saved| {
                    assert_eq!(saved.intent_revision, 5);
                    Ok(authorize(5))
                },
                &|| true,
            )
            .unwrap()
        else {
            panic!("expected managed fallback")
        };
        let mut writer = Store::acquire(root)?;
        let mut host = ManagedSlot::capture(
            &slot,
            owner.run.instance,
            &|| false,
            prior.authorize.as_ref(),
        )?;
        let restored = plan
            .admit(&mut writer, &supervisor, &mut host)
            .unwrap()
            .launch_managed(&mut host)
            .unwrap();
        assert_eq!(restored.snapshot.id, [92; 16]);
        assert_eq!(restored.binding.intent_revision, 5);
        assert_rotation(&current, restored.clash().0);
        let run = restored.snapshot.run;
        host.publish_retry(restored, prior.clone(), None)?;
        assert_eq!(writer.read()?.active().unwrap().stage, Stage::Restored(run));
        assert!(RetryRequest::schedule(&writer, &exit).is_err());
        let runtime = tokio::runtime::Handle::current();
        runtime.block_on(check_destination(mixed, &control, true))?;
        runtime.block_on(check_destination(mixed, &protected, false))?;
        let stop = slot
            .lock()
            .unwrap()
            .extension_session()
            .unwrap()
            .stop_request();
        stop.execute(&mut writer, &slot)?;
        writer.require_retired()
    })
    .await??;
    Ok(())
}

type StreamPair = (tokio::net::TcpStream, tokio::net::TcpStream);

pub(in crate::kernel) async fn preserved_stream(mixed: u16) -> std::io::Result<StreamPair> {
    open_stream(mixed, || {}).await
}

pub(in crate::kernel) async fn open_stream(
    mixed: u16,
    sent: impl FnOnce(),
) -> std::io::Result<StreamPair> {
    use std::io::{Error, ErrorKind};
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    let receiver = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let target = receiver.local_addr()?;
    let mut phase = "connect to primary";
    timeout(Duration::from_secs(5), async {
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", mixed)).await?;
        phase = "write CONNECT";
        client
            .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
            .await?;
        sent();
        phase = "read CONNECT reply";
        let mut response = BufReader::new(client);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            if headers.len() > 4096 || response.read_line(&mut headers).await? == 0 {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
        }
        if !headers.starts_with("HTTP/1.1 200 ") {
            return Err(Error::new(ErrorKind::InvalidData, "CONNECT rejected"));
        }
        // A CONNECT 200 may precede the outbound dial. Supply the payload
        // immediately and distinguish an abandoned dial from a stalled one.
        phase = "write initial marker";
        response.get_mut().write_all(b"before").await?;
        phase = "accept after CONNECT 200";
        let (mut peer, _) = tokio::select! {
            biased;
            reply = response.fill_buf() => {
                return if reply?.is_empty() {
                    Err(Error::new(ErrorKind::UnexpectedEof, "tunnel closed before receiver accepted"))
                } else {
                    Err(Error::new(ErrorKind::InvalidData, "unexpected data before receiver accepted"))
                };
            }
            accepted = receiver.accept() => accepted?,
        };
        phase = "receive initial marker";
        let mut marker = [0; 6];
        peer.read_exact(&mut marker).await?;
        assert_eq!(&marker, b"before");
        Ok((response.into_inner(), peer))
    })
    .await
    .map_err(|_elapsed| Error::new(ErrorKind::TimedOut, phase))?
}

pub(in crate::kernel) async fn prove_stream(
    (mut client, mut peer): StreamPair,
) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    timeout(Duration::from_secs(5), async {
        client.write_all(b"after").await?;
        let mut marker = [0; 5];
        peer.read_exact(&mut marker).await?;
        assert_eq!(&marker, b"after");
        peer.write_all(b"ack").await?;
        client.read_exact(&mut marker[..3]).await?;
        assert_eq!(&marker[..3], b"ack");
        Ok(())
    })
    .await
    .map_err(|_elapsed| std::io::Error::new(std::io::ErrorKind::TimedOut, "stream round trip"))?
}

fn published_info(core: &crate::core_manager::CoreData) -> serde_json::Value {
    use crate::kernel::commands::SessionHint;

    let info =
        crate::kernel::commands::KernelInfo::snapshot(core, zephyr_kernel::KernelSelection::MIHOMO);
    let value = serde_json::to_value(info).unwrap();
    let live =
        crate::kernel::commands::Session::snapshot(core, zephyr_kernel::KernelSelection::MIHOMO);
    let session = serde_json::to_value(live).unwrap();
    assert_eq!(session["info"], value);
    let limit = deadline();
    let hint = loop {
        if let Some(hint) = SessionHint::sample(core) {
            break serde_json::to_value(hint).unwrap();
        }
        assert!(Instant::now() < limit);
        std::thread::yield_now();
    };
    let expected = if value["run"].is_null() {
        serde_json::json!({"state": "unconfirmed"})
    } else {
        serde_json::json!({"state": "active", "run": value["run"]})
    };
    assert_eq!(hint, expected);
    if value["evidence"]["level"] == "applied" {
        assert_eq!(session["dnsOverlay"], core.dns_overlay_applied());
    } else {
        assert!(session["dnsOverlay"].is_null());
    }
    let controller = &session["controller"];
    match value["evidence"]["level"].as_str() {
        Some("managed_ready") => {
            let crate::core_manager::core::session::Mode::Managed {
                audited, binding, ..
            } = &core.extension_session().unwrap().mode
            else {
                panic!("missing managed delivery")
            };
            let host = audited.host().unwrap();
            assert_eq!(session["activeConfig"], binding.profile);
            assert_eq!(controller["port"], host.controller_port);
            assert!(controller["secret"].as_str() == Some(host.secret));
            assert!(host.secret != "abcdefghijklmnopqrstuvwxyz012345");
            assert_eq!(session["facts"]["endpoint"]["source"], "observed");
        }
        Some("applied") => {
            assert_eq!(session["activeConfig"].as_str(), core.last_config_path());
            assert_eq!(controller["port"].as_u64(), core.last_port().map(u64::from));
            assert!(controller["secret"].as_str() == Some(core.last_secret()));
        }
        _ => {
            assert!(session["activeConfig"].is_null());
            assert!(controller.is_null());
            assert_eq!(session["facts"]["endpoint"]["source"], "unknown");
        }
    }
    let serialized = value.to_string();
    for private in [
        "fixture",
        "abcdefghijklmnopqrstuvwxyz012345",
        "native.jsonc",
        "domains.yaml",
    ] {
        assert!(!serialized.contains(private));
    }
    value
}

fn assert_native_evidence(raw_info: &serde_json::Value) {
    assert_eq!(raw_info["kind"], KernelKind::SingBox.id());
    assert_eq!(raw_info["displayName"], KernelKind::SingBox.id());
    assert_eq!(raw_info["native"], true);
    assert_eq!(raw_info["evidence"]["level"], "local_handshakes");
    assert!(raw_info["caps"].is_null());
    assert!(raw_info
        .get("version")
        .is_some_and(serde_json::Value::is_string));
}

/// A, B and C reuse a single mixed listener. Only A has reached stability.
/// C's crash must not promote B, even when B's observation fires late.
#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with both pinned builds"]
async fn official_bundled_native_managed_chain_restores_only_stable() -> TestResult {
    bundled_chain(None).await?;
    for event in [
        WindowEvent::Unchanged,
        WindowEvent::Routes(1),
        WindowEvent::Routes(3),
        WindowEvent::Wake,
    ] {
        bundled_chain(Some(event)).await?;
    }
    Ok(())
}

enum WindowEvent {
    Unchanged,
    Routes(u8),
    Wake,
}

impl WindowEvent {
    fn fail_and_recheck(
        self,
        window: &mut super::observe::StabilityWindow,
        standby: &mut super::retry::Standby,
        journal: &zephyr_kernel::recovery::Journal,
        retiring: Option<super::OwnedPid>,
        still_serving: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        use super::network;
        match self {
            Self::Unchanged => assert!(window.evidence_current()),
            Self::Routes(count) => {
                for _ in 0..count {
                    network::invalidate();
                }
                assert!(!window.evidence_current());
            }
            Self::Wake => {
                network::power(true);
                assert!(!window.evidence_current());
                network::power(false);
                assert!(!window.evidence_current());
            }
        }
        if !window.evidence_current() {
            assert!(standby.confirm(retiring).is_err());
            window.restart_observation();
        }
        window.fail_local_probes();
        assert!(standby.needs_rollback_check(None).is_err());
        assert!(standby
            .needs_rollback_check(journal.active().unwrap().fallback)
            .unwrap());
        let plan = standby.project_bundled(None)?;
        let active = || window.evidence_current();
        // A conflict or cancellation must leave the live target serving.
        assert!(plan.revalidate_rollback(None, &active).is_err());
        let stop = std::cell::Cell::new(false);
        assert!(plan
            .revalidate_rollback(retiring, &|| !stop.replace(true))
            .is_err());
        assert!(stop.get());
        still_serving()?;
        plan.revalidate_rollback(retiring, &active)
    }
}

fn restore_failed_window(
    rollback: super::recovery::Rollback<'_, '_>,
    mut retiring: crate::core_manager::core::session::NativeOwner<'_>,
    standby: super::retry::Standby,
    stable: zephyr_kernel::recovery::Snapshot,
) -> std::io::Result<()> {
    use super::{recovery::Rollback, retry::Standby};
    let claim = Rollback {
        store: &mut *rollback.store,
        ..rollback
    }
    .claim(&mut retiring, false)
    .unwrap();
    // The network can change even after observation revalidated the old
    // listener and the writer committed the restore claim.
    super::network::invalidate();
    let published = Standby::restore(
        Some(standby),
        claim,
        retiring,
        &|_| panic!("native target cannot be the fallback"),
        &|elevated| {
            assert!(!elevated);
            Ok(())
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(published.id, stable.id);
    assert_eq!(published.run, rollback.owner.run.durable().unwrap());
    let store = rollback.store;
    let released = store.update(&store.read()?, |j| j.release_restored(published))?;
    assert!(released.active().is_none());
    assert_eq!(released.resume(), zephyr_kernel::recovery::Resume::Normal);
    Ok(())
}

async fn bundled_chain(fail_native: Option<WindowEvent>) -> TestResult {
    use super::{
        bundled::tests::{exercise_local_rule, prior, start},
        observe::StabilityWindow,
        recovery::{managed::ManagedCandidate, Rollback},
        retry::{RetryRequest, Standby},
    };
    use crate::core_manager::core::session::{ManagedAccess, NativeOwner};
    use sha2::{Digest as _, Sha256};
    use zephyr_kernel::{
        control::ProxyEndpoint,
        recovery::{Health, Journal},
    };
    use zephyr_kernel_install::recovery::Store;
    let HandoffFixture {
        root,
        source,
        mixed,
        protected,
        control,
        checked,
        ..
    } = handoff_fixture(true).await?;
    let home = tempfile::tempdir()?;
    let (supervisor, mut exits) = Supervisor::channel();
    let (core, observation) = start(home.path(), &supervisor, mixed).await?;
    let proxy = ProxyEndpoint::http(mixed);
    let key = [8; 32];
    let origin = core.instance_revision();
    let middle = ProcessOwner::primary(origin + 2);
    let last = ProcessOwner::primary(origin + 4);
    let tunnel = preserved_stream(mixed).await?;
    let raw = native_direct(root.path(), mixed, &key, middle)?;
    let binding = checked.binding(
        Sha256::digest(source.as_bytes()).into(),
        None,
        last.operation,
    );
    let target = ManagedCandidate::prepare(source.as_bytes(), checked, &key, last, binding)?;
    let (fallback, sealed) = prior(&observation, root.path(), &key)?;
    let stable = fallback.snapshot;
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let runtime = tokio::runtime::Handle::current();
        let pid = core.process().and_then(ManagedChild::identity);
        let state = std::sync::Mutex::new(core);
        let mut store = Store::acquire(root.path())?;
        let mut first = NativeOwner::capture_bundled(
            &state,
            observation.verified(),
            stable,
            &|| false,
            &|_| Ok(()),
        )?;
        let ready = raw
            .reserve(&mut store, &Journal::default(), Some(stable), Some(sealed))?
            .preflight(
                &mut store,
                &FallbackCheck {
                    root: root.path(),
                    key: &key,
                    source: Some(&fallback),
                    authorize: &|_| panic!("unexpected native fallback"),
                },
            )?;
        assert!(runtime.block_on(observation.reconfirm(deadline())));
        runtime.block_on(exercise_local_rule(proxy))?;
        runtime.block_on(prove_stream(tunnel))?;
        let mut applying = ready.begin(&mut store, pid)?;
        let mut first_standby = applying.take_standby().unwrap();
        let live = applying.launch(&mut store, &supervisor, &mut first)?;
        let second = live.snapshot;
        let next_pid = live.child.identity();
        let mut early = StabilityWindow::native(&live).unwrap();
        first.publish_replacing(live, (), Some(fallback))?;
        runtime.block_on(check_destination(mixed, &protected, true))?;
        let raw_info = published_info(&state.lock().unwrap());
        assert_native_evidence(&raw_info);
        let journal = store.read()?;
        if let Some(event) = fail_native {
            drop(store);
            event.fail_and_recheck(&mut early, &mut first_standby, &journal, next_pid, || {
                assert_eq!(state.lock().unwrap().run_ref(), Some(middle.run));
                runtime.block_on(check_destination(mixed, &protected, true))
            })?;
            let mut writer = Store::acquire(root.path())?;
            assert_eq!(writer.read()?, journal);
            assert!(early.evidence_current());
            first_standby.project_bundled(None)?.admit(next_pid)?;
            let retiring = NativeOwner::capture_for(
                &state,
                middle.run.instance,
                &|| false,
                &|_| Ok(()),
                Some(second),
            )?;
            let owner = ProcessOwner::rollback(early.change()).unwrap();
            restore_failed_window(
                Rollback {
                    store: &mut writer,
                    expected: &journal,
                    owner,
                    supervisor: &supervisor,
                },
                retiring,
                first_standby,
                stable,
            )?;
            let mut current = state.into_inner().unwrap();
            assert_eq!(current.run_ref(), Some(owner.run));
            runtime.block_on(exercise_local_rule(proxy))?;
            current.take_process().unwrap().terminate()?;
            return writer.require_retired();
        }
        let mut host = ManagedSlot::capture_for(
            &state,
            middle.run.instance,
            &|| false,
            &|_| Ok(()),
            Some(second),
        )?;
        let inherited = host.stable(&journal)?;
        assert_eq!(inherited.as_ref().unwrap().snapshot, stable);
        let mut change = target
            .reserve(&mut store, &journal, Some(second), None)?
            .preflight(
                &mut store,
                &FallbackCheck {
                    root: root.path(),
                    key: &key,
                    source: inherited.as_deref(),
                    authorize: &|_| panic!("B was never stable"),
                },
                false,
            )?
            .begin(&mut store, next_pid, false)?;
        let standby = change.take_standby();
        let candidate = change.launch(&mut store, &supervisor, &mut host)?;
        let trial = candidate.snapshot;
        let mut window = StabilityWindow::managed(&candidate).unwrap();
        host.publish_replacing(
            candidate,
            ManagedAccess {
                authorize: Arc::new(|_| panic!("unconfirmed target")),
                resolve: Arc::new(|_| panic!("unconfirmed target")),
            },
            inherited,
        )?;
        let managed_info = published_info(&state.lock().unwrap());
        assert_eq!(managed_info.get("version"), raw_info.get("version"));
        assert_eq!(managed_info["caps"]["control"], "ClashSingBox");
        assert_eq!(managed_info["native"], false);
        assert_eq!(managed_info["evidence"]["level"], "managed_ready");
        drop(first_standby);
        assert!(early.promote(&mut store).is_err());
        runtime.block_on(check_destination(mixed, &control, true))?;
        runtime.block_on(check_destination(mixed, &protected, false))?;
        let exit = crash_primary(&state, &mut exits, last)?;
        assert!(RetryRequest::schedule(&store, &exit).is_err());
        assert_eq!(runtime.block_on(window.tick()), Some(Health::Restore));
        let exited = published_info(&state.lock().unwrap());
        assert_eq!(exited["evidence"]["level"], "unconfirmed");
        assert!(exited["caps"].is_null() && exited["run"].is_null());
        let expected = store.read()?;
        let mut restoring = ManagedSlot::capture_for(
            &state,
            last.run.instance,
            &|| false,
            &|_| Ok(()),
            Some(trial),
        )?;
        let owner = ProcessOwner {
            operation: last.operation,
            ..ProcessOwner::primary(origin + 6)
        };
        let claim = Rollback {
            store: &mut store,
            expected: &expected,
            owner,
            supervisor: &supervisor,
        }
        .claim(&mut restoring, false)
        .unwrap();
        // The original file existed at both admissions but vanished while
        // the trial was running. Restore the pinned bytes before any flow.
        let local = home.path().join("local.yaml");
        let original = std::fs::read(&local)?;
        std::fs::remove_file(&local)?;
        let published = Standby::restore(
            standby,
            claim,
            restoring,
            &|_| panic!("B was never stable"),
            &|elevated| {
                assert!(!elevated);
                Ok(())
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(std::fs::read(&local)?, original);
        assert_eq!(published.id, stable.id);
        let released = store.update(&store.read()?, |j| j.release_restored(published))?;
        assert!(released.active().is_none());
        assert!(window.promote(&mut store).is_err());
        assert!(RetryRequest::schedule(&store, &exit).is_err());
        let mut current = state.into_inner().unwrap();
        assert_eq!(current.run_ref(), Some(owner.run));
        assert!(current.extension_session().is_none());
        assert_eq!(published_info(&current)["caps"]["control"], "ClashMihomo");
        runtime.block_on(exercise_local_rule(proxy))?;
        current.take_process().unwrap().terminate()?;
        store.require_retired()
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with both pinned builds"]
async fn official_bundled_selection_survives_managed_handoff() -> TestResult {
    bundled_handoff(zephyr_kernel::control::Mode::Rule).await
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with both pinned builds"]
async fn official_bundled_selection_with_runtime_mode_change() -> TestResult {
    bundled_handoff(zephyr_kernel::control::Mode::Global).await
}

async fn bundled_handoff(mode: zephyr_kernel::control::Mode) -> TestResult {
    use super::{
        bundled::tests::{prior, select, start_profile, write},
        recovery::managed::ManagedCandidate,
    };
    use crate::{
        core_manager::core::session::ManagedAccess,
        kernel::providers::{self, recovery::Saved},
    };
    use sha2::{Digest as _, Sha256};
    use zephyr_kernel::{control::Mode, recovery::Journal};
    use zephyr_kernel_install::{recovery::Store, VerifiedBuild};
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let (supervisor, _events) = Supervisor::channel();
    let protected = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let control = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let (core, previous) = start_profile(
        home.path(),
        &supervisor,
        0,
        Some(protected.local_addr()?.port()),
    )
    .await?;
    let mixed = core.last_proxy_endpoint().unwrap().port;
    let verified = previous.verified();
    select(verified, "DIRECT", deadline()).await?;
    let tunnel = preserved_stream(mixed).await?;
    if mode == Mode::Global {
        // Establish the unreachable proxy before PATCH. A mistaken Rule
        // delivery would reach the control receiver via Route's DIRECT.
        use zephyr_kernel::ClashRequest;
        write(
            verified,
            &ClashRequest::select("GLOBAL", "Other"),
            deadline(),
        )
        .await?;
        write(verified, &ClashRequest::patch_mode("global"), deadline()).await?;
        assert!(verified.observe(Mode::Rule, deadline()).await.is_none());
    }
    let observation = verified.observe(mode, deadline()).await.ok_or("readback")?;
    let choices = observation.selections(false).ok_or("selection proof")?;
    let revision = choices.revision();
    assert_ne!(previous.selections(false).unwrap().revision(), revision);
    let kind = KernelKind::SingBox;
    let plan = pinned_plan(kind)?;
    let filename = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let archive = fs::read(Path::new(&releases).join(filename))?;
    let build = StagedBuild::pinned(root.path(), kind, &archive)?.install()?;
    let text = &core.applied().unwrap().text;
    let original = text.profile.as_ref().unwrap().original.as_bytes();
    assert_eq!(
        zephyr_kernel::mihomo::profile_mode(text.effective()),
        Some(Mode::Rule)
    );
    assert_eq!(
        zephyr_kernel::mihomo::profile_mode(&choices.target_source()),
        Some(mode)
    );
    let checked = providers::Store::default()
        .check(
            Arc::new(providers::Policy::local_fixture(
                home.path().to_owned(),
                "local.yaml".to_owned(),
            )),
            Arc::new(providers::Input {
                source: choices.target_source(),
                controller_port: core.last_port().unwrap(),
                secret: core.last_secret().to_owned(),
                launch: providers::Launch::default(),
                approved_native_revision: None,
                speed: None,
                selections: providers::Selections::Bundled(Arc::new(choices)),
            }),
            build,
            Arc::new(|| true),
        )
        .await
        .map_err(|issue| std::io::Error::other(format!("audit {issue:?}")))?;
    let next = ProcessOwner::primary(core.instance_revision() + 2);
    let key = [28; 32];
    let binding = checked.binding(
        Sha256::digest(original).into(),
        Some(revision),
        next.operation,
    );
    let mut wrong = binding.clone();
    wrong.selection_revision = None;
    assert!(checked.seal(original, &wrong, &key, [4; 16]).is_err());
    let target = ManagedCandidate::prepare(original, checked, &key, next, binding.clone())?;
    let (fallback, sealed) = prior(&observation, root.path(), &key)?;
    select(verified, "Other", deadline()).await?;
    assert!(!observation.reconfirm(deadline()).await);
    select(verified, "DIRECT", deadline()).await?;
    prove_stream(tunnel).await?;
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let runtime = tokio::runtime::Handle::current();
        let retiring = core.process().and_then(ManagedChild::identity);
        let state = std::sync::Mutex::new(core);
        let mut host = ManagedSlot::capture_bundled(
            &state,
            observation.verified(),
            fallback.snapshot,
            &|| false,
            &|_| Ok(()),
        )?;
        let mut store = Store::acquire(root.path())?;
        let ready = target
            .reserve(
                &mut store,
                &Journal::default(),
                Some(fallback.snapshot),
                Some(sealed),
            )?
            .preflight(
                &mut store,
                &FallbackCheck {
                    root: root.path(),
                    key: &key,
                    source: Some(&fallback),
                    authorize: &|_| panic!("unexpected native fallback"),
                },
                false,
            )?;
        assert!(runtime.block_on(observation.reconfirm(deadline())));
        let live =
            ready
                .begin(&mut store, retiring, false)?
                .launch(&mut store, &supervisor, &mut host)?;
        assert_eq!(live.facts.mode, Fact::Kernel(mode));
        let saved = Saved::open(&store, &key, live.snapshot.id)?;
        let prior_identity = Arc::clone(live.clash().1);
        host.publish_replacing(
            live,
            ManagedAccess {
                authorize: Arc::new(|_| Ok(())),
                resolve: Arc::new(|_| panic!("unexpected resolution")),
            },
            Some(fallback),
        )?;
        let current =
            super::foreground::Capture::read(&state.lock().unwrap(), super::network::revision())
                .unwrap();
        assert!(current
            .delivered(deadline())
            .unwrap()
            .iter()
            .any(|choice| choice.pair().group == "Route" && choice.pair().member == "DIRECT"));
        runtime.block_on(check_destination(mixed, &control, mode == Mode::Rule))?;
        runtime.block_on(check_destination(mixed, &protected, false))?;
        let stop = state
            .lock()
            .unwrap()
            .extension_session()
            .unwrap()
            .stop_request();
        stop.execute(&mut store, &state)?;
        store.require_retired()?;
        let delivery = saved.replay(VerifiedBuild::open(root.path(), kind)?, &binding, &|| true)?;
        let crate::kernel::providers::recovery::Delivery::Clash(replay) = delivery else {
            panic!("wrong replay protocol")
        };
        assert!(replay.effective == prior_identity);
        Ok(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the official unpacked baseline"]
async fn official_bundled_pool_restart_never_reassigns_a_denied_address() -> TestResult {
    use std::process::Stdio;
    use zephyr_kernel::{Kernel, Platform};
    use zephyr_kernel_install::recovery::BundledLaunch;

    let dir = tempfile::tempdir()?;
    let root = dir.path().join("kernels");
    let home = dir.path().join("core");
    fs::create_dir(&home)?;
    let descriptor = Kernel::default().descriptor();
    let exe = home.join(descriptor.primary_binary_name(Platform::current()));
    let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    fs::copy(Path::new(&releases).join(descriptor.kind.id()), &exe)?;
    let launch = BundledLaunch::verify(&home, &exe, &[], &|| true)?;
    let receiver = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let outbound = receiver.local_addr()?.port();
    let controller = TcpListener::bind("127.0.0.1:0")?;
    let proxy = TcpListener::bind("127.0.0.1:0")?;
    let dns = UdpSocket::bind("127.0.0.1:0").await?;
    let port = controller.local_addr()?.port();
    let mixed = proxy.local_addr()?.port();
    let listen = dns.local_addr()?.port();
    drop((controller, proxy, dns));
    for (persistent, subnet) in [(true, 18), (false, 19)] {
        let text = format!("mixed-port: {mixed}\nexternal-controller: 127.0.0.1:{port}\nsecret: fixture\nproxies: [{{name: E, type: http, server: 127.0.0.1, port: {outbound}}}]\nrules: ['DOMAIN,a.invalid,REJECT','DOMAIN,b.invalid,E','MATCH,REJECT']\nprofile: {{store-fake-ip: {persistent}}}\ndns: {{enable: true, enhanced-mode: fake-ip, fake-ip-range: '198.{subnet}.0.1/16', listen: '127.0.0.1:{listen}', nameserver: ['127.0.0.1:9']}}\n");
        fs::write(&launch.paths().rendered, &text)?;
        let facts = crate::speed_test::route_from_config(&text).dns;
        let pool = facts
            .checked_pool(&root, &home)?
            .ok_or("missing allocator")?;
        let start = || async {
            launch.confirm()?;
            let mut command = crate::kernel::launch::command(launch.run());
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let child = Supervisor::spawn_bundled(command, Some(&pool))?;
            let owner = child
                .identity()
                .ok_or_else(|| std::io::Error::other("missing pid"))?;
            let required = std::collections::BTreeSet::from([
                (
                    (std::net::Ipv4Addr::LOCALHOST, mixed).into(),
                    zephyr_kernel::NativeTransport::Tcp,
                ),
                (
                    (std::net::Ipv4Addr::LOCALHOST, listen).into(),
                    zephyr_kernel::NativeTransport::Udp,
                ),
            ]);
            let until = deadline();
            // The controller can authenticate while DNS is still starting.
            // Require both data-plane bindings before the first DNS packet.
            while !super::linux::owns_listeners(owner, &required)
                || !crate::kernel::control::ready::child_health(
                    &child,
                    port,
                    "fixture",
                    Some(zephyr_kernel::control::ProxyEndpoint::http(mixed)),
                    Duration::from_secs(2),
                )
                .await
            {
                assert!(child.try_wait()?.is_none() && Instant::now() < until);
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            Ok::<_, std::io::Error>(child)
        };
        let child = start().await?;
        let a = fake_address(listen, b'a').await?;
        let b = fake_address(listen, b'b').await?;
        assert_ne!(a, b);
        assert_eq!(facts.checked_pool(&root, &home).is_ok(), persistent);
        assert!(pool.reserve().is_err());
        verify_old_address(mixed, &receiver, a, false).await?;
        verify_old_address(mixed, &receiver, b, true).await?;
        child.terminate()?;
        if persistent {
            let replacement = start().await?;
            assert_eq!(fake_address(listen, b'b').await?, b);
            assert_eq!(fake_address(listen, b'a').await?, a);
            verify_old_address(mixed, &receiver, a, false).await?;
            verify_old_address(mixed, &receiver, b, true).await?;
            replacement.terminate()?;
        } else {
            assert!(facts.checked_pool(&root, &home).is_err());
            assert!(start().await.is_err());
        }
    }
    Ok(())
}
