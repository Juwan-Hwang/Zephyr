use super::super::{
    fetch_dependency, render::Snapshot, Candidate, DependencyError, DependencyRoute, Issue, Policy,
};
use crate::kernel::supervisor::{
    bundled::tests::switch_fixture,
    extension_tests::{continuity::while_serving, preserved_stream, prove_stream},
};
use std::{future::Future, io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpListener,
    time::{timeout, Instant},
};

async fn stalled_body(server: &TcpListener, policy: &Policy) -> io::Result<()> {
    let url = format!("http://{}/list", server.local_addr()?);
    let approved_private_url = policy.private.get(&url).map(String::as_str);
    let deadline = Instant::now() + Duration::from_millis(300);
    let download = fetch_dependency(
        None,
        &url,
        DependencyRoute::Direct {
            approved_private_url,
        },
        deadline,
        &policy.ranges,
        1024,
    );
    let receive = async {
        let mut reader = BufReader::new(server.accept().await?.0);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert!(request.len() < 4096 && reader.read_line(&mut request).await? > 0);
        }
        assert!(request.starts_with("GET /list HTTP/1.1\r\n"));
        let mut stream = reader.into_inner();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n{")
            .await?;
        assert!(Instant::now() < deadline);
        // Keep the body incomplete until the downloader closes its end.
        assert_eq!(stream.read(&mut [0]).await?, 0);
        io::Result::Ok(())
    };
    let ((result, finished), sent) = timeout(Duration::from_secs(3), async {
        tokio::join!(async { (download.await, Instant::now()) }, receive)
    })
    .await
    .map_err(|_elapsed| io::ErrorKind::TimedOut)?;
    sent?;
    // Both the body reader and outer request enforce the same deadline.
    assert!(matches!(
        result,
        Err(DependencyError::Deadline | DependencyError::Transport)
    ));
    assert!(finished >= deadline);
    Ok(())
}

pub(super) async fn exercise(
    server: &TcpListener,
    policy: &Policy,
    previous: &Candidate,
    refresh: impl Future<Output = Result<Snapshot, Issue>>,
) -> Result<Snapshot, Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let forbidden = TcpListener::bind("127.0.0.1:0").await?;
    let port = forbidden.local_addr()?.port();
    let mut core = switch_fixture(home.path(), port, false, port).await?;
    let mixed = core.last_proxy_endpoint().ok_or("proxy endpoint")?.port;
    let run = core.run_ref().ok_or("run")?;
    let child = core.process().ok_or("primary")?;
    let old = preserved_stream(mixed).await?;
    while_serving(mixed, "dependency-timeout", stalled_body(server, policy)).await??;
    assert!(child.bundled_current(run));
    let warm = while_serving(mixed, "dependency-cache", async {
        tokio::select! {
            biased;
            _connection = server.accept() => panic!("fresh cache refetched the rule"),
            result = refresh => result,
        }
    })
    .await?
    .map_err(|e| format!("warm {e:?}"))?;
    assert!(Arc::ptr_eq(&warm.render.effective, &previous.effective()));
    assert_eq!(warm.rules.0.len(), 1);
    assert!(warm.rules.0.values().all(|item| !item.stale));
    prove_stream(old).await?;
    assert_eq!(core.run_ref(), Some(run));
    assert!(child.bundled_current(run));
    for listener in [server, &forbidden] {
        assert!(timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err());
    }
    core.take_process().ok_or("primary")?.terminate()?;
    Ok(warm)
}
