//! Dependency retry on a process-verified socket. Each hop has a fresh
//! authorization and a public IP pin. The original authority is still used
//! for TLS and HTTP. No proxy URL, connection pool or detached IO task.
use super::super::ProxyScheme;
use super::{
    check_dependency_redirect, read_response, resolve_and_pin, validate_url_basic,
    DependencyError as Error, Purpose,
};
use http_body_util::Empty;
use hyper::{body::Bytes, client::conn::http1, header, Request, Uri};
use hyper_util::{
    client::legacy::connect::proxy::{SocksV5, Tunnel},
    rt::TokioIo,
};
use rustls_platform_verifier::BuilderVerifierExt as _;
use std::{future::Future, net::SocketAddr, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    time::{timeout_at, Instant},
};
use tokio_rustls::{
    rustls::{self, pki_types::ServerName},
    TlsConnector,
};
use tower::{service_fn, ServiceExt as _};
use url::{Position, Url};
use zephyr_core::config::FakeIpRanges;

enum Hop {
    Redirect(Url),
    Complete(Vec<u8>),
}

pub(crate) async fn download<F: Future<Output = Option<(TcpStream, ProxyScheme)>> + Send>(
    url: &str,
    ranges: &FakeIpRanges,
    deadline: Instant,
    max_bytes: u64,
    connect: impl Fn() -> F + Send + Sync,
    current: impl Fn() -> bool + Send + Sync,
) -> Result<Vec<u8>, Error> {
    timeout_at(deadline, async {
        let mut target = url.to_owned();
        for _ in 0..=5 {
            let (host, port, private) = validate_url_basic(&target).map_err(|_e| Error::Policy)?;
            let parsed = Url::parse(&target).map_err(|_e| Error::Policy)?;
            if !current()
                || private
                || ranges.contains_host_literal(&host)
                || parsed.fragment().is_some()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(Error::Policy);
            }
            let pin = resolve_and_pin(&host, port, deadline, ranges).await?;
            let (stream, scheme) = connect().await.ok_or(Error::Policy)?;
            if !current() {
                return Err(Error::Policy);
            }
            let socket = tunnel(stream, scheme, pin).await?;
            let hop = if parsed.scheme() == "https" {
                let name = ServerName::try_from(host.trim_matches(['[', ']']).to_owned())
                    .map_err(|_e| Error::Policy)?;
                let tls = connector()
                    .await?
                    .connect(name, socket)
                    .await
                    .map_err(|_e| Error::Transport)?;
                exchange(tls, &parsed, deadline, max_bytes, &current).await?
            } else {
                exchange(socket, &parsed, deadline, max_bytes, &current).await?
            };
            if !current() {
                return Err(Error::Policy);
            }
            match hop {
                Hop::Complete(bytes) => return Ok(bytes),
                Hop::Redirect(next) => target = next.into(),
            }
        }
        Err(Error::Response)
    })
    .await
    .map_err(|_e| Error::Deadline)?
}

async fn connector() -> Result<TlsConnector, Error> {
    // Reading the system trust store can block. Never disable verification
    // or retry as cleartext when trust initialization fails.
    static TLS: tokio::sync::OnceCell<TlsConnector> = tokio::sync::OnceCell::const_new();
    TLS.get_or_try_init(|| async {
        tokio::task::spawn_blocking(|| {
            let config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map_err(|_e| Error::Transport)?
            .with_platform_verifier()
            .map_err(|_e| Error::Transport)?
            .with_no_client_auth();
            Ok(TlsConnector::from(Arc::new(config)))
        })
        .await
        .map_err(|_e| Error::Transport)?
    })
    .await
    .cloned()
}

async fn tunnel(
    stream: TcpStream,
    scheme: ProxyScheme,
    pin: SocketAddr,
) -> Result<TcpStream, Error> {
    let proxy = Uri::builder()
        .authority(
            stream
                .peer_addr()
                .map_err(|_e| Error::Transport)?
                .to_string(),
        )
        .build()
        .map_err(|_e| Error::Transport)?;
    let destination = Uri::builder()
        .authority(pin.to_string())
        .build()
        .map_err(|_e| Error::Policy)?;
    let mut verified = Some(TokioIo::new(stream));
    let once = service_fn(move |_: Uri| {
        std::future::ready(
            verified
                .take()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotConnected)),
        )
    });
    let connected = match scheme {
        ProxyScheme::Http => Tunnel::new(proxy, once)
            .oneshot(destination)
            .await
            .map_err(|_e| Error::Transport)?,
        ProxyScheme::Socks5h => SocksV5::new(proxy, once)
            .oneshot(destination)
            .await
            .map_err(|_e| Error::Transport)?,
    };
    Ok(connected.into_inner())
}

async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send,
    url: &Url,
    deadline: Instant,
    max_bytes: u64,
    current: &(impl Fn() -> bool + Sync),
) -> Result<Hop, Error> {
    let message = Request::get(&url[Position::BeforePath..])
        .header(
            header::HOST,
            &url[Position::BeforeHost..Position::AfterPort],
        )
        .header(header::ACCEPT_ENCODING, "identity")
        .header(
            header::USER_AGENT,
            concat!("Zephyr/", env!("CARGO_PKG_VERSION")),
        )
        .header(header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())
        .map_err(|_e| Error::Policy)?;
    let (mut sender, connection) = http1::Builder::new()
        .max_buf_size(32 * 1024)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|_e| Error::Transport)?;
    let read = async {
        if !current() {
            return Err(Error::Policy);
        }
        let response = sender
            .send_request(message)
            .await
            .map_err(|_e| Error::Transport)?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or(Error::Response)?;
            check_dependency_redirect(url, location, false)?;
            return url
                .join(location)
                .map(Hop::Redirect)
                .map_err(|_e| Error::Policy);
        }
        if response
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            return Err(Error::Response);
        }
        let bytes = read_response(
            response.map(reqwest::Body::wrap).into(),
            deadline,
            Purpose::Dependency(max_bytes),
        )
        .await?;
        if bytes.is_empty() {
            return Err(Error::Response);
        }
        Ok(Hop::Complete(bytes))
    };
    tokio::pin!(read);
    tokio::select! {
        body = &mut read => body,
        result = connection => {
            result.map_err(|_e| Error::Transport)?;
            read.await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    async fn headers(socket: &mut TcpStream) -> String {
        let mut data = Vec::new();
        while !data.ends_with(b"\r\n\r\n") {
            assert!(data.len() < 4096);
            data.push(socket.read_u8().await.unwrap());
        }
        String::from_utf8(data).unwrap()
    }

    async fn accept_http(listener: &TcpListener) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = headers(&mut socket).await;
        assert_eq!(
            request,
            "CONNECT 8.8.8.8:8080 HTTP/1.1\r\nHost: 8.8.8.8:8080\r\n\r\n"
        );
        socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        socket
    }

    async fn retry(addr: SocketAddr, current: &AtomicBool) -> Result<Vec<u8>, Error> {
        download(
            "http://8.8.8.8:8080/file?key=private",
            &FakeIpRanges::default(),
            Instant::now() + Duration::from_secs(3),
            3,
            || async { Some((TcpStream::connect(addr).await.ok()?, ProxyScheme::Http)) },
            || current.load(Ordering::SeqCst),
        )
        .await
    }

    #[tokio::test]
    async fn managed_dependency_reauthorizes_every_hop_and_limits_the_original_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let receiver = async {
            let mut first = accept_http(&listener).await;
            let request = headers(&mut first).await;
            assert!(request.starts_with("GET /file?key=private HTTP/1.1\r\n"));
            assert!(request.contains("\r\nhost: 8.8.8.8:8080\r\n"));
            first
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            let mut next = accept_http(&listener).await;
            let follow = headers(&mut next).await;
            assert!(follow.starts_with("GET /next HTTP/1.1\r\n"));
            assert!(!follow.contains("private"));
            next.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n\xff\x00a")
                .await
                .unwrap();
        };
        let active = AtomicBool::new(true);
        let (result, received) = tokio::join!(
            retry(listener.local_addr().unwrap(), &active),
            tokio::time::timeout(Duration::from_secs(4), receiver)
        );
        received.unwrap();
        assert_eq!(result, Ok(vec![255, 0, 97]));
    }

    #[tokio::test]
    async fn managed_dependency_rejects_redirect_partial_overflow_and_stale_generation() {
        for (response, stale, expected) in [
            (
                "302 Found\r\nLocation: http://127.0.0.1/\r\n\r\n",
                false,
                Error::Policy,
            ),
            (
                "302 Found\r\nLocation: http://198.18.0.2/\r\n\r\n",
                false,
                Error::Policy,
            ),
            (
                "206 Partial Content\r\nContent-Length: 2\r\n\r\nab",
                false,
                Error::Response,
            ),
            (
                "200 OK\r\nContent-Length: 4\r\n\r\n",
                false,
                Error::SizeLimit,
            ),
            (
                "200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n0\r\n\r\n",
                false,
                Error::SizeLimit,
            ),
            ("200 OK\r\nContent-Length: 2\r\n\r\nab", true, Error::Policy),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let active = AtomicBool::new(true);
            let receiver = async {
                let mut stream = accept_http(&listener).await;
                headers(&mut stream).await;
                active.store(!stale, Ordering::SeqCst);
                stream
                    .write_all(format!("HTTP/1.1 {response}").as_bytes())
                    .await
                    .unwrap();
                assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
            };
            let (result, received) = tokio::join!(
                retry(listener.local_addr().unwrap(), &active),
                tokio::time::timeout(Duration::from_secs(4), receiver)
            );
            received.unwrap();
            assert_eq!(result, Err(expected));
        }
    }

    #[tokio::test]
    async fn socks_receives_an_ipv6_literal_while_origin_gets_original_hostname() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let addr: SocketAddr = "[2001:db8::1]:8080".parse().unwrap();
        let transfer = async {
            let tunnelled = tunnel(client, ProxyScheme::Socks5h, addr).await.unwrap();
            let origin = Url::parse("http://rules.invalid:8080/list").unwrap();
            exchange(
                tunnelled,
                &origin,
                Instant::now() + Duration::from_secs(2),
                5,
                &|| true,
            )
            .await
            .unwrap()
        };
        let receiver = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut greeting = [0; 3];
            stream.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            stream.write_all(&[5, 0]).await.unwrap();
            let mut command = [0; 22];
            stream.read_exact(&mut command).await.unwrap();
            assert_eq!(
                command,
                [5, 1, 0, 4, 0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x1f, 0x90]
            );
            stream
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            assert!(headers(&mut stream)
                .await
                .contains("\r\nhost: rules.invalid:8080\r\n"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx")
                .await
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(transfer, receiver)
        })
        .await
        .unwrap();
        assert!(matches!(result,Hop::Complete(bytes) if bytes == b"x"));
    }
}
