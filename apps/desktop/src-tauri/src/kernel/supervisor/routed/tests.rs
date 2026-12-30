use super::*;
use std::{fs, path::Path};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};
use zephyr_kernel::extension::pinned_plan;
use zephyr_kernel_install::StagedBuild;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn upstream(
    listener: &TcpListener,
    address: &[u8],
    destination: u16,
) -> TestResult<TcpStream> {
    let (mut stream, _) = listener.accept().await?;
    assert_eq!(stream.read_u8().await?, 5);
    let mut methods = vec![0; usize::from(stream.read_u8().await?)];
    stream.read_exact(&mut methods).await?;
    assert!(methods.contains(&0));
    stream.write_all(&[5, 0]).await?;
    let mut header = [0; 3];
    stream.read_exact(&mut header).await?;
    assert_eq!(header, [5, 1, 0]);
    let mut requested = vec![0; address.len()];
    stream.read_exact(&mut requested).await?;
    assert_eq!(requested, address);
    assert_eq!(stream.read_u16().await?, destination);
    stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80]).await?;
    assert_eq!(stream.read_u8().await?, 42);
    stream.write_all(&[43]).await?;
    Ok(stream)
}

async fn request(port: u16, address: &[u8], destination: u16) -> TestResult<TcpStream> {
    let mut proxy = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    proxy.write_all(&[5, 1, 0]).await?;
    assert_eq!(proxy.read_u16().await?, 0x0500);
    let mut req = vec![5, 1, 0];
    req.extend_from_slice(address);
    req.extend_from_slice(&destination.to_be_bytes());
    proxy.write_all(&req).await?;
    let mut reply = [0; 10];
    proxy.read_exact(&mut reply).await?;
    assert!(reply.starts_with(&[5, 0, 0, 1]));
    proxy.write_all(&[42]).await?;
    assert_eq!(proxy.read_u8().await?, 43);
    Ok(proxy)
}

pub(in crate::kernel) async fn connected(
    port: u16,
    domain: &[u8],
    listener: &TcpListener,
) -> TestResult<(TcpStream, TcpStream)> {
    let mut address = vec![3, u8::try_from(domain.len())?];
    address.extend_from_slice(domain);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            request(port, &address, 443),
            upstream(listener, &address, 443)
        )
    })
    .await?
}

pub(in crate::kernel) async fn no_bypass(port: u16, listener: &TcpListener) -> TestResult {
    let direct = TcpListener::bind("127.0.0.1:0").await?;
    let destination = direct.local_addr()?.port();
    // Match the trap's exact address, independent of localhost DNS and IPv6.
    let address = &[1, 127, 0, 0, 1];
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = direct.accept() => panic!("unexpected direct connection"),
            result = async {tokio::try_join!(request(port, address, destination), upstream(listener, address, destination))} => result,
        }
    }).await??;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), direct.accept())
            .await
            .is_err()
    );
    Ok(())
}

pub(in crate::kernel) async fn delivered(
    port: u16,
    domain: &[u8],
    listener: &TcpListener,
) -> TestResult {
    connected(port, domain, listener).await.map(drop)
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned Xray archive"]
async fn official_routed_child_checks_the_real_destination_and_retires_controls() -> TestResult {
    let dir = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let plan = pinned_plan(KernelKind::Xray)?;
    let name = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let archive = fs::read(Path::new(&dir).join(name))?;
    let root = tempfile::tempdir()?;
    let installed = StagedBuild::pinned(root.path(), plan.kind, &archive)?.install()?;
    let first = TcpListener::bind("127.0.0.1:0").await?;
    let second = TcpListener::bind("127.0.0.1:0").await?;
    let local = TcpListener::bind("127.0.0.1:0").await?;
    let mixed = local.local_addr()?.port();
    let a = first.local_addr()?.port();
    let b = second.local_addr()?.port();
    let text = format!(
        r"
proxies:
  - {{name: a, type: socks5, server: 127.0.0.1, port: {a}}}
  - {{name: aa, type: socks5, server: 127.0.0.1, port: {b}}}
proxy-groups:
  - {{name: Pick, type: select, proxies: [a, aa]}}
  - {{name: Both, type: load-balance, strategy: round-robin, proxies: [a, aa]}}
rules: ['DOMAIN,one.invalid,Pick','MATCH,Both']
"
    );
    let plan = Candidate::prepare(
        installed.build,
        &text,
        mixed,
        &BTreeMap::from([(0, 1)]),
        &|| true,
    )
    .and_then(Candidate::admit)
    .map_err(|issue| format!("preflight {issue:?}"))?;
    let socket = plan.candidate.endpoint.path().to_path_buf();
    assert!(!socket.exists());
    let owner = ProcessOwner::primary(44);
    let (supervisor, mut exits) = Supervisor::channel();
    drop(local);
    let child = plan
        .launch(&supervisor, owner, deadline(), &|| true)
        .await
        .map_err(|issue| format!("start {issue:?}"))?;
    assert!(!child.primary_peer(owner.run).current());
    assert_eq!(
        child
            .balancer(owner, 0, Action::Set(Some(0)), deadline(), &|| true)
            .await,
        Err(DispatchError::Unsent)
    );
    assert_eq!(
        child
            .balancer(
                ProcessOwner::primary(45),
                1,
                Action::Read,
                deadline(),
                &|| true
            )
            .await,
        Err(DispatchError::Unsent)
    );
    assert_eq!(
        child
            .balancer(owner, 1, Action::Read, deadline(), &|| true)
            .await,
        Ok(None)
    );
    #[cfg(target_os = "linux")]
    assert!(child.routed_pristine(owner, deadline()).await.is_some());
    delivered(mixed, b"one.invalid", &second).await?;
    for (member, listener) in [(0, &first), (1, &second)] {
        assert_eq!(
            child
                .balancer(owner, 1, Action::Set(Some(member)), deadline(), &|| true)
                .await,
            Ok(Some(member))
        );
        #[cfg(target_os = "linux")]
        assert!(child.routed_pristine(owner, deadline()).await.is_none());
        delivered(mixed, b"two.invalid", listener).await?;
    }
    assert_eq!(
        child
            .balancer(owner, 1, Action::Set(None), deadline(), &|| false)
            .await,
        Err(DispatchError::Unsent)
    );
    assert_eq!(
        child
            .balancer(owner, 1, Action::Read, deadline(), &|| true)
            .await,
        Ok(Some(1))
    );
    assert_eq!(
        child
            .balancer(owner, 1, Action::Set(None), deadline(), &|| true)
            .await,
        Ok(None)
    );
    #[cfg(target_os = "linux")]
    assert!(child.routed_pristine(owner, deadline()).await.is_some());
    child.terminate()?;
    let event = timeout_at(deadline(), exits.recv()).await?.ok_or("exit")?;
    assert_eq!(event.report.owner, owner);
    assert!(event.report.requested);
    assert!(!socket.exists());
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned Xray archive"]
async fn official_routed_journal_replays_the_checked_selection_with_a_fresh_endpoint() -> TestResult
{
    use crate::{
        core_manager::{
            core::session::{ManagedAccess, SessionOwner},
            CoreData,
        },
        kernel::{
            commands,
            providers::recovery::{Binding, Delivery, Saved},
            supervisor::{
                observe::{ExtensionWake, StabilityWindow},
                recovery::managed::{ManagedCandidate, ManagedRun, Pending},
                retry::FallbackCheck,
            },
        },
    };
    use zephyr_kernel::{recovery::Journal, KernelSelection};
    use zephyr_kernel_install::recovery::Store;

    let dir = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
    let plan = pinned_plan(KernelKind::Xray)?;
    let name = plan.url.path().rsplit('/').next().ok_or("archive")?;
    let archive = fs::read(Path::new(&dir).join(name))?;
    let root = tempfile::tempdir()?;
    let installed = StagedBuild::pinned(root.path(), plan.kind, &archive)?.install()?;
    let receiver = TcpListener::bind("127.0.0.1:0").await?;
    let local = TcpListener::bind("127.0.0.1:0").await?;
    let mixed = local.local_addr()?.port();
    let text = format!(
        r"
proxies:
  - {{name: a, type: socks5, server: 127.0.0.1, port: 1}}
  - {{name: b, type: socks5, server: 127.0.0.1, port: {}}}
proxy-groups:
  - {{name: Pick, type: select, proxies: [a, b]}}
rules: ['MATCH,Pick']
",
        receiver.local_addr()?.port()
    );
    tokio::task::spawn_blocking(move || -> TestResult {
        let candidate = Candidate::prepare(
            installed.build,
            &text,
            mixed,
            &BTreeMap::from([(0, 1)]),
            &|| true,
        )
        .map_err(|issue| format!("preflight {issue:?}"))?;
        let socket = candidate.endpoint.path().to_owned();
        let binding = Binding {
            elevated: false,
            profile: "test.yaml".to_owned(),
            build: Box::new(candidate.receipt().identity().clone()),
            source_revision: candidate.document().source_revision(),
            intent_revision: 8,
            selection_revision: None,
            preference: None,
            activation: None,
            device: None,
            scope: candidate.document().source_revision(),
            host_revision: None,
        };
        let key = [38; 32];
        assert!(candidate
            .seal(b"wrong source", &binding, &key, [52; 16])
            .is_err());
        let target = ManagedCandidate::from_pending(
            text.as_bytes(),
            Pending::Routed(Box::new(candidate)),
            &key,
            ProcessOwner::primary(1),
            binding.clone(),
        )?;
        let (supervisor, _exits) = Supervisor::channel();
        let state = std::sync::Mutex::new(CoreData::new());
        let allowed = |saved: &Binding| {
            assert!(saved == &binding);
            Ok(())
        };
        let mut host = SessionOwner::<ManagedRun>::capture(&state, 0, &|| false, &allowed)?;
        let mut store = Store::acquire(root.path())?;
        let ready = target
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
            )?;
        drop(local);
        let run =
            ready
                .begin(&mut store, None, false)?
                .launch(&mut store, &supervisor, &mut host)?;
        let mut window = StabilityWindow::managed(&run).ok_or("window")?;
        let snapshot = run.snapshot;
        let runtime = tokio::runtime::Handle::current();
        assert_eq!(
            runtime.block_on(window.tick()),
            Some(zephyr_kernel::recovery::Health::Pending)
        );
        host.publish_with(
            run,
            ManagedAccess {
                authorize: Arc::new(|_| Ok(())),
                resolve: Arc::new(|_| panic!("unexpected resolve")),
            },
        )?;
        let origin = crate::kernel::supervisor::foreground::Capture::read(
            &state.lock().unwrap(),
            crate::kernel::supervisor::network::revision(),
        )
        .ok_or("origin")?;
        let wake = ExtensionWake::capture(
            &state.lock().unwrap(),
            crate::kernel::supervisor::network::revision(),
        )
        .ok_or("wake")?;
        assert!(runtime.block_on(wake.probe(deadline())));
        assert!(origin.delivered(deadline()).is_some());
        let session = serde_json::to_value(commands::Session::snapshot(
            &state.lock().unwrap(),
            KernelSelection::MIHOMO,
        ))?;
        assert_eq!(session["info"]["evidence"]["level"], "routed_ready");
        assert_eq!(session["info"]["caps"]["control"], "LocalRpc");
        assert_eq!(session["facts"]["endpoint"]["source"], "observed");
        assert_eq!(session["activeConfig"], "test.yaml");
        assert!(session["controller"].is_null());
        assert_eq!(session["routedMenu"]["groups"][0]["selected"], 1);
        assert!(session["info"].get("routedMenu").is_none());
        assert!(!session
            .to_string()
            .contains(socket.to_str().ok_or("socket")?));
        runtime.block_on(delivered(mixed, b"before.invalid", &receiver))?;
        let saved = Saved::open(&store, &key, snapshot.id)?;
        let stop = state
            .lock()
            .unwrap()
            .extension_session()
            .unwrap()
            .stop_request();
        stop.execute(&mut store, &state)?;
        assert!(!wake.current(&state.lock().unwrap()));
        assert!(!runtime.block_on(wake.probe(deadline())));
        assert!(origin.delivered(deadline()).is_none());
        assert!(!socket.exists());
        let delivery = saved.replay(
            VerifiedBuild::open(root.path(), KernelKind::Xray)?,
            &binding,
            &|| true,
        )?;
        let Delivery::Routed(replay) = delivery else {
            return Err("wrong delivery".into());
        };
        assert_ne!(replay.endpoint.path(), socket);
        let next = replay
            .admit()
            .map_err(|error| format!("admission {error:?}"))?;
        let child = runtime
            .block_on(next.launch(&supervisor, ProcessOwner::primary(3), deadline(), &|| true))
            .map_err(|error| format!("restore {error:?}"))?;
        runtime.block_on(delivered(mixed, b"after.invalid", &receiver))?;
        child.terminate()?;
        Ok(())
    })
    .await??;
    Ok(())
}
