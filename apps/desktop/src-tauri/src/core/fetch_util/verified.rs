//! Download only over a single socket already attributed to the primary.
use super::{super::ProxyScheme, DependencyError as Error};
use hyper::{header::HeaderValue, Uri};
use hyper_util::{
    client::legacy::connect::proxy::{SocksV5, Tunnel},
    rt::TokioIo,
};
use rustls_platform_verifier::BuilderVerifierExt as _;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_rustls::{rustls, TlsConnector};
use tower::{service_fn, ServiceExt as _};

pub(in crate::core_manager::core) async fn connector() -> Result<TlsConnector, Error> {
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

pub(in crate::core_manager::core) async fn tunnel(
    stream: TcpStream,
    scheme: ProxyScheme,
    authority: &str,
    auth: Option<HeaderValue>,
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
        .authority(authority)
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
        ProxyScheme::Http => {
            let tunnel = Tunnel::new(proxy, once);
            let configured = match auth {
                Some(header) => tunnel.with_auth(header),
                None => tunnel,
            };
            configured
                .oneshot(destination)
                .await
                .map_err(|_e| Error::Transport)?
        }
        ProxyScheme::Socks5h if auth.is_some() => return Err(Error::Policy),
        ProxyScheme::Socks5h => SocksV5::new(proxy, once)
            .oneshot(destination)
            .await
            .map_err(|_e| Error::Transport)?,
    };
    Ok(connected.into_inner())
}
