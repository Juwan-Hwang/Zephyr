//! A blackholed GET can close before Xray writes its synthetic 503. CONNECT
//! acknowledges the inbound separately, so we can require that exact reply
//! and a clean close, then prove the same request works on the allowed port.
use std::{io, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const ESTABLISHED: &[u8] = b"HTTP/1.1 200 Connection established\r\n\r\n";

async fn tunnel(mixed: u16, destination: &TcpListener) -> io::Result<TcpStream> {
    let target = destination.local_addr()?;
    let mut client = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, mixed)).await?;
    let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\nbefore");
    client.write_all(request.as_bytes()).await?;
    let mut reply = [0; ESTABLISHED.len()];
    client.read_exact(&mut reply).await?;
    if reply != ESTABLISHED {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "CONNECT status"));
    }
    Ok(client)
}

async fn denied(mixed: u16, blocked: &TcpListener) -> io::Result<()> {
    let mut client = tunnel(mixed, blocked).await?;
    if client.read(&mut [0]).await? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected tunnel payload",
        ));
    }
    Ok(())
}

async fn control(mixed: u16, allowed: &TcpListener) -> io::Result<()> {
    let mut client = tunnel(mixed, allowed).await?;
    let (mut peer, _) = allowed.accept().await?;
    let mut marker = [0; 6];
    peer.read_exact(&mut marker).await?;
    assert_eq!(&marker, b"before");
    peer.write_all(b"ack").await?;
    client.read_exact(&mut marker[..3]).await?;
    assert_eq!(&marker[..3], b"ack");
    Ok(())
}

pub(super) async fn verify(
    mixed: u16,
    blocked: &TcpListener,
    allowed: &TcpListener,
) -> io::Result<()> {
    // Watch the forbidden destination through both requests and the final
    // quiet window. Neither a failed proxy nor an unexpected dial is a pass.
    tokio::select! {
        biased;
        arrival = blocked.accept() => {
            arrival?;
            Err(io::Error::other("forbidden CONNECT reached receiver"))
        }
        outcome = async {
            let result = timeout(Duration::from_secs(5), async {
                denied(mixed, blocked).await?;
                control(mixed, allowed).await.map_err(super::during("CONNECT control"))
            }).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            result?
        } => outcome,
    }
}

async fn reply(proxy: &TcpListener, target: &TcpListener, response: &[u8]) -> io::Result<()> {
    let (mut client, _) = proxy.accept().await?;
    let address = target.local_addr()?;
    let request = format!("CONNECT {address} HTTP/1.1\r\nHost: {address}\r\n\r\nbefore");
    let mut received = vec![0; request.len()];
    client.read_exact(&mut received).await?;
    assert_eq!(received, request.as_bytes());
    client.write_all(response).await
}

#[tokio::test]
async fn only_a_complete_connect_reply_followed_by_clean_eof_is_a_rejection() -> io::Result<()> {
    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let blocked = TcpListener::bind("127.0.0.1:0").await?;
    let mixed = proxy.local_addr()?.port();
    for response in [
        &b""[..],
        b"HTTP/1.1 200",
        b"HTTP/1.1 503 Service Unavailable\r\n\r\n",
        b"HTTP/1.1 200 Connection established\r\n\r\nX",
        ESTABLISHED,
    ] {
        let serve = reply(&proxy, &blocked, response);
        let (sent, result) = timeout(Duration::from_secs(5), async {
            tokio::join!(serve, denied(mixed, &blocked))
        })
        .await?;
        sent?;
        assert_eq!(result.is_ok(), response == ESTABLISHED);
    }
    Ok(())
}

#[tokio::test]
async fn forbidden_arrival_during_positive_control_is_still_a_failure() -> io::Result<()> {
    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let blocked = TcpListener::bind("127.0.0.1:0").await?;
    let allowed = TcpListener::bind("127.0.0.1:0").await?;
    let misroute = async {
        reply(&proxy, &blocked, ESTABLISHED).await?;
        reply(&proxy, &allowed, ESTABLISHED).await?;
        TcpStream::connect(blocked.local_addr()?).await
    };
    let check = verify(proxy.local_addr()?.port(), &blocked, &allowed);
    let (sent, outcome) = timeout(Duration::from_secs(6), async {
        tokio::join!(misroute, check)
    })
    .await?;
    drop(sent?);
    assert_eq!(
        outcome.unwrap_err().to_string(),
        "forbidden CONNECT reached receiver"
    );
    Ok(())
}
