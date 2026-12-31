// Compiled inside the desktop supervisor so this exercises the real process
// handles, checks, authorization, gate, retry ledger and retirement worker.
use super::super::{lock, memory, ManagedChild, ProcessOwner, ProcessRole, Supervisor};
use super::PreparedBridge;
use crate::kernel::state::{AcceptedText, AppliedConfig, EffectiveDns, RunRef};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, io, net::Ipv4Addr, path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout, Instant},
};
use zephyr_kernel::{extension::pinned_plan, managed::NativeTrust, Kernel, KernelKind, Platform};
use zephyr_kernel_install::{
    recovery::{BundledLaunch, Store},
    StagedBuild,
};

mod datagrams {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../bench/kernel/supervised_datagrams.rs"
    ));
}

mod measurement {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../bench/kernel/measurement.rs"
    ));
}

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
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

#[derive(Default)]
struct Arrivals {
    native: AtomicUsize,
    extra: AtomicUsize,
    unexpected: AtomicUsize,
}

// An HTTP CONNECT receiver with a fixed marker, no forwarding or DNS. The
// non-loopback helper outbound must be a local interface in the test namespace.
async fn receiver(
    ip: Ipv4Addr,
    target: u16,
    marker: u8,
    arrivals: Arc<Arrivals>,
) -> io::Result<u16> {
    let listener = TcpListener::bind((ip, 0)).await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, remote)) = listener.accept().await {
            // A malformed or aborted CONNECT still reached this exit.
            let count = match marker {
                b'N' => &arrivals.native,
                b'R' => &arrivals.extra,
                _ => &arrivals.unexpected,
            };
            count.fetch_add(1, Ordering::SeqCst);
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
                while let Ok(op) = stream.read_u8().await {
                    let sent = match op {
                        b'?' => stream.write_u8(marker).await,
                        b'!' => measurement::send(&mut stream, marker).await,
                        _ => break,
                    };
                    if sent.is_err() {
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

const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection established\r\n\r\n";

async fn tunnel(mixed: u16, target: u16, sent: impl FnOnce()) -> io::Result<TcpStream> {
    let mut stream = TcpStream::connect((LOCAL, mixed)).await?;
    let request = format!("CONNECT {LOCAL}:{target} HTTP/1.1\r\nHost: {LOCAL}:{target}\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    sent();
    if header(&mut stream).await? != ESTABLISHED {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(stream)
}

async fn hit(mixed: u16, target: u16, expected: u8) -> io::Result<TcpStream> {
    sampled_hit(mixed, target, expected, || {}).await
}

async fn sampled_hit(
    mixed: u16,
    target: u16,
    expected: u8,
    sent: impl FnOnce(),
) -> io::Result<TcpStream> {
    timeout(Duration::from_secs(8), async {
        let mut stream = tunnel(mixed, target, sent).await?;
        ping(&mut stream, expected).await?;
        Ok(stream)
    })
    .await
    .map_err(|_elapsed| io::ErrorKind::TimedOut)?
}

fn helpers(supervisor: &Supervisor) -> Vec<ManagedChild> {
    lock(&supervisor.children)
        .iter()
        .filter_map(|entry| entry.process.upgrade())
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

#[derive(Default)]
struct Targets {
    installation: PathBuf,
    arrivals: Arc<Arrivals>,
    mixed: u16,
    control: u16,
    native: u16,
    extra: u16,
    dns: u16,
    secret: String,
    audit: Option<datagrams::Audit>,
}

impl Targets {
    async fn begin_audit(
        &mut self,
        trial: Trial,
        supervisor: &Supervisor,
        child: &ManagedChild,
        run: RunRef,
    ) -> Result {
        if trial.measurement_mode().is_some() && std::env::var_os("ZEPHYR_BRIDGE_MEASURE").is_some()
        {
            return Ok(());
        }
        let audit = datagrams::Audit::new(child.primary_peer(run), self);
        self.audit = Some(timeout(Duration::from_secs(3), audit).await??);
        self.check_datagrams().await?;
        assert!(helpers(supervisor).is_empty());
        assert!(supervisor.first_helper_ready.get().is_none());
        Ok(())
    }

    async fn check_datagrams(&self) -> Result {
        if let Some(audit) = &self.audit {
            timeout(Duration::from_secs(3), Box::pin(audit.check(self))).await??;
        }
        Ok(())
    }

    async fn check_sinks(&self, listeners: [&TcpListener; 3]) -> Result {
        self.check_datagrams().await?;
        for listener in listeners {
            assert_unused(listener).await;
        }
        if let Some(audit) = &self.audit {
            audit.assert_quiet()?;
        }
        assert_eq!(self.arrivals.unexpected.load(Ordering::SeqCst), 0);
        Ok(())
    }

    async fn native_during<T>(
        &self,
        explicit: usize,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> Result<(T, usize)> {
        let before = self.arrivals.native.load(Ordering::SeqCst);
        let (mixed, native) = (self.mixed, self.native);
        let request =
            move |sent| async move { sampled_hit(mixed, native, b'N', sent).await.map(drop) };
        let (result, sent) =
            super::super::extension_tests::continuity::requests_during(operation, request).await?;
        let outcome = result?;
        assert_eq!(
            self.arrivals.native.load(Ordering::SeqCst),
            before + sent + explicit
        );
        Ok((outcome, sent))
    }

    async fn native_pair(&self, old: &mut TcpStream) -> io::Result<()> {
        let (fresh, existing) = tokio::join!(
            hit(self.mixed, self.native, b'N'),
            timeout(Duration::from_secs(8), ping(old, b'N')),
        );
        drop(fresh?);
        existing.map_err(|_elapsed| io::ErrorKind::TimedOut)?
    }

    async fn suspended_traffic(&self, old: &mut TcpStream) -> io::Result<()> {
        // The entire suspend can fit between two ticks of the outer sampler.
        let (blocked, native) = tokio::join!(
            blocked_request(self.mixed, self.extra),
            self.native_pair(old),
        );
        assert!(blocked?, "dependent request admitted during suspend");
        native
    }

    async fn cold_pair(
        &self,
        old: &mut TcpStream,
        started: Instant,
    ) -> Result<(TcpStream, Duration, Duration)> {
        let timed = || async {
            let response = hit(self.mixed, self.extra, b'R').await;
            (response, started.elapsed())
        };
        let ((a, ta), (b, tb), existing) = tokio::join!(timed(), timed(), ping(old, b'N'));
        existing?;
        let cold_error = |err: io::Error| {
            format!(
                "first helper request after {} ms: {}",
                started.elapsed().as_millis(),
                err.kind()
            )
        };
        let quiet = a.map_err(cold_error)?;
        drop(b.map_err(cold_error)?);
        assert_eq!(self.arrivals.extra.load(Ordering::SeqCst), 2);
        Ok((quiet, ta.min(tb), ta.max(tb)))
    }

    async fn reactivate(&self, old: &mut TcpStream) -> Result<(TcpStream, u128)> {
        let before = self.arrivals.extra.load(Ordering::SeqCst);
        let started = Instant::now();
        let (response, existing) = tokio::join!(
            async {
                let response = hit(self.mixed, self.extra, b'R').await;
                (response, started.elapsed())
            },
            ping(old, b'N')
        );
        existing?;
        let stream = response.0?;
        assert_eq!(self.arrivals.extra.load(Ordering::SeqCst), before + 1);
        Ok((stream, response.1.as_micros()))
    }

    async fn config(&self, count: usize, ip: Ipv4Addr, selection: bool) -> io::Result<String> {
        let native = receiver(ip, self.native, b'N', Arc::clone(&self.arrivals)).await?;
        let mut proxies =
            vec![serde_json::json!({"name":"native","type":"http","server":ip,"port":native})];
        let mut rules = vec![
            "NETWORK,UDP,REJECT".to_owned(),
            format!("DST-PORT,{},native", self.native),
        ];
        for index in 0..count {
            let expected = if selection { 0 } else { count - 1 };
            let marker = if index == expected { b'R' } else { b'X' };
            let port = receiver(ip, self.extra, marker, Arc::clone(&self.arrivals)).await?;
            proxies.push(serde_json::json!({"name":format!("aux{index}"),"type":"x-native","kernel":KernelKind::SingBox.id(),
                "outbound":{"type":"http","server":ip,"server_port":port}}));
        }
        if selection {
            rules.push(format!("DST-PORT,{},pick", self.extra));
        } else if count > 0 {
            rules.push(format!("DST-PORT,{},aux{}", self.extra, count - 1));
        }
        rules.push("MATCH,REJECT".to_owned());
        let resolver = format!("tcp://{LOCAL}:{}", self.dns);
        let mut config = serde_json::json!({
            "external-controller":format!("{LOCAL}:{}", self.control), "secret":self.secret,
            "mixed-port":self.mixed,"mode":"rule", "allow-lan":false,"log-level":"silent", "ipv6":false,
            "dns":{"enable":true,"ipv6":false,"use-hosts":false,"use-system-hosts":false,
                "nameserver":[resolver],"proxy-server-nameserver":[resolver]},
            "proxies":proxies,"rules":rules,
        });
        if selection {
            config["proxy-groups"] = serde_json::json!([
                {"name":"pick","type":"select","proxies":["native","aux0"]}
            ]);
        }
        Ok(config.to_string())
    }
}

fn cold_spawn(selection: Option<Instant>, (queued, ready): (Instant, Instant)) -> Result<Duration> {
    let start = selection.unwrap_or(queued);
    if start > queued || queued > ready {
        return Err("invalid helper timing".into());
    }
    Ok(ready - start)
}

#[test]
fn selection_cost_includes_resolution_but_ends_at_authenticated_readiness() -> Result {
    let start = Instant::now();
    let queued = start + Duration::from_millis(80);
    let ready = queued + Duration::from_millis(450);
    let first = ready + Duration::from_millis(15);
    assert_eq!(cold_spawn(Some(start), (queued, ready))?.as_millis(), 530);
    assert_eq!(cold_spawn(None, (queued, ready))?.as_millis(), 450);
    assert!(cold_spawn(Some(first), (queued, ready)).is_err());
    Ok(())
}

async fn exercise(
    supervisor: &Supervisor,
    primary: &ManagedChild,
    targets: &Targets,
    count: usize,
    selection: Option<RunRef>,
) -> Result<serde_json::Value> {
    let native_start = Instant::now();
    let mut old = hit(targets.mixed, targets.native, b'N')
        .await
        .map_err(|err| format!("initial native request: {}", err.kind()))?;
    assert!(helpers(supervisor).is_empty());
    assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), 0);
    let mut sample = serde_json::json!({"slots": count, "helpers_before": 0,
        "native_first_us": native_start.elapsed().as_micros()});
    if count == 0 {
        return Ok(sample);
    }
    let demand = || hit(targets.mixed, targets.extra, b'R');
    let cold = async {
        let selected = if let Some(run) = selection {
            Some(choose(supervisor, primary, run, targets, "native 2").await?)
        } else {
            None
        };
        let pair = targets
            .cold_pair(&mut old, selected.unwrap_or_else(Instant::now))
            .await?;
        Ok((pair, selected))
    };
    let (((mut quiet, first, pair), selected), cold_requests) =
        targets.native_during(0, cold).await?;
    ping(&mut old, b'N').await?;
    let timing = supervisor
        .first_helper_ready
        .get()
        .ok_or("missing readiness time")?;
    let ready = cold_spawn(selected, *timing)?;
    assert!(ready <= first);
    assert_eq!(helpers(supervisor).len(), 1);
    let warm = Instant::now();
    drop(
        demand()
            .await
            .map_err(|err| format!("warm request: {}", err.kind()))?,
    );
    let warm_us = warm.elapsed().as_micros();
    let helper = helpers(supervisor).pop().ok_or("missing helper")?;
    let owner = helper.identity().ok_or("helper identity")?;
    if std::env::var_os("ZEPHYR_BRIDGE_MEASURE").is_some() {
        let spawned = *supervisor
            .first_helper_spawned
            .get()
            .ok_or("missing spawn time")?;
        measurement::report_startup(selected, timing.0, spawned, timing.1)?;
        sample["paired"] = measurement::paired(primary, &helper, targets).await?;
    }
    drop(helper);
    let reclaim = std::env::var_os("ZEPHYR_VERIFY_RECLAIM").is_some();
    let reactivation = if reclaim {
        sleep(Duration::from_secs(62)).await;
        ping(&mut quiet, b'R').await?;
        ping(&mut old, b'N').await?;
        drop(quiet);
        let closed = Instant::now();
        let mut idle_peak = 0;
        timeout(Duration::from_secs(70), async {
            while !helpers(supervisor).is_empty() {
                if closed.elapsed() >= Duration::from_secs(2)
                    && closed.elapsed() < Duration::from_secs(60)
                {
                    let (rss, _, _) = memory::sample(owner)?;
                    idle_peak = idle_peak.max(rss);
                }
                sleep(Duration::from_millis(200)).await;
            }
            Result::Ok(())
        })
        .await??;
        assert!(closed.elapsed() >= Duration::from_secs(60));
        assert!(idle_peak > 0);
        assert_ne!(super::super::linux::identity(owner.pid), Some(owner));
        sample["idle_rss_kib"] = idle_peak.into();
        sample["helpers_reclaimed"] = 0.into();
        sample["release_ms"] = serde_json::json!(closed.elapsed().as_millis());
        let ((stream, micros), requests) = targets
            .native_during(0, targets.reactivate(&mut old))
            .await?;
        quiet = stream;
        ping(&mut old, b'N').await?;
        Some((micros, requests))
    } else {
        None
    };
    ping(&mut quiet, b'R').await?;
    let ((fault, recovery), native_requests) = targets
        .native_during(0, exercise_crash(supervisor, targets, &mut old, &mut quiet))
        .await?;
    targets.native_pair(&mut old).await?;
    sample["traffic"] = serde_json::json!({"cold_pair_ms":pair.as_millis(),"warm_us":warm_us,
        "cold_spawn_us":ready.as_micros(),"first_request_us":first.as_micros(),
        "cold_native_requests":cold_requests,
        "reactivation_us":reactivation.map(|(us, _)| us),
        "reactivation_native_requests":reactivation.map(|(_, count)| count),
        "fault_native_requests":native_requests,
        "fault_us":fault.as_micros(),"recovery_ms":recovery.as_millis(),
        "reclaimed":reclaim,"native_survived":true});
    Ok(sample)
}

async fn disconnected(stream: &mut TcpStream) -> io::Result<bool> {
    match ping(stream, b'R').await {
        Ok(()) => Ok(false),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(true)
        }
        Err(error) => Err(error),
    }
}

async fn blocked_request(mixed: u16, target: u16) -> io::Result<bool> {
    timeout(Duration::from_secs(8), async {
        // The pinned primary acknowledges CONNECT before dialing. Only a
        // disconnect during the payload exchange is evidence of rejection.
        let mut stream = tunnel(mixed, target, || {}).await?;
        disconnected(&mut stream).await
    })
    .await
    .map_err(|_elapsed| io::ErrorKind::TimedOut)?
}

#[tokio::test]
async fn dependent_rejection_requires_an_acknowledged_tunnel() -> io::Result<()> {
    let listener = TcpListener::bind((LOCAL, 0)).await?;
    let mixed = listener.local_addr()?.port();
    for (reply, expected) in [
        (&b""[..], None),
        (b"not HTTP\r\n\r\n", None),
        (b"HTTP/1.0 200 OK\r\n\r\nR", None),
        (b"HTTP/1.1 502 Bad Gateway\r\n\r\n", None),
        (b"HTTP/1.1 200 Connection established\r\n\r\nX", None),
        (b"HTTP/1.1 200 Connection established\r\n\r\nR", Some(false)),
        (ESTABLISHED, Some(true)),
    ] {
        let serve = async {
            let (mut socket, _) = listener.accept().await?;
            assert!(header(&mut socket)
                .await?
                .starts_with(b"CONNECT 127.0.0.1:42 "));
            socket.write_all(reply).await?;
            if reply.starts_with(ESTABLISHED) {
                assert_eq!(socket.read_u8().await?, b'?');
            }
            io::Result::Ok(())
        };
        let (sent, blocked) = tokio::join!(serve, blocked_request(mixed, 42));
        sent?;
        assert_eq!(blocked.ok(), expected);
    }
    drop(listener);
    assert!(blocked_request(mixed, 42).await.is_err());
    Ok(())
}

async fn exercise_crash(
    supervisor: &Supervisor,
    targets: &Targets,
    old: &mut TcpStream,
    dependent: &mut TcpStream,
) -> Result<(Duration, Duration)> {
    let demand = || hit(targets.mixed, targets.extra, b'R');
    let failed = helpers(supervisor).pop().ok_or("helper disappeared")?;
    // Either the session check or a request may discover the exit first.
    // Deny retry admission until both dependent requests have failed closed.
    let recovery_guard = Store::acquire(&targets.installation)?;
    assert!(
        matches!(Store::acquire(&targets.installation), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    );
    let arrivals = &targets.arrivals;
    let previous = arrivals.extra.load(Ordering::SeqCst);
    let fault = Instant::now();
    {
        let mut process = lock(&failed.0);
        process.child.kill()?;
        let status = process.child.wait()?;
        process.publish(status);
    }
    drop(failed);
    let (blocked, native, datagrams, lost) = tokio::join!(
        blocked_request(targets.mixed, targets.extra),
        ping(old, b'N'),
        targets.check_datagrams(),
        timeout(Duration::from_secs(8), disconnected(dependent)),
    );
    datagrams?;
    native?;
    assert!(lost??, "old dependent stream survived helper termination");
    assert!(blocked?, "expected explicit dependent-path rejection");
    assert!(
        blocked_request(targets.mixed, targets.extra).await?,
        "retry succeeded with the recovery ledger locked"
    );
    assert_eq!(arrivals.extra.load(Ordering::SeqCst), previous);
    assert!(helpers(supervisor).is_empty());
    drop(recovery_guard);
    let recovery = Instant::now();
    let ((restored, elapsed), native) = tokio::join!(
        async { (demand().await, recovery.elapsed()) },
        ping(old, b'N'),
    );
    native?;
    drop(restored.map_err(|err| {
        format!(
            "recovery request after {} ms: {}",
            elapsed.as_millis(),
            err.kind()
        )
    })?);
    assert_eq!(arrivals.extra.load(Ordering::SeqCst), previous + 1);
    ping(old, b'N').await?;
    assert_eq!(helpers(supervisor).len(), 1);
    Ok((recovery.duration_since(fault) + elapsed, elapsed))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned releases and an isolated local IPv4 fixture address"]
async fn official_supervised_federation() -> Result {
    supervised_trial(Trial::Rule).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned releases and an isolated local IPv4 fixture address"]
async fn official_supervised_start_timeout() -> Result {
    supervised_trial(Trial::Timeout).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned releases and an isolated local IPv4 fixture address"]
async fn official_supervised_selection() -> Result {
    supervised_trial(Trial::Selection).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned releases and an isolated local IPv4 fixture address"]
async fn official_supervised_subscription() -> Result {
    supervised_trial(Trial::Subscription).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned releases and the private CA from isolated.sh"]
async fn official_supervised_subscription_traffic() -> Result {
    supervised_trial(Trial::SubscriptionTraffic).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned releases and the private CA from isolated.sh"]
async fn official_supervised_multi_ua() -> Result {
    supervised_trial(Trial::MultiUa).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned releases and an isolated local IPv4 fixture address"]
async fn official_supervised_network() -> Result {
    supervised_trial(Trial::Network).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trial {
    Rule,
    Network,
    Timeout,
    Selection,
    Subscription,
    SubscriptionTraffic,
    MultiUa,
}

impl Trial {
    const fn measurement_mode(self) -> Option<&'static str> {
        match self {
            Self::Rule => Some("linux-ordinary-rule-tcp4-v4"),
            Self::MultiUa => Some("linux-ordinary-multi-ua-select-naive-tcp4-v5"),
            Self::Network
            | Self::Timeout
            | Self::Selection
            | Self::Subscription
            | Self::SubscriptionTraffic => None,
        }
    }

    const fn subscription(self) -> bool {
        matches!(
            self,
            Self::Subscription | Self::SubscriptionTraffic | Self::MultiUa
        )
    }

    fn slots(self) -> Result<usize> {
        match self {
            Self::Subscription | Self::SubscriptionTraffic | Self::Network => Ok(1),
            // aux1 exists but is not a member of the selector.
            Self::Selection => Ok(2),
            Self::Rule | Self::Timeout | Self::MultiUa => {
                let count = std::env::var("ZEPHYR_BRIDGE_SLOTS")
                    .unwrap_or_else(|_| "1".into())
                    .parse()?;
                assert!(matches!(count, 0 | 1 | 10 | 100));
                Ok(count)
            }
        }
    }

    async fn source(
        self,
        targets: &Targets,
        ip: Ipv4Addr,
        count: usize,
    ) -> Result<(String, Option<TcpListener>)> {
        if self.subscription() {
            return subscription_source(targets, ip, count).await;
        }
        let source = targets.config(count, ip, self == Self::Selection).await?;
        Ok((source, None))
    }

    async fn run(
        self,
        supervisor: &Supervisor,
        child: &ManagedChild,
        run: RunRef,
        targets: &Targets,
        count: usize,
        naive: Option<(TcpListener, PathBuf)>,
    ) -> Result<serde_json::Value> {
        let deadline = Duration::from_secs(30);
        match self {
            Self::Rule | Self::MultiUa => {
                let server = match naive {
                    Some((exit, binary)) => Some(naive_server(&binary, exit, targets).await?),
                    None => None,
                };
                let sample = timeout(
                    Duration::from_secs(240),
                    exercise(
                        supervisor,
                        child,
                        targets,
                        count,
                        (self == Self::MultiUa).then_some(run),
                    ),
                )
                .await??;
                if let Some((process, _home)) = server {
                    process.terminate()?;
                }
                return Ok(sample);
            }
            Self::Subscription | Self::SubscriptionTraffic => {
                let (exit, binary) = naive.ok_or("missing subscription receiver")?;
                let server = (self == Self::SubscriptionTraffic).then_some(binary);
                let operation =
                    exercise_subscription(supervisor, child, run, targets, exit, server);
                timeout(deadline, operation).await??;
            }
            Self::Network => {
                let network = Box::pin(exercise_network(supervisor, child, targets));
                timeout(deadline, network).await??;
            }
            Self::Selection => {
                timeout(
                    deadline,
                    exercise_selection(supervisor, child, run, targets),
                )
                .await??;
            }
            Self::Timeout => {
                timeout(
                    Duration::from_secs(25),
                    exercise_timeout(supervisor, targets),
                )
                .await??;
            }
        }
        Ok(serde_json::Value::Null)
    }
}

#[tokio::test]
async fn suspended_traffic_detects_loss_of_only_new_native_connections() -> Result {
    let listener = TcpListener::bind((LOCAL, 0)).await?;
    let targets = Targets {
        mixed: listener.local_addr()?.port(),
        native: 42,
        extra: 43,
        ..Targets::default()
    };
    let accept = || async {
        let (mut socket, _) = listener.accept().await?;
        let request = header(&mut socket).await?;
        socket.write_all(ESTABLISHED).await?;
        assert_eq!(socket.read_u8().await?, b'?');
        io::Result::Ok((socket, request))
    };
    let serve = async {
        let (mut old, _) = accept().await?;
        old.write_u8(b'N').await?;
        // Close both new tunnels during suspend. The old one stays healthy.
        let mut requests = [accept().await?.1, accept().await?.1];
        requests.sort();
        assert!(requests[0].starts_with(b"CONNECT 127.0.0.1:42 "));
        assert!(requests[1].starts_with(b"CONNECT 127.0.0.1:43 "));
        for _ in 0..2 {
            assert_eq!(old.read_u8().await?, b'?');
            old.write_u8(b'N').await?;
        }
        accept().await?.0.write_u8(b'N').await
    };
    let exercise = async {
        let mut old = hit(targets.mixed, targets.native, b'N').await?;
        let error = targets.suspended_traffic(&mut old).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        targets.native_pair(&mut old).await
    };
    timeout(Duration::from_secs(3), async {
        tokio::try_join!(serve, exercise)
    })
    .await??;
    Ok(())
}

async fn suspend_and_resume(
    supervisor: &Supervisor,
    queue: &super::HelperQueue,
    targets: &Targets,
    native: &mut TcpStream,
) -> Result<(TcpStream, usize)> {
    use super::super::network;
    use zephyr_kernel::bridge::SourceId;

    // Restore the process-wide power state even on a timeout or failed assertion.
    struct Wake;
    impl Drop for Wake {
        fn drop(&mut self) {
            network::power(false);
        }
    }

    let before = targets.arrivals.extra.load(Ordering::SeqCst);
    let (first, requests) = targets
        .native_during(1, async {
            network::power(true);
            let wake = Wake;
            network::invalidate();
            let slot = SourceId::proxy_slot(1).ok_or("slot")?;
            let (permit, traffic, datagrams) = tokio::join!(
                queue.acquire(slot, Instant::now() + Duration::from_secs(3)),
                Box::pin(targets.suspended_traffic(native)),
                targets.check_datagrams(),
            );
            assert!(permit.is_none());
            traffic?;
            datagrams?;
            assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), before);
            drop(wake);
            ping(native, b'N').await?;
            if before == 0 {
                assert!(helpers(supervisor).is_empty());
                assert!(supervisor.first_helper_ready.get().is_none());
            }
            let first = hit(targets.mixed, targets.extra, b'R').await?;
            ping(native, b'N').await?;
            Ok(first)
        })
        .await?;
    assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), before + 1);
    println!("B16_WAKE previous_arrivals={before} native_requests={requests} suspended_requests=1");
    Ok((first, requests))
}

async fn saturated_network_change(
    queue: &super::HelperQueue,
    targets: &Targets,
    old: &mut TcpStream,
    native: &mut TcpStream,
) -> Result {
    use super::super::network;
    use zephyr_kernel::bridge::SourceId;

    let slot = SourceId::proxy_slot(1).ok_or("slot")?;
    let stale = queue
        .acquire(slot, Instant::now() + Duration::from_secs(3))
        .await
        .ok_or("permit")?;
    assert!(stale.current());
    // A saturated actor queue must not preserve a previously verified permit.
    let (events, _backlog) = tokio::sync::mpsc::channel(1);
    let notify = || crate::network_coordinator::platform::notify_native(&events, "fixture");
    notify()?;
    let before = network::revision();
    assert!(matches!(
        notify(),
        Err(tokio::sync::mpsc::error::TrySendError::Full(_))
    ));
    assert_ne!(before, network::revision());
    assert!(!stale.current());
    let (fresh, existing, unaffected, datagrams) = tokio::join!(
        hit(targets.mixed, targets.extra, b'R'),
        ping(old, b'R'),
        targets.native_pair(native),
        targets.check_datagrams(),
    );
    datagrams?;
    drop(fresh?);
    existing?;
    unaffected?;
    assert!(!stale.current());
    Ok(())
}

async fn exercise_network(
    supervisor: &Supervisor,
    primary: &ManagedChild,
    targets: &Targets,
) -> Result {
    use super::super::network;
    use zephyr_kernel::bridge::SourceId;

    let queue = Arc::clone(
        &lock(&primary.0)
            .bridge
            .as_ref()
            .ok_or("bridge")?
            .access
            .queue,
    );
    let mut native = hit(targets.mixed, targets.native, b'N').await?;
    assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), 0);
    let (mut old, cold) = suspend_and_resume(supervisor, &queue, targets, &mut native).await?;
    targets.native_pair(&mut native).await?;
    let owner = helpers(supervisor)
        .pop()
        .and_then(|child| child.identity())
        .ok_or("helper identity")?;
    let slot = SourceId::proxy_slot(1).ok_or("slot")?;
    let sleeping = queue
        .acquire(slot, Instant::now() + Duration::from_secs(3))
        .await
        .ok_or("pre-suspend permit")?;
    assert!(sleeping.current());
    let (resumed, warm) = suspend_and_resume(supervisor, &queue, targets, &mut native).await?;
    drop(resumed);
    assert!(!sleeping.current());
    drop(sleeping);
    ping(&mut old, b'R').await?;
    assert_eq!(helpers(supervisor).len(), 1);
    assert_eq!(helpers(supervisor)[0].identity(), Some(owner));

    saturated_network_change(&queue, targets, &mut old, &mut native).await?;
    assert_eq!(helpers(supervisor).len(), 1);
    assert_eq!(helpers(supervisor)[0].identity(), Some(owner));
    ping(&mut old, b'R').await?;

    let revoke = primary.federation_revoker().ok_or("grant")?;
    revoke();
    network::invalidate();
    let (rejected, other) = tokio::join!(
        blocked_request(targets.mixed, targets.extra),
        targets.native_pair(&mut native)
    );
    assert!(rejected?);
    other?;
    assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), 3);
    assert_eq!(
        targets.arrivals.native.load(Ordering::SeqCst),
        4 + 2 + cold + warm
    );
    Ok(())
}

async fn select_helper(
    supervisor: &Supervisor,
    primary: &ManagedChild,
    run: RunRef,
    targets: &Targets,
    member: &str,
) -> Result<TcpStream> {
    let mut old = hit(targets.mixed, targets.native, b'N').await?;
    let (selection, native) = tokio::join!(
        choose(supervisor, primary, run, targets, member),
        targets.native_pair(&mut old)
    );
    selection?;
    native?;
    Ok(old)
}

async fn choose(
    supervisor: &Supervisor,
    primary: &ManagedChild,
    run: RunRef,
    targets: &Targets,
    member: &str,
) -> Result<Instant> {
    use crate::kernel::control::{ready, ClashApi, Writer};
    use zephyr_kernel::ClashRequest;

    let peer = primary.primary_peer(run);
    let access = lock(&primary.0)
        .bridge
        .as_ref()
        .ok_or("bridge")?
        .access
        .clone();
    let resolve = |member| {
        super::Selection::resolve(
            access.clone(),
            &peer,
            targets.control,
            &targets.secret,
            "pick",
            member,
        )
    };
    let selected = || async {
        let bytes = ready::selectors(&peer, targets.control, &targets.secret, || peer.current())
            .await
            .ok_or("selectors")?;
        let view: serde_json::Value = serde_json::from_slice(&bytes)?;
        Result::Ok(view["proxies"]["pick"]["now"].clone())
    };
    assert_eq!(selected().await?, "native");
    assert!(resolve("aux1").await.is_err());
    drop(resolve("native").await?);
    assert!(helpers(supervisor).is_empty());
    assert!(supervisor.first_helper_ready.get().is_none());
    let started = Instant::now();
    let permit = resolve(member).await?;
    assert_eq!(helpers(supervisor).len(), 1);
    assert!(supervisor.first_helper_ready.get().is_some());
    assert_eq!(selected().await?, "native");
    assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), 0);
    tokio::task::block_in_place(|| -> Result {
        let api = ClashApi::new(targets.control, &targets.secret);
        let current = || peer.current();
        let writer = Writer::new(api, &peer, &current);
        permit.confirm(&writer, "pick", member)?;
        let (status, _) = writer
            .send(
                &ClashRequest::select("pick", member),
                Duration::from_secs(5),
            )
            .map_err(|_error| "selection write")?;
        assert!(status.is_success());
        Ok(())
    })?;
    drop(permit);
    assert_eq!(selected().await?, member);
    Ok(started)
}

async fn exercise_selection(
    supervisor: &Supervisor,
    primary: &ManagedChild,
    run: RunRef,
    targets: &Targets,
) -> Result {
    let mut old = select_helper(supervisor, primary, run, targets, "aux0").await?;
    let (first, native) = tokio::join!(
        hit(targets.mixed, targets.extra, b'R'),
        targets.native_pair(&mut old)
    );
    native?;
    drop(first?);
    assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), 1);
    assert_eq!(targets.arrivals.native.load(Ordering::SeqCst), 3);
    Ok(())
}

// The second answer deliberately collides with the native name. The only
// route to the additional exit is through the expanded first-answer group.
async fn subscription_source(
    targets: &Targets,
    ip: Ipv4Addr,
    count: usize,
) -> Result<(String, Option<TcpListener>)> {
    let native = receiver(ip, targets.native, b'N', Arc::clone(&targets.arrivals)).await?;
    let first = format!(
        "# preserve first answer\r\n\
         dns: {{enable: true, ipv6: false, use-hosts: false, use-system-hosts: false, nameserver: ['tcp://{LOCAL}:{dns}'], proxy-server-nameserver: ['tcp://{LOCAL}:{dns}']}}\r\n\
         proxies: [{{name: native, type: http, server: {ip}, port: {native}}}]\r\n\
         proxy-groups: [{{name: pick, type: select, proxies: [native]}}]\r\n\
         rules: ['NETWORK,UDP,REJECT', 'DST-PORT,{local},native', 'DST-PORT,{extra},pick', 'MATCH,REJECT']\r\n",
        dns = targets.dns, local = targets.native, extra = targets.extra
    );
    let mut exit = None;
    let mut nodes = Vec::with_capacity(count);
    for index in 0..count {
        let (tag, port) = if index + 1 == count {
            let listener = TcpListener::bind((ip, 0)).await?;
            let port = listener.local_addr()?.port();
            exit = Some(listener);
            ("native".to_owned(), port)
        } else {
            let port = receiver(ip, targets.extra, b'X', Arc::clone(&targets.arrivals)).await?;
            (format!("unused{index}"), port)
        };
        nodes.push(serde_json::json!({
            "type":"naive","tag":tag,"server":ip,"server_port":port,
            "username":"fixture","password":"fixture",
            "tls":{"enabled":true,"server_name":"edge.invalid"}
        }));
    }
    let second = if count == 0 {
        first.clone()
    } else {
        serde_json::json!({"outbounds":nodes}).to_string()
    };
    let merged =
        crate::core_manager::core::subscription::federated_answers(first, second, count).await?;
    assert!(merged.starts_with("# preserve first answer\r\n"));
    let mut source: serde_json::Value = serde_yaml::from_str(&merged)?;
    let members = &source["proxy-groups"][0]["proxies"];
    assert_eq!(members.as_array().ok_or("selector")?.len(), count + 1);
    assert_eq!(members[0], "native");
    for index in 1..=count {
        assert_eq!(
            source["proxies"][index]["x-origin"],
            KernelKind::SingBox.id()
        );
        assert_eq!(members[index], source["proxies"][index]["name"]);
    }
    if count > 0 {
        assert_eq!(members[count], "native 2");
    }
    source["external-controller"] = format!("{LOCAL}:{}", targets.control).into();
    source["secret"] = targets.secret.clone().into();
    source["mixed-port"] = targets.mixed.into();
    source["log-level"] = "silent".into();
    Ok((source.to_string(), exit))
}

async fn exercise_subscription(
    supervisor: &Supervisor,
    primary: &ManagedChild,
    run: RunRef,
    targets: &Targets,
    exit: TcpListener,
    binary_path: Option<PathBuf>,
) -> Result {
    let mut old = select_helper(supervisor, primary, run, targets, "native 2").await?;
    assert_unused(&exit).await;
    if let Some(binary) = binary_path {
        let (server, _home) = naive_server(&binary, exit, targets).await?;
        let (first, native) = tokio::join!(
            hit(targets.mixed, targets.extra, b'R'),
            targets.native_pair(&mut old)
        );
        native?;
        let mut stream = first?;
        ping(&mut stream, b'R').await?;
        assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), 1);
        server.terminate()?;
    } else {
        subscription_rejection(exit, targets, &mut old).await?;
    }
    ping(&mut old, b'N').await?;
    assert_eq!(targets.arrivals.native.load(Ordering::SeqCst), 3);
    assert_eq!(helpers(supervisor).len(), 1);
    Ok(())
}

// The test server has only an HTTP CONNECT outbound. Its receiver accepts
// the original target, replies with R and never forwards the request.
async fn naive_server(
    binary: &std::path::Path,
    exit: TcpListener,
    targets: &Targets,
) -> Result<(ManagedChild, tempfile::TempDir)> {
    let address = exit.local_addr()?;
    let std::net::IpAddr::V4(ip) = address.ip() else {
        return Err("expected private IPv4 address".into());
    };
    let certs = PathBuf::from(std::env::var_os("ZEPHYR_NAIVE_CERTS").ok_or("use isolated.sh")?);
    let port = receiver(ip, targets.extra, b'R', Arc::clone(&targets.arrivals)).await?;
    let config = serde_json::json!({
        "log": {"disabled":true},
        "inbounds":[{"type":"naive","listen":ip,"listen_port":address.port(),"network":"tcp",
            "users":[{"username":"fixture","password":"fixture"}],
            "tls":{"enabled":true,"certificate_path":certs.join("edge.crt"),
                "key_path":certs.join("edge.key")}}],
        "outbounds":[{"type":"http","server":ip,"server_port":port}]
    });
    let home = tempfile::tempdir()?;
    let path = home.path().join("receiver.json");
    zephyr_kernel_install::write_new_private_file(&path, &serde_json::to_vec(&config)?)?;
    let mut command = std::process::Command::new(binary);
    command
        .env_clear()
        .current_dir(home.path())
        .args(["run", "-c", "receiver.json"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    drop(exit);
    let server = Supervisor::spawn(command)?;
    timeout(Duration::from_secs(5), async {
        while TcpStream::connect(address).await.is_err() {
            assert!(server.try_wait()?.is_none(), "Naive receiver exited");
            sleep(Duration::from_millis(20)).await;
        }
        io::Result::Ok(())
    })
    .await??;
    Ok((server, home))
}

async fn subscription_rejection(
    exit: TcpListener,
    targets: &Targets,
    old: &mut TcpStream,
) -> Result {
    let reject = async move {
        let (stream, peer) = exit.accept().await?;
        assert_eq!(peer.ip(), exit.local_addr()?.ip());
        // Naive retries a failed handshake. Refuse retries instead of leaving
        // an unread ClientHello in the accept queue until the request times out.
        drop(exit);
        let mut handshake = tokio_rustls::LazyConfigAcceptor::new(
            tokio_rustls::rustls::server::Acceptor::default(),
            stream,
        )
        .await?;
        assert_eq!(handshake.client_hello().server_name(), Some("edge.invalid"));
        // A fatal TLS handshake_failure. Never weaken certificate checking
        // or claim that a ClientHello establishes a working data tunnel.
        handshake.io.write_all(&[21, 3, 3, 0, 2, 2, 40]).await
    };
    let (received, blocked, native) = tokio::join!(
        reject,
        blocked_request(targets.mixed, targets.extra),
        targets.native_pair(old)
    );
    received?;
    assert!(blocked?);
    native?;
    Ok(())
}

async fn exercise_timeout(supervisor: &Supervisor, targets: &Targets) -> Result {
    let mut old = hit(targets.mixed, targets.native, b'N').await?;
    targets
        .native_during(0, delayed_start(supervisor, targets, &mut old))
        .await?;
    targets.native_pair(&mut old).await?;
    Ok(())
}

async fn delayed_start(supervisor: &Supervisor, targets: &Targets, old: &mut TcpStream) -> Result {
    let started = supervisor
        .stall_first_helper
        .as_ref()
        .ok_or("missing fault")?;
    let demand = || hit(targets.mixed, targets.extra, b'R');
    let during = async {
        started.notified().await;
        let child = helpers(supervisor)
            .pop()
            .ok_or_else(|| io::Error::other("missing delayed helper"))?;
        let owner = child
            .identity()
            .ok_or_else(|| io::Error::other("missing delayed process"))?;
        drop(child);
        ping(old, b'N').await?;
        targets.check_datagrams().await?;
        assert_eq!(super::super::linux::identity(owner.pid), Some(owner));
        Result::Ok(owner)
    };
    let (blocked, observed) = tokio::join!(blocked_request(targets.mixed, targets.extra), during);
    let owner = observed?;
    assert!(blocked?, "expected explicit dependent-path rejection");
    timeout(Duration::from_secs(6), async {
        while !helpers(supervisor).is_empty()
            || super::super::linux::identity(owner.pid) == Some(owner)
        {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await?;
    assert!(supervisor.first_helper_ready.get().is_none());
    assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), 0);
    let (retry, native) = tokio::join!(demand(), ping(old, b'N'));
    native?;
    drop(retry?);
    assert_eq!(targets.arrivals.extra.load(Ordering::SeqCst), 1);
    assert_eq!(helpers(supervisor).len(), 1);
    Ok(())
}

async fn supervised_trial(trial: Trial) -> Result {
    let home = tempfile::tempdir()?;
    let root = tempfile::tempdir()?;
    let count = trial.slots()?;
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
    let primary_build = launch.identity().clone();
    let mut helper_build = None;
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
    let mut targets = Targets {
        installation: root.path().to_owned(),
        arrivals: Arc::default(),
        mixed: mixed.local_addr()?.port(),
        control: control.local_addr()?.port(),
        native: native.local_addr()?.port(),
        extra: extra.local_addr()?.port(),
        dns: dns.local_addr()?.port(),
        secret: uuid::Uuid::new_v4().to_string(),
        audit: None,
    };
    let (source, exit) = trial.source(&targets, ip, count).await?;
    let mut text = AcceptedText::new(source.as_str());
    let (pending, naive) = if count == 0 {
        crate::kernel::launch::check_candidate(&exe, home.path(), &[], source.as_bytes(), || true)?;
        (None, None)
    } else {
        let kind = KernelKind::SingBox;
        let pin = pinned_plan(kind)?;
        let filename = pin.url.path().rsplit('/').next().ok_or("archive")?;
        let helper = StagedBuild::pinned(
            &targets.installation,
            kind,
            &fs::read(releases.join(filename))?,
        )?
        .install()?;
        helper_build = Some(helper.build.identity().clone());
        let receiver = exit.map(|listener| (listener, helper.build.executable()));
        let plan = PreparedBridge::prepare(
            &source,
            launch,
            helper,
            if trial.subscription() {
                NativeTrust::Unconfirmed
            } else {
                NativeTrust::ApprovedSnapshot
            },
            &|| true,
        )
        .map_err(|issue| format!("prepare {issue:?}"))?;
        text.projection = Some(String::from_utf8(plan.delivery().to_vec())?);
        (Some(plan), receiver)
    };
    zephyr_kernel_install::write_new_private_file(&config_path, text.delivered().as_bytes())?;
    let applied = AppliedConfig {
        run: RunRef::new(1, 1),
        text: Arc::new(text),
        tun_patch: None,
        report: zephyr_kernel::RenderReport::default(),
        dns: EffectiveDns::default(),
    };
    drop((mixed, control));
    let (mut supervisor, _events) = Supervisor::channel();
    if trial == Trial::Timeout {
        assert!(count > 0);
        supervisor.stall_first_helper = Some(Arc::default());
    }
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
            Some(zephyr_kernel::control::ProxyEndpoint::http(targets.mixed)),
            Duration::from_secs(2),
        )
        .await
        {
            assert!(child.try_wait().unwrap().is_none());
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await?;
    pending
        .map(|plan| {
            plan.publish(&supervisor, &child, &applied)
                .ok_or("activation")
        })
        .transpose()?;
    if let Some(assigned) = child.node_assignments() {
        assert!(count > 0);
        assert_eq!(
            serde_json::to_value(assigned)?,
            serde_json::json!({"primary": 1, "helper": count})
        );
    } else {
        assert_eq!(count, 0);
    }
    targets
        .begin_audit(trial, &supervisor, &child, applied.run)
        .await?;
    let mut sample = trial
        .run(&supervisor, &child, applied.run, &targets, count, naive)
        .await?;
    targets.check_sinks([&native, &extra, &dns]).await?;
    assert!(child.bundled_current(applied.run));
    child.terminate()?;
    timeout(Duration::from_secs(3), async {
        while !helpers(&supervisor).is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let Some(mode) = trial.measurement_mode() else {
        return Ok(());
    };
    sample["mode"] = mode.into();
    sample["primary"] = serde_json::to_value(primary_build)?;
    sample["helper"] = serde_json::to_value(helper_build)?;
    println!("B16_SAMPLE {sample}");
    Ok(())
}
