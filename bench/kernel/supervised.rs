// Compiled inside the desktop supervisor so this exercises the real process
// handles, checks, authorization, gate, retry ledger and retirement worker.
use super::super::{lock, ManagedChild, ProcessOwner, ProcessRole, Supervisor};
use super::PreparedBridge;
use crate::kernel::state::{AcceptedText, AppliedConfig, EffectiveDns, RunRef};
use std::{fs, io, net::Ipv4Addr, path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout, Instant},
};
use zephyr_kernel::{extension::pinned_plan, managed::NativeTrust, Kernel, KernelKind, Platform};
use zephyr_kernel_install::{recovery::BundledLaunch, StagedBuild};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

async fn header(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        if bytes.len() >= 4096 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        bytes.push(stream.read_u8().await?);
    }
    Ok(bytes)
}

// An HTTP CONNECT receiver with a fixed marker, no forwarding or DNS. The
// non-loopback helper outbound must be a local interface in the test namespace.
async fn receiver(ip: Ipv4Addr, target: u16, marker: u8) -> io::Result<u16> {
    let listener = TcpListener::bind((ip, 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, remote)) = listener.accept().await {
            if remote.ip() != ip {
                continue;
            }
            tokio::spawn(async move {
                let expected = format!("CONNECT {LOCAL}:{target} ");
                if !header(&mut stream)
                    .await
                    .is_ok_and(|h| h.starts_with(expected.as_bytes()))
                {
                    return;
                }
                if stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.is_err() {
                    return;
                }
                while matches!(stream.read_u8().await, Ok(b'?')) {
                    if stream.write_u8(marker).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    Ok(port)
}

async fn ping(stream: &mut TcpStream, expected: u8) -> io::Result<()> {
    stream.write_u8(b'?').await?;
    if stream.read_u8().await? != expected {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

async fn hit(mixed: u16, target: u16, expected: u8) -> io::Result<TcpStream> {
    timeout(Duration::from_secs(8), async {
        let mut stream = TcpStream::connect((LOCAL, mixed)).await?;
        let request =
            format!("CONNECT {LOCAL}:{target} HTTP/1.1\r\nHost: {LOCAL}:{target}\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        if !header(&mut stream).await?.starts_with(b"HTTP/1.1 200 ") {
            return Err(io::ErrorKind::ConnectionRefused.into());
        }
        ping(&mut stream, expected).await?;
        Ok(stream)
    })
    .await
    .map_err(|_elapsed| io::ErrorKind::TimedOut)?
}

fn helpers(supervisor: &Supervisor) -> Vec<ManagedChild> {
    lock(&supervisor.children)
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter(|child| {
            lock(child)
                .registration
                .as_ref()
                .is_some_and(|r| r.owner.role == ProcessRole::Helper)
        })
        .map(ManagedChild)
        .collect()
}

async fn assert_unused(listener: &TcpListener) {
    assert!(
        timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err(),
        "unexpected receiver hit"
    );
}

struct Targets {
    mixed: u16,
    control: u16,
    native: u16,
    extra: u16,
    dns: u16,
    secret: String,
}

impl Targets {
    async fn config(&self, count: usize, ip: Ipv4Addr) -> io::Result<String> {
        let native = receiver(LOCAL, self.native, b'N').await?;
        let mut proxies =
            vec![serde_json::json!({"name":"native","type":"http","server":LOCAL,"port":native})];
        let mut rules = vec![
            "NETWORK,UDP,REJECT".to_owned(),
            format!("DST-PORT,{},native", self.native),
        ];
        for index in 0..count {
            let marker = if index + 1 == count { b'R' } else { b'X' };
            let port = receiver(ip, self.extra, marker).await?;
            proxies.push(serde_json::json!({"name":format!("aux{index}"),"type":"x-native","kernel":KernelKind::SingBox.id(),
                "outbound":{"type":"http","server":ip,"server_port":port}}));
        }
        if count > 0 {
            rules.push(format!("DST-PORT,{},aux{}", self.extra, count - 1));
        }
        rules.push("MATCH,REJECT".to_owned());
        let resolver = format!("tcp://{LOCAL}:{}", self.dns);
        let config = serde_json::json!({
            "external-controller":format!("{LOCAL}:{}", self.control), "secret":self.secret,
            "mixed-port":self.mixed,"mode":"rule", "allow-lan":false,"log-level":"silent", "ipv6":false,
            "dns":{"enable":true,"ipv6":false,"use-hosts":false,"use-system-hosts":false,
                "nameserver":[resolver],"proxy-server-nameserver":[resolver]},
            "proxies":proxies,"rules":rules,
        });
        Ok(config.to_string())
    }
}

async fn exercise(supervisor: &Supervisor, targets: &Targets, count: usize) -> Result {
    let mut old = hit(targets.mixed, targets.native, b'N')
        .await
        .map_err(|err| format!("initial native request: {}", err.kind()))?;
    assert!(helpers(supervisor).is_empty());
    if count == 0 {
        return Ok(());
    }
    let demand = || hit(targets.mixed, targets.extra, b'R');
    let started = Instant::now();
    let (a, b, native) = tokio::join!(demand(), demand(), ping(&mut old, b'N'));
    native?;
    let cold_error = |err: io::Error| {
        format!(
            "first helper request after {} ms: {}",
            started.elapsed().as_millis(),
            err.kind()
        )
    };
    let mut quiet = a.map_err(cold_error)?;
    let other = b.map_err(cold_error)?;
    let first_ms = started.elapsed().as_millis();
    drop(other);
    assert_eq!(helpers(supervisor).len(), 1);
    let warm = Instant::now();
    drop(
        demand()
            .await
            .map_err(|err| format!("warm request: {}", err.kind()))?,
    );
    let warm_us = warm.elapsed().as_micros();
    let reclaim = std::env::var_os("ZEPHYR_VERIFY_RECLAIM").is_some();
    if reclaim {
        sleep(Duration::from_secs(62)).await;
        ping(&mut quiet, b'R').await?;
        ping(&mut old, b'N').await?;
    }
    drop(quiet);
    if reclaim {
        let closed = Instant::now();
        timeout(Duration::from_secs(70), async {
            while !helpers(supervisor).is_empty() {
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await?;
        assert!(closed.elapsed() >= Duration::from_secs(60));
        drop(demand().await?);
    }
    let failed = helpers(supervisor).pop().ok_or("helper disappeared")?;
    {
        let mut process = lock(&failed.0);
        process.child.kill()?;
        let status = process.child.wait()?;
        process.publish(status);
    }
    drop(failed);
    assert!(demand().await.is_err(), "failure must close dependent path");
    ping(&mut old, b'N').await?;
    drop(hit(targets.mixed, targets.native, b'N').await?);
    let recovery = Instant::now();
    drop(demand().await.map_err(|err| {
        format!(
            "recovery request after {} ms: {}",
            recovery.elapsed().as_millis(),
            err.kind()
        )
    })?);
    let recovery_ms = recovery.elapsed().as_millis();
    ping(&mut old, b'N').await?;
    assert_eq!(helpers(supervisor).len(), 1);
    println!(
        "{}",
        serde_json::json!({"slots":count,"cold_pair_ms":first_ms,"warm_us":warm_us,"recovery_ms":recovery_ms,"reclaimed":reclaim,"native_survived":true})
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned releases and an isolated local IPv4 fixture address"]
async fn official_supervised_federation() -> Result {
    let home = tempfile::tempdir()?;
    let root = tempfile::tempdir()?;
    let count: usize = std::env::var("ZEPHYR_BRIDGE_SLOTS")
        .unwrap_or_else(|_| "1".into())
        .parse()?;
    assert!(matches!(count, 0 | 1 | 10 | 100));
    let ip = std::env::var("ZEPHYR_BRIDGE_LOCAL_IP")?.parse::<Ipv4Addr>()?;
    assert!(ip.is_private());
    let releases =
        PathBuf::from(std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release directory")?);
    let descriptor = Kernel::default().descriptor();
    let exe = home
        .path()
        .join(descriptor.primary_binary_name(Platform::current()));
    fs::copy(releases.join(descriptor.kind.id()), &exe)?;
    let launch = BundledLaunch::verify(home.path(), &exe, &[], &|| true)?;
    let mut command = crate::kernel::launch::command(launch.run());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let config_path = launch.paths().rendered.clone();
    let bind = || TcpListener::bind((LOCAL, 0));
    let (mixed, control, native, extra, dns) = (
        bind().await?,
        bind().await?,
        bind().await?,
        bind().await?,
        bind().await?,
    );
    let targets = Targets {
        mixed: mixed.local_addr()?.port(),
        control: control.local_addr()?.port(),
        native: native.local_addr()?.port(),
        extra: extra.local_addr()?.port(),
        dns: dns.local_addr()?.port(),
        secret: uuid::Uuid::new_v4().to_string(),
    };
    let source = targets.config(count, ip).await?;
    let mut text = AcceptedText::new(source.as_str());
    let pending = if count == 0 {
        crate::kernel::launch::check_candidate(&exe, home.path(), &[], source.as_bytes(), || true)?;
        None
    } else {
        let kind = KernelKind::SingBox;
        let pin = pinned_plan(kind)?;
        let filename = pin.url.path().rsplit('/').next().ok_or("archive")?;
        let helper = StagedBuild::pinned(root.path(), kind, &fs::read(releases.join(filename))?)?
            .install()?;
        let plan = PreparedBridge::prepare(
            &source,
            launch,
            helper,
            NativeTrust::ApprovedSnapshot,
            &|| true,
        )
        .map_err(|issue| format!("prepare {issue:?}"))?;
        text.projection = Some(String::from_utf8(plan.delivery().to_vec())?);
        Some(plan)
    };
    zephyr_kernel_install::write_new_private_file(&config_path, text.delivered().as_bytes())?;
    let applied = AppliedConfig {
        run: RunRef::new(1, 1),
        text: Arc::new(text),
        report: zephyr_kernel::RenderReport::default(),
        dns: EffectiveDns::default(),
    };
    drop((mixed, control));
    let (supervisor, _events) = Supervisor::channel();
    let child = Supervisor::spawn(command)?;
    let owner = ProcessOwner {
        run: applied.run,
        role: ProcessRole::Primary,
        operation: 1,
    };
    supervisor.register(&child, owner, Kernel::default(), None);
    timeout(Duration::from_secs(15), async {
        while !crate::kernel::control::ready::child_health(
            &child,
            targets.control,
            &targets.secret,
            Duration::from_secs(2),
        )
        .await
        {
            assert!(child.try_wait().unwrap().is_none());
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    // The controller can be healthy before the mixed listener has bound.
    // Prove ownership before counting any traffic. Never retry a failed hit.
    let deadline = Instant::now() + Duration::from_secs(5);
    while child
        .connect_loopback(targets.mixed, deadline)
        .await
        .is_none()
    {
        if Instant::now() >= deadline || child.try_wait()?.is_some() {
            return Err("mixed listener not ready".into());
        }
        sleep(Duration::from_millis(10)).await;
    }
    pending
        .map(|plan| {
            plan.publish(&supervisor, &child, &applied)
                .ok_or("activation")
        })
        .transpose()?;
    timeout(
        Duration::from_secs(180),
        exercise(&supervisor, &targets, count),
    )
    .await??;
    assert!(child.bundled_current(applied.run));
    for listener in [&native, &extra, &dns] {
        assert_unused(listener).await;
    }
    child.terminate()?;
    timeout(Duration::from_secs(3), async {
        while !helpers(&supervisor).is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}
