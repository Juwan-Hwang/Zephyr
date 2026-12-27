use super::*;
use std::{fs, path::Path};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};
use zephyr_kernel::extension::pinned_plan;
use zephyr_kernel_install::StagedBuild;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

async fn upstream(listener: &TcpListener, domain: &[u8]) -> TestResult {
    let (mut stream, _) = listener.accept().await?;
    assert_eq!(stream.read_u8().await?, 5);
    let mut methods = vec![0; usize::from(stream.read_u8().await?)];
    stream.read_exact(&mut methods).await?;
    assert!(methods.contains(&0));
    stream.write_all(&[5, 0]).await?;
    let mut header = [0; 5];
    stream.read_exact(&mut header).await?;
    assert_eq!(header, [5, 1, 0, 3, u8::try_from(domain.len())?]);
    let mut requested = vec![0; domain.len()];
    stream.read_exact(&mut requested).await?;
    assert_eq!(requested, domain);
    assert_eq!(stream.read_u16().await?, 443);
    stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80]).await?;
    assert_eq!(stream.read_u8().await?, 42);
    stream.write_all(&[43]).await?;
    Ok(())
}

async fn request(port: u16, domain: &[u8]) -> TestResult {
    let mut proxy = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    proxy.write_all(&[5, 1, 0]).await?;
    assert_eq!(proxy.read_u16().await?, 0x0500);
    let mut req = vec![5, 1, 0, 3, u8::try_from(domain.len())?];
    req.extend_from_slice(domain);
    req.extend_from_slice(&443_u16.to_be_bytes());
    proxy.write_all(&req).await?;
    let mut reply = [0; 10];
    proxy.read_exact(&mut reply).await?;
    assert!(reply.starts_with(&[5, 0, 0, 1]));
    proxy.write_all(&[42]).await?;
    assert_eq!(proxy.read_u8().await?, 43);
    Ok(())
}

async fn delivered(port: u16, domain: &[u8], listener: &TcpListener) -> TestResult {
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(upstream(listener, domain), request(port, domain))
    })
    .await??;
    Ok(())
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
    delivered(mixed, b"one.invalid", &second).await?;
    for (member, listener) in [(0, &first), (1, &second)] {
        assert_eq!(
            child
                .balancer(owner, 1, Action::Set(Some(member)), deadline(), &|| true)
                .await,
            Ok(Some(member))
        );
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
    child.terminate()?;
    let event = timeout_at(deadline(), exits.recv()).await?.ok_or("exit")?;
    assert_eq!(event.report.owner, owner);
    assert!(event.report.requested);
    assert!(!socket.exists());
    Ok(())
}
