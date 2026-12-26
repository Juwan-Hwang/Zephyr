//! Retry a subscription through an exclusive authenticated diagnostic route.
//! Never mutate GLOBAL, user groups or the running mode, even on cancellation.
use super::{
    finish_download, global_sample, lock_mode_for_overlay, mihomo_base_api,
    select_global_candidate, set_mihomo_proxy_group_at, subscription_headers, AppHandle,
    CoreController, CoreState, DownloadStreamError as Error, GlobalRoute, GroupSwitchFailure,
    RunRef,
};
use crate::{
    core_manager::core::{
        fetch_util::{self, verified},
        ProxyScheme,
    },
    speed_test::{speed_test_ready_generation, PRIVATE_ROUTE, SPEED_TEST_GROUP},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use http_body_util::Empty;
use hyper::{body::Bytes, client::conn::http1, header, HeaderMap, Request};
use hyper_util::rt::TokioIo;
use tauri::Manager as _;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{timeout_at, Instant},
};
use tokio_rustls::rustls::pki_types::ServerName;
use url::{Position, Url};
use zephyr_core::config::FakeIpRanges;

type Download = (Vec<u8>, String, String, Option<String>);

fn unavailable() -> Error {
    Error::Transport("Proxy: private subscription route unavailable or changed".to_owned())
}

struct Route {
    controller: CoreController,
    generation: u64,
    leaf: String,
    pending: bool,
}

impl Drop for Route {
    fn drop(&mut self) {
        // Cancellation can race a dispatched PUT. A later request must not
        // assume the readback of its own selection excludes a late write.
        if self.pending {
            let state = self.controller.app.state::<CoreState>();
            let mut core = crate::backend_event::lock_best_effort(&state.0);
            if core.run_ref() == Some(self.controller.run) {
                core.set_speed_test_listener(None);
            }
        }
    }
}

impl Route {
    fn current(&self) -> bool {
        let Some(speed) = &self.controller.text.speed else {
            return false;
        };
        let proof = speed.proof();
        self.controller.current()
            && speed_test_ready_generation().ok() == Some(self.generation)
            && self
                .controller
                .app
                .state::<CoreState>()
                .0
                .lock()
                .is_ok_and(|core| {
                    core.run_ref() == Some(self.controller.run)
                        && core.speed_test_group_owned() == Some(true)
                        && core.speed_test_listener().is_some_and(|listener| {
                            listener.port == proof.port
                                && listener.auth.as_ref().is_some_and(|(user, pass)| {
                                    user == proof.username && pass == proof.password
                                })
                        })
                })
    }

    async fn sample(&self) -> Option<(String, GlobalRoute)> {
        let (bytes, choices) = global_sample(&self.controller).await?;
        let mut body: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let proxies = body.get_mut("proxies")?.as_object_mut()?;
        // Never let a previous diagnostic selection influence the candidate.
        proxies.remove(SPEED_TEST_GROUP)?;
        let (candidate, _) = select_global_candidate(proxies)?;
        let (leaf, state) = choices.private_route(SPEED_TEST_GROUP, &candidate)?;
        self.current().then(|| (leaf.to_owned(), state))
    }

    async fn prepare(app: &AppHandle, run: RunRef, ranges: &FakeIpRanges) -> Option<Self> {
        let controller = mihomo_base_api(app)?;
        if controller.run != run
            || !app.state::<CoreState>().0.lock().is_ok_and(|core| {
                core.applied().is_some_and(|config| {
                    config.run == run && config.dns.ranges.as_ref() == Some(ranges)
                })
            })
        {
            return None;
        }
        let text = std::sync::Arc::clone(&controller.text);
        tokio::task::spawn_blocking(move || {
            text.speed
                .as_ref()?
                .proof()
                .isolated(text.delivered())
                .then_some(())
        })
        .await
        .ok()??;
        let mut route = Self {
            controller,
            generation: speed_test_ready_generation().ok()?,
            leaf: String::new(),
            pending: false,
        };
        if !route.current() {
            return None;
        }
        let _mode = lock_mode_for_overlay(app).await.ok()?;
        let (leaf, state) = route.sample().await?;
        route.leaf = leaf;
        if state == GlobalRoute::Select {
            route.pending = true;
            let sent =
                set_mihomo_proxy_group_at(&route.controller, SPEED_TEST_GROUP, &route.leaf).await;
            route.pending = sent == Err(GroupSwitchFailure::Unconfirmed);
            sent.ok()?;
        }
        Some(route)
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    async fn connect(&self, deadline: Instant) -> Option<tokio::net::TcpStream> {
        let proof = self.controller.text.speed.as_ref()?.proof();
        self.controller.peer.connect(proof.port, deadline).await
    }

    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    async fn connect(&self, _deadline: Instant) -> Option<tokio::net::TcpStream> {
        None
    }

    async fn hop(
        &self,
        url: &Url,
        headers: &HeaderMap,
        original: &str,
        deadline: Instant,
    ) -> Result<Hop, Error> {
        let host = url.host_str().ok_or_else(unavailable)?;
        let port = url.port_or_known_default().ok_or_else(unavailable)?;
        let proof = self
            .controller
            .text
            .speed
            .as_ref()
            .ok_or_else(unavailable)?
            .proof();
        let auth = STANDARD.encode(format!("{}:{}", proof.username, proof.password));
        let header =
            header::HeaderValue::from_str(&format!("Basic {auth}")).map_err(|_e| unavailable())?;
        let stream = self.connect(deadline).await.ok_or_else(unavailable)?;
        if !matches!(self.sample().await, Some((leaf, GlobalRoute::Confirmed)) if leaf == self.leaf)
        {
            return Err(unavailable());
        }
        let socket = verified::tunnel(
            stream,
            ProxyScheme::Http,
            &format!("{host}:{port}"),
            Some(header),
        )
        .await
        .map_err(|_e| unavailable())?;
        let mut request = Request::get(&url[Position::BeforePath..Position::AfterQuery])
            .header(
                header::HOST,
                &url[Position::BeforeHost..Position::AfterPort],
            )
            .header(header::ACCEPT_ENCODING, "identity")
            .header(header::CONNECTION, "close")
            .body(Empty::<Bytes>::new())
            .map_err(|_e| unavailable())?;
        request.headers_mut().extend(headers.clone());
        if url.scheme() == "https" {
            let name = ServerName::try_from(host.trim_matches(['[', ']']).to_owned())
                .map_err(|_e| unavailable())?;
            let tls = verified::connector()
                .await
                .map_err(|_e| unavailable())?
                .connect(name, socket)
                .await
                .map_err(|_e| unavailable())?;
            self.exchange(tls, request, original, deadline).await
        } else {
            self.exchange(socket, request, original, deadline).await
        }
    }

    async fn exchange(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send,
        request: Request<Empty<Bytes>>,
        original: &str,
        deadline: Instant,
    ) -> Result<Hop, Error> {
        let (mut sender, connection) = http1::Builder::new()
            .max_buf_size(32 * 1024)
            .handshake(TokioIo::new(stream))
            .await
            .map_err(|_e| unavailable())?;
        let read = async {
            if !self.current() {
                return Err(unavailable());
            }
            let response = sender
                .send_request(request)
                .await
                .map_err(|_e| unavailable())?;
            let status = response.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(unavailable)?;
                return Ok(Hop::Redirect(location.to_owned()));
            }
            if status != hyper::StatusCode::OK {
                return Err(Error::Http(status, format!("Proxy: HTTP {status}")));
            }
            if response
                .headers()
                .get_all(header::CONTENT_ENCODING)
                .iter()
                .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
            {
                return Err(unavailable());
            }
            finish_download(
                response.map(reqwest::Body::wrap).into(),
                original,
                deadline.into_std(),
            )
            .await
            .map(Hop::Complete)
        };
        tokio::pin!(read);
        tokio::select! {
            body = &mut read => body,
            result = connection => { result.map_err(|_e| unavailable())?; read.await }
        }
    }
}

enum Hop {
    Redirect(String),
    Complete(Download),
}

pub(super) async fn download(
    app: &AppHandle,
    run: Option<RunRef>,
    original: &str,
    user_agent: Option<&str>,
    until: std::time::Instant,
    ranges: &FakeIpRanges,
) -> Result<Download, Error> {
    let deadline = Instant::from_std(until);
    timeout_at(deadline, async {
        let headers = subscription_headers(user_agent).map_err(Error::Transport)?;
        let mut url = Url::parse(original).map_err(|_e| unavailable())?;
        // The caller verified DNS before tier 2. Bind the same run and
        // ranges and repeat the public-target check before any selection.
        fetch_util::check_redirect_target(&url, None, ranges)
            .map_err(|_e| Error::Ssrf("Proxy: private destination blocked".to_owned()))?;
        let _lease = PRIVATE_ROUTE.try_write().map_err(|_busy| unavailable())?;
        let route = Route::prepare(app, run.ok_or_else(unavailable)?, ranges)
            .await
            .ok_or_else(unavailable)?;
        for _ in 0..=5 {
            if !route.current()
                || !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(unavailable());
            }
            let hop = route.hop(&url, &headers, original, deadline).await?;
            if !route.current() {
                return Err(unavailable());
            }
            match hop {
                Hop::Complete(data) => return Ok(data),
                Hop::Redirect(location) => {
                    let next = fetch_util::validate_redirect_hop(
                        url.as_str(),
                        &location,
                        true,
                        Some(app),
                        None,
                        deadline,
                        ranges,
                    )
                    .await
                    .map_err(|error| match error {
                        fetch_util::RedirectHopError::Ssrf(_) => {
                            Error::Ssrf("Proxy: unsafe redirect blocked".to_owned())
                        }
                        fetch_util::RedirectHopError::Transport(_) => unavailable(),
                    })?;
                    if url.scheme() == "https" && next.scheme() != "https" {
                        return Err(unavailable());
                    }
                    url = next;
                }
            }
        }
        Err(unavailable())
    })
    .await
    .map_err(|_elapsed| unavailable())?
}
