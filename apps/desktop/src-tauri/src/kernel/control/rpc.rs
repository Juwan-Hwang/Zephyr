//! Unary extension control over a private, process-verified Unix socket.
//! The UI cannot provide the socket, an RPC name, outbound tags or headers.
use super::ready::DispatchError;
use crate::kernel::supervisor::ManagedChild;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{body::Bytes, client::conn::http2, header, Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
    path::PathBuf,
};
use tokio::{
    net::UnixStream,
    time::{timeout_at, Instant},
};
use zephyr_kernel::xray::control::{acknowledged, stats_ready, Call, Group, Observation};

/// A new directory for every process, held from final render through exit.
/// Keep it separate from the read-only candidate and its sealed file list.
pub struct Endpoint {
    handle: File,
    directory: tempfile::TempDir,
    path: PathBuf,
}

impl Endpoint {
    pub fn reserve() -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("zk-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let handle = File::open(directory.path())?;
        let path = directory.path().join("api");
        let endpoint = Self {
            handle,
            directory,
            path,
        };
        if !endpoint.path.is_absolute()
            || endpoint.path.as_os_str().len() >= 104
            || endpoint.path.to_str().is_none()
            || !endpoint.vacant()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(endpoint)
    }

    /// Check the directory entry itself. A dangling symlink must not be
    /// interpreted as an unused name when the candidate is admitted.
    #[must_use]
    pub fn vacant(&self) -> bool {
        self.owner().is_some()
            && self
                .path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    }

    fn owner(&self) -> Option<u32> {
        let held = self.handle.metadata().ok()?;
        let actual = self.directory.path().symlink_metadata().ok()?;
        (actual.is_dir()
            && actual.mode() & 0o7777 == 0o700
            && actual.dev() == held.dev()
            && actual.ino() == held.ino())
        .then_some(actual.uid())
    }

    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    async fn connect(&self, child: &ManagedChild) -> Option<UnixStream> {
        let uid = self.owner()?;
        let owner = child.identity()?;
        let before = self.path.symlink_metadata().ok()?;
        if !before.file_type().is_socket() || before.uid() != uid || before.nlink() != 1 {
            return None;
        }
        let stream = UnixStream::connect(&self.path).await.ok()?;
        let peer = stream.peer_cred().ok()?;
        let after = self.path.symlink_metadata().ok()?;
        if peer.uid() != uid
            || u32::try_from(peer.pid()?).ok()? != owner.pid
            || self.owner()? != uid
            || after.dev() != before.dev()
            || after.ino() != before.ino()
            || child.try_wait().ok()?.is_some()
        {
            return None;
        }
        Some(stream)
    }
}

/// All calls in a mutation share one deadline and the same run authorization.
/// The caller serializes mutations and owns the lifecycle guard until readback.
pub struct Session<'a> {
    pub endpoint: &'a Endpoint,
    pub child: &'a ManagedChild,
    pub deadline: Instant,
    pub current: &'a (dyn Fn() -> bool + Sync),
}

impl Session<'_> {
    fn valid(&self) -> bool {
        Instant::now() < self.deadline
            && (self.current)()
            && matches!(self.child.try_wait(), Ok(None))
    }

    async fn call(&self, request: Call) -> Result<Bytes, DispatchError> {
        let mut dispatched = false;
        let reply = timeout_at(self.deadline, async {
            if !self.valid() {
                return None;
            }
            let socket = self.endpoint.connect(self.child).await?;
            let message = Request::post(format!("http://localhost{}", request.path()))
                .header(header::CONTENT_TYPE, "application/grpc")
                .header(header::TE, "trailers")
                .body(Full::new(Bytes::from(request.frame()?)))
                .ok()?;
            let (mut sender, connection) = http2::Builder::new(TokioExecutor::new())
                .max_header_list_size(16384)
                .handshake(TokioIo::new(socket))
                .await
                .ok()?;
            let read = async {
                sender.ready().await.ok()?;
                if !self.valid() {
                    return None;
                }
                dispatched = request.writes();
                let response = sender.send_request(message).await.ok()?;
                let headers = response.headers();
                if response.status() != StatusCode::OK
                    || headers.contains_key("grpc-status")
                    || headers.get(header::CONTENT_TYPE)? != "application/grpc"
                    || headers
                        .get("grpc-encoding")
                        .is_some_and(|s| s != "identity")
                {
                    return None;
                }
                let body = Limited::new(response.into_body(), Call::LIMIT + 5)
                    .collect()
                    .await
                    .ok()?;
                let mut statuses = body.trailers()?.get_all("grpc-status").iter();
                if statuses.next()? != "0" || statuses.next().is_some() || !self.valid() {
                    return None;
                }
                Some(body.to_bytes())
            };
            tokio::pin!(read);
            tokio::select! {
                reply = &mut read => reply,
                closed = connection => { closed.ok()?; read.await }
            }
        })
        .await
        .ok()
        .flatten();
        reply.ok_or(if dispatched {
            DispatchError::Unconfirmed
        } else {
            DispatchError::Unsent
        })
    }

    pub async fn ready(&self) -> bool {
        self.call(Call::stats())
            .await
            .is_ok_and(|bytes| stats_ready(&bytes))
    }

    pub async fn observe<'a>(&self, group: &'a Group) -> Option<Observation<'a>> {
        let handlers = self.call(Call::handlers()).await.ok()?;
        let info = self.call(group.read()).await.ok()?;
        group.observe(&handlers, &info)
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn automatic<'a>(
        &self,
        candidates: impl Iterator<Item = &'a Group>,
    ) -> Option<()> {
        let mut groups = candidates.peekable();
        if groups.peek().is_none() {
            return Some(());
        }
        let handlers = self.call(Call::handlers()).await.ok()?;
        for group in groups {
            let info = self.call(group.read()).await.ok()?;
            if group.observe(&handlers, &info)?.selected().is_some() {
                return None;
            }
        }
        Some(())
    }

    pub async fn select(
        &self,
        group: &Group,
        selection: Option<usize>,
    ) -> Result<(), DispatchError> {
        let old = self.observe(group).await.ok_or(DispatchError::Unsent)?;
        let request = old.change(selection).ok_or(DispatchError::Unsent)?;
        if old.selected() == selection {
            return Ok(());
        }
        let ack = self.call(request).await?;
        if !acknowledged(&ack)
            || self
                .observe(group)
                .await
                .is_none_or(|live| live.selected() != selection)
        {
            return Err(DispatchError::Unconfirmed);
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::Path,
        process::{Command, Stdio},
        time::Duration,
    };
    use tokio::io::AsyncReadExt as _;
    use zephyr_kernel::{extension::pinned_plan, KernelKind};

    type Result = std::result::Result<(), Box<dyn std::error::Error>>;

    fn session<'a>(endpoint: &'a Endpoint, child: &'a ManagedChild) -> Session<'a> {
        Session {
            endpoint,
            child,
            deadline: Instant::now() + Duration::from_secs(10),
            current: &|| true,
        }
    }

    #[test]
    fn unsafe_or_replaced_socket_directory_is_not_authorized() -> Result {
        let endpoint = Endpoint::reserve()?;
        let home = endpoint.directory.path();
        assert!(endpoint.vacant());
        std::os::unix::fs::symlink(home.join("missing"), endpoint.path())?;
        assert!(!endpoint.vacant());
        fs::remove_file(endpoint.path())?;
        fs::set_permissions(home, fs::Permissions::from_mode(0o750))?;
        assert_eq!(endpoint.owner(), None);
        fs::set_permissions(home, fs::Permissions::from_mode(0o700))?;
        assert!(endpoint.owner().is_some());
        fs::remove_dir(home)?;
        fs::create_dir(home)?;
        fs::set_permissions(home, fs::Permissions::from_mode(0o700))?;
        assert_eq!(endpoint.owner(), None);
        assert!(!endpoint.vacant());
        Ok(())
    }

    #[tokio::test]
    async fn foreign_peer_receives_no_http2_preface() -> Result {
        let endpoint = Endpoint::reserve()?;
        let listener = tokio::net::UnixListener::bind(endpoint.path())?;
        let child = ManagedChild::from(Command::new("/bin/sleep").arg("15").spawn()?);
        let client = session(&endpoint, &child);
        assert!(!client.ready().await);
        timeout_at(client.deadline, async {
            let (mut stream, _) = listener.accept().await?;
            assert_eq!(stream.read(&mut [0_u8; 1]).await?, 0);
            io::Result::Ok(())
        })
        .await??;
        child.terminate()?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned Xray archive"]
    async fn official_rpc_observes_and_resets_only_the_delivered_group() -> Result {
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let plan = pinned_plan(KernelKind::Xray)?;
        let name = plan.url.path().rsplit('/').next().ok_or("archive")?;
        let bytes = fs::read(Path::new(&releases).join(name))?;
        let root = tempfile::tempdir()?;
        let installed = zephyr_kernel_install::StagedBuild::pinned(root.path(), plan.kind, &bytes)?
            .install()?;
        let endpoint = Endpoint::reserve()?;
        let document = serde_json::json!({
            "log":{"loglevel":"none"},
            "api":{"tag":"api", "listen":endpoint.path(), "services":["StatsService","RoutingService","HandlerService"]},
            "stats": {},
            "outbounds":[{"tag":"deny","protocol":"blackhole"},{"tag":"node-a","protocol":"blackhole"},{"tag":"node-b","protocol":"blackhole"}],
            "routing":{"rules":[{"type":"field","network":"tcp,udp","balancerTag":"g"}],
                "balancers":[{"tag":"g","selector":["node-"],"strategy":{"type":"random"}}]}
        });
        let path = root.path().join("candidate.json");
        fs::write(&path, serde_json::to_vec(&document)?)?;
        installed.build.verify()?;
        let child = ManagedChild::from(
            Command::new(installed.build.executable())
                .current_dir(root.path())
                .env_clear()
                .args(["run", "-c"])
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
        let client = session(&endpoint, &child);
        while !client.ready().await {
            assert!(client.valid(), "local controller unavailable");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let handlers = ["node-a", "node-b", "deny"].map(String::from);
        let group = Group::checked(
            "g".into(),
            vec!["node-b".into(), "node-a".into()],
            handlers.clone().into_iter().collect(),
        )
        .ok_or("group")?;
        let wrong = Group::checked(
            "g".into(),
            vec!["deny".into(), "node-a".into()],
            handlers.into_iter().collect(),
        )
        .ok_or("wrong group")?;
        assert_eq!(
            client.observe(&group).await.ok_or("automatic")?.selected(),
            None
        );
        assert_eq!(
            client.select(&wrong, Some(0)).await,
            Err(DispatchError::Unsent)
        );
        assert_eq!(
            client.select(&group, Some(2)).await,
            Err(DispatchError::Unsent)
        );
        assert_eq!(client.select(&group, Some(0)).await, Ok(()));
        let retired = Session {
            current: &|| false,
            ..session(&endpoint, &child)
        };
        assert_eq!(
            retired.select(&group, None).await,
            Err(DispatchError::Unsent)
        );
        assert_eq!(
            client.observe(&group).await.ok_or("pinned")?.selected(),
            Some(0)
        );
        assert_eq!(client.select(&group, None).await, Ok(()));
        assert_eq!(
            client.observe(&group).await.ok_or("reset")?.selected(),
            None
        );
        child.terminate()?;
        Ok(())
    }
}
