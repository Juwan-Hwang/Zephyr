//! Local readiness and guarded restoration. Keep the original TCP connection after
//! peer verification. No DNS, environment proxy, redirects or pooled sockets.
use crate::kernel::supervisor::ManagedChild;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{body::Bytes, client::conn::http1, header, Request, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    time::{timeout_at, Instant},
};
use zephyr_kernel::{
    control::{Fact, ProxyEndpoint, ProxyScheme, RuntimeFacts},
    managed::AuditedConfig,
    ClashDialect, ClashRequest, HttpMethod,
};

// Keep control response bytes private. Do not propagate a transport error
// containing request headers or a body containing user-defined names.
pub(in crate::kernel) async fn get(
    stream: TcpStream,
    secret: &str,
    request: &ClashRequest,
    status: StatusCode,
    limit: usize,
    current: impl Fn() -> bool + Send + Sync,
) -> Option<Bytes> {
    if request.method != HttpMethod::Get || request.body.is_some() {
        return None;
    }
    exchange(stream, secret, request, status, limit, current).await
}

async fn exchange(
    stream: TcpStream,
    secret: &str,
    request: &ClashRequest,
    status: StatusCode,
    limit: usize,
    current: impl Fn() -> bool + Send + Sync,
) -> Option<Bytes> {
    let (_, bytes) = submit(stream, secret, request, Some(status), limit, current).await?;
    Some(bytes)
}

/// An interactive operation may distinguish an explicit rejection from a
/// lost acknowledgement. Never expose the request, reply or transport error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchError {
    Unsent,
    Unconfirmed,
}

pub(crate) async fn interactive(
    peer: &crate::kernel::supervisor::PrimaryPeer,
    port: u16,
    secret: &str,
    request: &ClashRequest,
    limit: usize,
    deadline: Instant,
    active: impl Fn() -> bool + Send + Sync,
) -> Result<(StatusCode, Bytes), DispatchError> {
    use std::sync::atomic::{AtomicBool, Ordering};
    if secret.is_empty() || !active() || !peer.current() {
        return Err(DispatchError::Unsent);
    }
    let sent = AtomicBool::new(false);
    timeout_at(deadline, async {
        let stream = peer.connect(port, deadline).await?;
        #[cfg(target_os = "macos")]
        if !peer.attested().await {
            return None;
        }
        let current = || active() && peer.current() && Instant::now() < deadline;
        let result = submit(stream, secret, request, None, limit, || {
            if !current() {
                return false;
            }
            sent.store(true, Ordering::Relaxed);
            true
        })
        .await?;
        #[cfg(target_os = "macos")]
        if !peer.attested().await {
            return None;
        }
        current().then_some(result)
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| {
        if sent.load(Ordering::Relaxed) {
            DispatchError::Unconfirmed
        } else {
            DispatchError::Unsent
        }
    })
}

async fn submit(
    stream: TcpStream,
    secret: &str,
    request: &ClashRequest,
    expected: Option<StatusCode>,
    limit: usize,
    current: impl Fn() -> bool + Send + Sync,
) -> Option<(StatusCode, Bytes)> {
    let host = stream.peer_addr().ok()?;
    let mut bearer = header::HeaderValue::from_str(&format!("Bearer {secret}")).ok()?;
    bearer.set_sensitive(true);
    let mut builder = Request::builder()
        .method(request.method.as_str())
        .uri(request.path_and_query())
        .header(header::HOST, host.to_string())
        .header(header::CONNECTION, "close")
        .header(header::AUTHORIZATION, bearer);
    let body = if let Some(value) = &request.body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Bytes::from(serde_json::to_vec(value).ok()?)
    } else {
        Bytes::new()
    };
    let message = builder.body(Full::new(body)).ok()?;
    let (mut sender, connection) = http1::Builder::new()
        .max_buf_size(32 * 1024)
        .handshake(TokioIo::new(stream))
        .await
        .ok()?;
    let read = async {
        if !current() {
            return None;
        }
        let response = sender.send_request(message).await.ok()?;
        let status = response.status();
        if expected.is_some_and(|code| code != status) {
            return None;
        }
        let body = Limited::new(response.into_body(), limit)
            .collect()
            .await
            .ok()?
            .to_bytes();
        Some((status, body))
    };
    // Poll both halves in this future. Cancellation drops the verified socket
    // even while waiting for a response from a stalled controller.
    tokio::pin!(read);
    tokio::select! {
        body = &mut read => body,
        result = connection => {
            result.ok()?;
            read.await
        }
    }
}

/// Called only between two observations of the privileged launch record.
/// Both authentication challenges must use their own verified server socket.
#[cfg(target_os = "macos")]
pub(crate) async fn root_health(
    owner: Option<crate::kernel::supervisor::OwnedPid>,
    port: u16,
    secret: &str,
    timeout: std::time::Duration,
) -> bool {
    let Some(owner) = owner else {
        return false;
    };
    let until = Instant::now() + timeout;
    health(
        secret,
        until,
        || owner.connect_loopback(port, until),
        || owner.current_root(),
    )
    .await
    .is_some()
}

/// Only the original child handle can authorize the controller challenges
/// and the destination-free proxy handshake before publication.
pub(crate) async fn child_health(
    child: &ManagedChild,
    port: u16,
    secret: &str,
    proxy: Option<ProxyEndpoint>,
    timeout: std::time::Duration,
) -> bool {
    let until = Instant::now() + timeout;
    let current = || matches!(child.try_wait(), Ok(None));
    timeout_at(until, async {
        let (facts, authentication) = health(
            secret,
            until,
            || child.connect_loopback(port, until),
            current,
        )
        .await?;
        if facts.endpoint != Fact::Kernel(proxy) {
            return None;
        }
        if let Some(endpoint) = proxy {
            bundled_handshake(
                child.connect_loopback(endpoint.port, until).await?,
                endpoint.scheme,
                authentication,
            )
            .await?;
        }
        (current() && Instant::now() < until).then_some(())
    })
    .await
    .is_ok_and(|result| result.is_some())
}

pub(crate) async fn bundled_handshake(
    mut stream: TcpStream,
    scheme: ProxyScheme,
    authentication: bool,
) -> Option<()> {
    const CHALLENGE: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\n";
    if scheme == ProxyScheme::Socks5h {
        if !authentication {
            return handshake(stream, scheme).await;
        }
        // Offer both methods. Loopback may be exempt from authentication.
        stream.write_all(&[5, 2, 0, 2]).await.ok()?;
        let mut response = [0; 2];
        stream.read_exact(&mut response).await.ok()?;
        return matches!(response, [5, 0 | 2]).then_some(());
    }
    // Read just the status line. No host or destination can trigger an
    // outbound dial or start the helper.
    stream
        .write_all(b"OPTIONS * HTTP/1.1\r\nConnection: close\r\n\r\n")
        .await
        .ok()?;
    let expected = b"HTTP/1.1 400 Bad Request\r\n";
    let mut response = [0; CHALLENGE.len()];
    let (first, rest) = response.split_at_mut(expected.len());
    stream.read_exact(first).await.ok()?;
    if first == expected {
        return Some(());
    }
    if !authentication || !CHALLENGE.starts_with(first) {
        return None;
    }
    stream.read_exact(rest).await.ok()?;
    (response.as_slice() == CHALLENGE).then_some(())
}

pub(crate) fn bundled_facts(configs: &serde_json::Value) -> (RuntimeFacts, bool) {
    let authentication = configs
        .get("authentication")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|users| !users.is_empty());
    (
        RuntimeFacts::UNKNOWN.read_configs(ClashDialect::Mihomo, configs),
        authentication,
    )
}

pub(in crate::kernel) async fn health<F: std::future::Future<Output = Option<TcpStream>> + Send>(
    secret: &str,
    until: Instant,
    connect: impl Fn() -> F + Send + Sync,
    current: impl Fn() -> bool + Send + Sync,
) -> Option<(RuntimeFacts, bool)> {
    let live = || current() && Instant::now() < until;
    if secret.is_empty() || !live() {
        return None;
    }
    timeout_at(until, async {
        let request = ClashRequest::get_configs();
        let bytes = get(
            connect().await?,
            secret,
            &request,
            StatusCode::OK,
            64 * 1024,
            live,
        )
        .await?;
        get(
            connect().await?,
            "invalid-challenge",
            &request,
            StatusCode::UNAUTHORIZED,
            4096,
            live,
        )
        .await?;
        let configs = serde_json::from_slice(&bytes).ok()?;
        (live() && zephyr_kernel::mihomo::initial_routes_loaded(&configs))
            .then(|| bundled_facts(&configs))
    })
    .await
    .ok()
    .flatten()
}

/// Preview is optional. Do not fall back to a port-only request if this
/// endpoint, operation or primary generation can no longer be verified.
#[cfg(target_os = "linux")]
pub(crate) async fn selectors(
    peer: &crate::kernel::supervisor::PrimaryPeer,
    port: u16,
    secret: &str,
    active: impl Fn() -> bool + Send + Sync,
) -> Option<Bytes> {
    read_primary(
        peer,
        port,
        secret,
        &ClashRequest::proxies(),
        crate::core_manager::core::MAX_RESPONSE_SIZE,
        Instant::now() + std::time::Duration::from_secs(2),
        active,
    )
    .await
}

#[cfg(target_os = "linux")]
pub(crate) async fn read_primary(
    peer: &crate::kernel::supervisor::PrimaryPeer,
    port: u16,
    secret: &str,
    request: &ClashRequest,
    limit: usize,
    deadline: Instant,
    active: impl Fn() -> bool + Send + Sync,
) -> Option<Bytes> {
    timeout_at(deadline, async {
        let stream = peer.connect(port, deadline).await?;
        let current = || active() && peer.current();
        let body = get(stream, secret, request, StatusCode::OK, limit, current).await?;
        current().then_some(body)
    })
    .await
    .ok()
    .flatten()
}

/// An acknowledgement alone cannot prove that the selection took effect.
/// Re-read all groups and the mode before publishing the replacement.
#[cfg(target_os = "linux")]
pub(crate) async fn write_primary(
    peer: &crate::kernel::supervisor::PrimaryPeer,
    port: u16,
    secret: &str,
    request: &ClashRequest,
    deadline: Instant,
    active: impl Fn() -> bool + Send + Sync,
) -> Option<()> {
    if request.method == HttpMethod::Get || !active() {
        return None;
    }
    timeout_at(deadline, async {
        let stream = peer.connect(port, deadline).await?;
        let current = || active() && peer.current() && Instant::now() < deadline;
        exchange(stream, secret, request, StatusCode::NO_CONTENT, 0, current).await?;
        current().then_some(())
    })
    .await
    .ok()
    .flatten()
}

#[cfg(target_os = "linux")]
pub(crate) async fn reject_challenge(
    peer: &crate::kernel::supervisor::PrimaryPeer,
    port: u16,
    deadline: Instant,
) -> Option<()> {
    let stream = peer.connect(port, deadline).await?;
    get(
        stream,
        "invalid-challenge",
        &ClashRequest::get_configs(),
        StatusCode::UNAUTHORIZED,
        4096,
        || peer.current(),
    )
    .await?;
    peer.current().then_some(())
}

// Neither exchange supplies a destination. Only accept the pinned build's
// local protocol response after verifying the serving process.
pub(crate) async fn handshake(mut stream: TcpStream, scheme: ProxyScheme) -> Option<()> {
    let (request, expected): (&[u8], &[u8]) = match scheme {
        ProxyScheme::Socks5h => (b"\x05\x01\x00", b"\x05\x00"),
        ProxyScheme::Http => (
            b"OPTIONS * HTTP/1.1\r\nConnection: close\r\n\r\n",
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 12\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBad Request\n",
        ),
    };
    stream.write_all(request).await.ok()?;
    let mut response = vec![0; expected.len()];
    stream.read_exact(&mut response).await.ok()?;
    (response == expected).then_some(())
}

/// A signal must invalidate the previous generation's credential on the
/// same controller. A new process must reject an invalid challenge too.
#[derive(Clone, Copy)]
pub enum Start<'a> {
    Spawn,
    Signal {
        previous: &'a AuditedConfig,
    },
    /// Already published: manual choices may differ from the launch defaults.
    Resume,
}

/// Sample one generation, without publishing it. A missing sample is
/// inconclusive. The lifecycle owner must still verify TUN state, the
/// operation and the child handle at commit time.
pub async fn initial(
    child: &ManagedChild,
    config: &AuditedConfig,
    start: Start<'_>,
    deadline: Instant,
) -> Option<RuntimeFacts> {
    let host = config.host()?;
    let port = host.controller_port;
    let reject = match start {
        Start::Spawn | Start::Resume => "invalid-challenge",
        Start::Signal { previous } => {
            let old = previous.host()?;
            if old.controller_port != port || old.secret == host.secret {
                return None;
            }
            old.secret
        }
    };
    timeout_at(deadline, async {
        let request = ClashRequest::get_configs();
        let settings = get(
            child.connect_loopback(port, deadline).await?,
            host.secret,
            &request,
            StatusCode::OK,
            64 * 1024,
            || true,
        )
        .await?;
        get(
            child.connect_loopback(port, deadline).await?,
            reject,
            &request,
            StatusCode::UNAUTHORIZED,
            4096,
            || true,
        )
        .await?;
        let configs = serde_json::from_slice(&settings).ok()?;
        let policy = config.modes();
        if !policy.confirmed(policy.initial(), &configs) {
            return None;
        }
        let mut facts = config
            .expected_facts()
            .read_configs(ClashDialect::SingBox, &configs);
        if let Fact::Expected(Some(endpoint)) = facts.endpoint {
            handshake(
                child.connect_loopback(endpoint.port, deadline).await?,
                endpoint.scheme,
            )
            .await?;
            facts.endpoint = Fact::Observed(Some(endpoint));
        }
        let groups = get(
            child.connect_loopback(port, deadline).await?,
            host.secret,
            &ClashRequest::proxies(),
            StatusCode::OK,
            crate::core_manager::core::MAX_RESPONSE_SIZE,
            || true,
        )
        .await?;
        let confirmed = match start {
            Start::Resume => config.read_selections(&groups).is_ok(),
            Start::Spawn | Start::Signal { .. } => config.confirms_initial_groups(&groups),
        };
        (confirmed && Instant::now() < deadline).then_some(facts)
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io, net::Ipv4Addr, time::Duration};
    use tokio::net::TcpListener;

    async fn pair() -> io::Result<(TcpStream, TcpStream)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let client = TcpStream::connect(listener.local_addr()?).await?;
        let (peer, _) = listener.accept().await?;
        Ok((client, peer))
    }

    #[tokio::test]
    async fn only_the_requested_status_and_bounded_body_are_evidence() -> io::Result<()> {
        for (status, expected, limit, success) in [
            ("200 OK", StatusCode::OK, 2, true),
            ("200 OK", StatusCode::OK, 1, false),
            ("401 Unauthorized", StatusCode::UNAUTHORIZED, 2, true),
            ("403 Forbidden", StatusCode::UNAUTHORIZED, 2, false),
            ("200 OK", StatusCode::UNAUTHORIZED, 2, false),
            ("302 Found", StatusCode::OK, 2, false),
        ] {
            let (client, mut peer) = pair().await?;
            let server = async {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(peer.read_u8().await?);
                }
                let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                assert!(text.starts_with("get /configs http/1.1\r\n"));
                assert!(text.contains("\r\nauthorization: bearer sample\r\n"));
                peer.write_all(format!("HTTP/1.1 {status}\r\nLocation: /redirect\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{{\r\n1\r\n}}\r\n0\r\n\r\n").as_bytes()).await
            };
            let request = ClashRequest::get_configs();
            let (sent, body) = tokio::join!(
                server,
                get(client, "sample", &request, expected, limit, || true)
            );
            sent?;
            assert_eq!(body.as_deref(), success.then_some(b"{}".as_slice()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_retired_preview_cannot_send_even_on_an_open_connection() -> io::Result<()> {
        let (client, mut peer) = pair().await?;
        let response = get(
            client,
            "sample",
            &ClashRequest::proxies(),
            StatusCode::OK,
            64,
            || false,
        )
        .await;
        assert!(response.is_none());
        let mut bytes = Vec::new();
        assert_eq!(peer.read_to_end(&mut bytes).await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_read_or_retired_writer_cannot_submit_changes() -> io::Result<()> {
        for request in [
            ClashRequest::patch_mode("rule"),
            ClashRequest::select("group", "candidate"),
            ClashRequest::release_pin("group"),
        ] {
            let (client, mut peer) = pair().await?;
            assert!(get(client, "sample", &request, StatusCode::OK, 64, || true)
                .await
                .is_none());
            assert_eq!(peer.read_to_end(&mut Vec::new()).await?, 0);
            let (client, mut peer) = pair().await?;
            assert!(exchange(
                client,
                "sample",
                &request,
                StatusCode::NO_CONTENT,
                0,
                || false
            )
            .await
            .is_none());
            assert_eq!(peer.read_to_end(&mut Vec::new()).await?, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn bundled_challenge_needs_evidence_and_sends_no_credentials() -> io::Result<()> {
        for authentication in [false, true] {
            for (scheme, request, reply) in [
                (
                    ProxyScheme::Http,
                    b"OPTIONS * HTTP/1.1\r\nConnection: close\r\n\r\n".as_slice(),
                    b"HTTP/1.1 407 Proxy Authentication Required\r\n".as_slice(),
                ),
                (
                    ProxyScheme::Socks5h,
                    if authentication {
                        [5, 2, 0, 2].as_slice()
                    } else {
                        [5, 1, 0].as_slice()
                    },
                    &[5, 2],
                ),
            ] {
                let (client, mut peer) = pair().await?;
                let server = async {
                    let mut bytes = vec![0; request.len()];
                    peer.read_exact(&mut bytes).await?;
                    assert_eq!(bytes, request);
                    peer.write_all(reply).await?;
                    peer.read_to_end(&mut Vec::new()).await
                };
                let (extra, result) =
                    tokio::join!(server, bundled_handshake(client, scheme, authentication));
                assert_eq!(result.is_some(), authentication);
                if authentication {
                    assert_eq!(extra?, 0);
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn probes_never_submit_a_destination_or_accept_a_bare_socket() -> io::Result<()> {
        for (scheme, request, reply, valid) in [
            (
                ProxyScheme::Socks5h,
                b"\x05\x01\x00".as_slice(),
                b"\x05\x00".as_slice(),
                true,
            ),
            (ProxyScheme::Socks5h, b"\x05\x01\x00", b"\x05\x02", false),
            (
                ProxyScheme::Http,
                b"OPTIONS * HTTP/1.1\r\nConnection: close\r\n\r\n",
                b"HTTP/1.1 200 OK\r\n\r\n",
                false,
            ),
        ] {
            let (client, mut peer) = pair().await?;
            let server = async {
                let mut bytes = vec![0; request.len()];
                peer.read_exact(&mut bytes).await?;
                assert_eq!(bytes, request);
                peer.write_all(reply).await?;
                peer.shutdown().await?;
                let mut extra = Vec::new();
                peer.read_to_end(&mut extra).await
            };
            let (extra, result) = tokio::join!(server, handshake(client, scheme));
            assert_eq!(extra?, 0);
            assert_eq!(result.is_some(), valid);
        }
        let (client, _peer) = pair().await?;
        assert!(tokio::time::timeout(
            Duration::from_millis(50),
            handshake(client, ProxyScheme::Http)
        )
        .await
        .is_err());
        Ok(())
    }
}
