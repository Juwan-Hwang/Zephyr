//! Leave an ordinary primary running throughout preparation. Only the host
//! holding its exact accepted generation may seal it as the stable fallback.
use super::{linux, PrimaryPeer};
use crate::{
    core_manager::CoreData,
    kernel::{
        control::ready,
        state::{AcceptedText, ProfileSource},
    },
};
use std::{collections::BTreeMap, io, path::Path, sync::Arc};
use tokio::time::{timeout_at, Instant};
use zephyr_kernel::{
    control::{Fact, Mode, ProxyEndpoint, ProxyScheme, RuntimeFacts},
    mihomo::Choices,
    recovery::Snapshot,
    ClashDialect, ClashRequest, Kernel,
};
use zephyr_kernel_install::{
    recovery::{BundledCheck, BundledImage, BundledLaunch, BundledSource, SealedSnapshot, Store},
    AdmissionFiles,
};

fn stale() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// Copy only small fields under the core mutex. The weak peer is not a
/// signal capability. It expires on reload, replacement or user stop.
pub struct Capture {
    peer: PrimaryPeer,
    network: u64,
    text: Arc<AcceptedText>,
    profile: Arc<ProfileSource>,
    args: Vec<String>,
    port: u16,
    secret: String,
    proxy: ProxyEndpoint,
}

impl Capture {
    #[must_use]
    pub fn read(core: &CoreData) -> Option<Self> {
        let applied = core.applied()?;
        let profile = applied.text.profile.as_ref()?;
        if core.kernel() != Kernel::default().kind()
            || profile.name.is_empty()
            || profile.original.is_empty()
            || core.last_config_path() != Some(profile.name.as_str())
            || core.runtime_reload_unconfirmed()
            || core.run_ref() != Some(applied.run)
            || core.last_secret().is_empty()
            || (core.dns_overlay_applied() && applied.text.dns_input.is_none())
        {
            return None;
        }
        Some(Self {
            peer: core.process()?.primary_peer(applied.run),
            network: super::network::revision(),
            text: Arc::clone(&applied.text),
            profile: Arc::clone(profile),
            args: core.last_custom_args()?.to_vec(),
            port: core.last_port().filter(|p| *p != 0)?,
            secret: core.last_secret().to_owned(),
            proxy: core.last_proxy_endpoint().filter(|p| p.port != 0)?,
        })
    }

    fn matches(&self, launch: &BundledLaunch) -> bool {
        let Some(child) = self.peer.process.upgrade() else {
            return false;
        };
        let owner = {
            let Ok(process) = child.try_lock() else {
                return false;
            };
            if process.checked.is_some()
                || process
                    .registration
                    .as_ref()
                    .is_none_or(|r| r.kind != launch.identity().kind)
            {
                return false;
            }
            process.identity
        };
        self.network == super::network::revision()
            && self.peer.current()
            && owner.is_some_and(|pid| linux::owns_launch(pid, launch.run()))
            && launch.confirm().is_ok()
            && self.peer.current()
    }

    /// Blocking build and process check on the worker, before any secret
    /// can be sent. The supplied paths must come from the desktop host.
    pub fn verify(
        self,
        home: &Path,
        exe: &Path,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Verified> {
        let launch = BundledLaunch::verify(home, exe, &self.args, active)?;
        if !active() || !self.matches(&launch) {
            return Err(stale());
        }
        Ok(Verified {
            capture: self,
            launch: Arc::new(launch),
        })
    }
}

pub struct Verified {
    capture: Capture,
    launch: Arc<BundledLaunch>,
}

impl Verified {
    async fn choices(&self, deadline: Instant) -> Option<Choices> {
        let saved = &self.capture;
        let current = || saved.network == super::network::revision();
        let read = |request: ClashRequest| async move {
            ready::read_primary(
                &saved.peer,
                saved.port,
                &saved.secret,
                &request,
                crate::core_manager::core::MAX_RESPONSE_SIZE,
                deadline,
                current,
            )
            .await
        };
        let proxies = read(ClashRequest::proxies()).await?;
        let providers = read(ClashRequest::proxy_providers()).await?;
        let text = Arc::clone(&saved.text);
        let choices = tokio::task::spawn_blocking(move || {
            Choices::read(text.delivered(), &proxies, &providers)
        })
        .await
        .ok()??;
        (current() && saved.peer.current()).then_some(choices)
    }

    /// This path is restricted to ordinary non-TUN launches. The host must
    /// recheck the observations, intent and ownership at admission.
    pub async fn observe(&self, mode: Mode, deadline: Instant) -> Option<Observation<'_>> {
        let capture = &self.capture;
        let peer = &capture.peer;
        if capture.network != super::network::revision() {
            return None;
        }
        timeout_at(deadline, async {
            let request = ClashRequest::get_configs();
            let settings = ready::read_primary(
                peer,
                capture.port,
                &capture.secret,
                &request,
                64 * 1024,
                deadline,
                || capture.network == super::network::revision(),
            )
            .await?;
            ready::reject_challenge(peer, capture.port, deadline).await?;
            let configs = serde_json::from_slice(&settings).ok()?;
            let mut facts = RuntimeFacts::UNKNOWN.read_configs(ClashDialect::Mihomo, &configs);
            if facts.mode != Fact::Kernel(mode)
                || facts.tun_enabled != Fact::Kernel(false)
                || facts.endpoint != Fact::Kernel(Some(capture.proxy))
            {
                return None;
            }
            let mut stream = peer.connect(capture.proxy.port, deadline).await?;
            match capture.proxy.scheme {
                ProxyScheme::Socks5h => ready::handshake(stream, ProxyScheme::Socks5h).await?,
                ProxyScheme::Http => {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    // The bundled HTTP adapter closes after the status line.
                    // No host or destination can trigger an outbound dial.
                    stream
                        .write_all(b"OPTIONS * HTTP/1.1\r\nConnection: close\r\n\r\n")
                        .await
                        .ok()?;
                    let expected = b"HTTP/1.1 400 Bad Request\r\n";
                    let mut response = [0; 26];
                    stream.read_exact(&mut response).await.ok()?;
                    if &response != expected {
                        return None;
                    }
                }
            }
            facts.endpoint = Fact::Observed(Some(capture.proxy));
            let choices = self.choices(deadline).await?;
            (peer.current()
                && capture.network == super::network::revision()
                && Instant::now() < deadline)
                .then_some(Observation {
                    verified: self,
                    facts,
                    choices,
                })
        })
        .await
        .ok()
        .flatten()
    }

    /// No profile re-read or content hash while holding lifecycle locks.
    #[must_use]
    pub fn current(&self, core: &CoreData) -> bool {
        let saved = &self.capture;
        core.run_ref() == Some(saved.peer.run)
            && core
                .applied()
                .is_some_and(|a| Arc::ptr_eq(&a.text, &saved.text))
            && core
                .process()
                .is_some_and(|p| saved.peer.process.ptr_eq(&Arc::downgrade(&p.0)))
            && core.last_port() == Some(saved.port)
            && core.last_secret() == saved.secret
            && core.last_config_path() == Some(saved.profile.name.as_str())
            && core.last_proxy_endpoint() == Some(saved.proxy)
            && core.last_custom_args() == Some(saved.args.as_slice())
            && saved.matches(&self.launch)
    }
}

pub struct Observation<'a> {
    verified: &'a Verified,
    facts: RuntimeFacts,
    choices: Choices,
}

impl Observation<'_> {
    /// Re-sample under mode ownership before irreversible handoff. A
    /// successful authorization at an earlier preview is insufficient.
    pub async fn reconfirm(&self, deadline: Instant) -> bool {
        let Fact::Kernel(mode) = self.facts.mode else {
            return false;
        };
        self.verified
            .observe(mode, deadline)
            .await
            .is_some_and(|fresh| fresh.facts == self.facts && fresh.choices == self.choices)
    }

    /// Only the profile that produced the accepted generation can be sealed.
    /// Independently compare it with the current disk source before handoff.
    pub fn prepare(
        &self,
        root: &Path,
        host: [u8; 32],
        dependencies: &BTreeMap<String, [u8; 32]>,
        key: &[u8; 32],
        id: [u8; 16],
        active: &dyn Fn() -> bool,
    ) -> io::Result<(Fallback, SealedSnapshot)> {
        let launch = &self.verified.launch;
        let saved = &self.verified.capture;
        if !active() || !saved.matches(launch) {
            return Err(stale());
        }
        let snapshot = Snapshot {
            id,
            run: saved.peer.run.durable().map_err(|_id| stale())?,
        };
        let bound = serde_json::to_vec(&(
            "zephyr/bundled-host/v1",
            snapshot,
            host,
            dependencies,
            self.facts,
            &self.choices,
        ))
        .map_err(|_error| stale())?;
        let source = BundledSource {
            profile: &saved.profile.name,
            context: &bound,
            original: saved.profile.original.as_bytes(),
            base: saved.text.base(),
            effective: saved.text.effective(),
            delivered: saved.text.delivered().as_bytes(),
        };
        let check = BundledCheck::prepare(root, Arc::clone(launch), &source, dependencies, active)?;
        let sealed = source.seal(launch, key, id)?;
        if !active() || !saved.matches(launch) {
            return Err(stale());
        }
        Ok((
            Fallback {
                snapshot,
                check,
                bound,
                profile: Arc::clone(&saved.profile),
            },
            sealed,
        ))
    }
}

/// The receipt is separate from the ciphertext consumed by reservation.
pub struct Fallback {
    snapshot: Snapshot,
    check: BundledCheck,
    bound: Vec<u8>,
    profile: Arc<ProfileSource>,
}

impl Fallback {
    #[must_use]
    pub const fn snapshot(&self) -> Snapshot {
        self.snapshot
    }

    /// Before stopping the old process, prove that the reserved image
    /// actually contains the delivery checked outside lifecycle locks.
    pub fn verify_reserved(&self, store: &Store, key: &[u8; 32]) -> io::Result<AdmissionFiles> {
        let files = store.hold_snapshot(self.snapshot.id)?;
        let image = BundledImage::open(store, key, self.snapshot.id)?;
        let source = image.replay(self.check.launch(), &self.profile.name, &self.bound)?;
        if source.original != self.profile.original.as_bytes()
            || source.delivered != self.check.delivered()
        {
            return Err(stale());
        }
        self.check.confirm()?;
        files.confirm()?;
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::supervisor::{ProcessOwner, Supervisor};
    use std::{fs, net::TcpListener, path::PathBuf, process::Stdio, time::Duration};
    use zephyr_kernel::Platform;

    async fn select(verified: &Verified, member: &str, until: Instant) -> io::Result<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let capture = &verified.capture;
        let mut stream = capture
            .peer
            .connect(capture.port, until)
            .await
            .ok_or_else(stale)?;
        let request = ClashRequest::select("Route", member);
        let body = request.body.as_ref().ok_or_else(stale)?.to_string();
        let message = format!("PUT {} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", request.path_and_query(), capture.secret, body.len());
        timeout_at(until, async {
            stream.write_all(message.as_bytes()).await?;
            let mut line = [0; 12];
            stream.read_exact(&mut line).await?;
            assert_eq!(&line, b"HTTP/1.1 204");
            Ok(())
        })
        .await
        .map_err(|_elapsed| io::ErrorKind::TimedOut)?
    }

    #[tokio::test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the official unpacked baseline"]
    async fn official_primary_requires_exact_accepted_generation() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let descriptor = Kernel::default().descriptor();
        let name = descriptor.primary_binary_name(Platform::current());
        let exe = home.join(name);
        let releases = PathBuf::from(std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or_else(stale)?);
        fs::copy(releases.join(descriptor.kind.id()), &exe)?;
        let launch = BundledLaunch::verify(home, &exe, &[], &|| true)?;
        let api = TcpListener::bind("127.0.0.1:0")?;
        let mixed = TcpListener::bind("127.0.0.1:0")?;
        let port = api.local_addr()?.port();
        let proxy = ProxyEndpoint::http(mixed.local_addr()?.port());
        let config = format!(
            "external-controller: 127.0.0.1:{port}\nsecret: fixture\nmixed-port: {}\nallow-lan: false\nmode: rule\nproxy-providers: {{P: {{type: inline, payload: [{{name: Local, type: http, server: 127.0.0.1, port: 1}}]}}}}\nproxy-groups: [{{name: Route, type: select, use: [P], proxies: [REJECT]}}]\nrules: ['MATCH,Route']\n",
            proxy.port
        );
        fs::write(&launch.paths().rendered, &config)?;
        let mut command = crate::kernel::launch::command(launch.run());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        drop((api, mixed));
        let child = Supervisor::spawn(command)?;
        let (supervisor, _events) = Supervisor::channel();
        let mut core = CoreData::new();
        core.set_started_at(Some(std::time::Instant::now()));
        supervisor.register(
            &child,
            ProcessOwner::primary(core.instance_revision()),
            Kernel::default(),
            None,
        );
        core.set_process(Some(child));
        core.set_last_secret("fixture".to_owned());
        core.set_last_custom_args(Some(Vec::new()));
        core.set_last_config_path(Some("sample".to_owned()));
        core.set_last_port(Some(port));
        core.set_last_proxy_endpoint(Some(proxy));
        core.set_confirmed_runtime_config(Some(config.clone()));
        assert!(Capture::read(&core).is_none());
        let mut text = AcceptedText::new(config.as_str());
        text.profile = Some(Arc::new(ProfileSource {
            name: "sample".to_owned(),
            original: "# preserved\r\nmode: rule\r\n".to_owned(),
        }));
        core.record_applied(
            Some(text),
            None,
            zephyr_kernel::RenderReport::default(),
            crate::kernel::state::EffectiveDns::default(),
        );
        core.set_last_config_path(Some("changed".to_owned()));
        assert!(Capture::read(&core).is_none());
        core.set_last_config_path(Some("sample".to_owned()));
        let verified = Capture::read(&core)
            .ok_or_else(stale)?
            .verify(home, &exe, &|| true)?;
        assert!(verified.current(&core));
        let until = Instant::now() + Duration::from_secs(15);
        let observation = loop {
            if let Some(sample) = verified.observe(Mode::Rule, until).await {
                break sample;
            }
            if Instant::now() >= until {
                return Err(io::ErrorKind::TimedOut.into());
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        };
        assert_eq!(observation.facts.endpoint, Fact::Observed(Some(proxy)));
        assert_eq!(observation.choices.selected("Route"), Some("REJECT"));
        assert!(observation.reconfirm(until).await);
        select(&verified, "Local", until).await?;
        assert!(!observation.reconfirm(until).await);
        let changed = verified
            .observe(Mode::Rule, until)
            .await
            .ok_or_else(stale)?;
        assert_eq!(changed.choices.selected("Route"), Some("Local"));
        select(&verified, "REJECT", until).await?;
        assert!(observation.reconfirm(until).await);
        assert!(verified.observe(Mode::Direct, until).await.is_none());
        fs::write(&launch.paths().rendered, "mode: direct")?;
        let staging = tempfile::tempdir()?;
        let seal = || {
            observation.prepare(
                staging.path(),
                [1; 32],
                &BTreeMap::new(),
                &[2; 32],
                [3; 16],
                &|| true,
            )
        };
        let (fallback, sealed) = seal()?;
        let mut store = Store::acquire(staging.path())?;
        let target = Snapshot {
            id: [4; 16],
            run: zephyr_kernel::recovery::Run {
                instance: fallback.snapshot().run.instance + 2,
                ..fallback.snapshot().run
            },
        };
        let change = zephyr_kernel::recovery::Change {
            operation: 1,
            target,
        };
        let next = SealedSnapshot::seal(&[2; 32], target.id, vec![1])?;
        store.reserve(
            &store.read()?,
            change,
            Some(fallback.snapshot()),
            &[sealed, next],
        )?;
        assert!(fallback.verify_reserved(&store, &[1; 32]).is_err());
        let files = fallback.verify_reserved(&store, &[2; 32])?;
        files.confirm()?;
        assert_eq!(
            fs::read_to_string(&launch.paths().rendered)?,
            "mode: direct"
        );
        core.set_last_custom_args(Some(vec!["-m".to_owned()]));
        assert!(!verified.current(&core));
        core.set_last_custom_args(Some(Vec::new()));
        core.set_confirmed_runtime_config(Some(config.clone()));
        assert!(!verified.current(&core));
        assert!(seal().is_err());
        assert!(verified.observe(Mode::Rule, until).await.is_none());
        core.take_process().ok_or_else(stale)?.terminate()
    }
}
