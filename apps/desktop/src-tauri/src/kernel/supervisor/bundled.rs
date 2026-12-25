//! Leave an ordinary primary running throughout preparation. Only the host
//! holding its exact accepted generation may seal it as the stable fallback.
use super::{linux, PrimaryPeer};
use crate::{
    core_manager::CoreData,
    kernel::{control::ready, state::AcceptedText},
};
use std::{io, path::Path, sync::Arc};
use tokio::time::{timeout_at, Instant};
use zephyr_kernel::{
    control::{Fact, Mode, ProxyEndpoint, ProxyScheme, RuntimeFacts},
    ClashDialect, ClashRequest, Kernel,
};
use zephyr_kernel_install::recovery::{BundledLaunch, BundledSource, SealedSnapshot};

fn stale() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// Copy only small fields under the core mutex. The weak peer is not a
/// signal capability. It expires on reload, replacement or user stop.
pub struct Capture {
    peer: PrimaryPeer,
    network: u64,
    text: Arc<AcceptedText>,
    profile: String,
    args: Vec<String>,
    port: u16,
    secret: String,
    proxy: ProxyEndpoint,
}

impl Capture {
    #[must_use]
    pub fn read(core: &CoreData) -> Option<Self> {
        let applied = core.applied()?;
        if core.kernel() != Kernel::default().kind()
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
            profile: core
                .last_config_path()
                .filter(|p| !p.is_empty())?
                .to_owned(),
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
            launch,
        })
    }
}

pub struct Verified {
    capture: Capture,
    launch: BundledLaunch,
}

impl Verified {
    /// This path is restricted to ordinary non-TUN launches. A caller must
    /// additionally verify choices, host intent and ownership at admission.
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
            (peer.current()
                && capture.network == super::network::revision()
                && Instant::now() < deadline)
                .then_some(Observation {
                    verified: self,
                    facts,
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
            && core.last_config_path() == Some(saved.profile.as_str())
            && core.last_proxy_endpoint() == Some(saved.proxy)
            && core.last_custom_args() == Some(saved.args.as_slice())
            && saved.matches(&self.launch)
    }
}

pub struct Observation<'a> {
    verified: &'a Verified,
    pub facts: RuntimeFacts,
}

impl Observation<'_> {
    /// Caller supplies the independently captured profile and conditional
    /// host settings. Never read the mutable run file as the accepted base.
    pub fn seal(
        &self,
        original: &[u8],
        context: &[u8],
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<SealedSnapshot> {
        let launch = &self.verified.launch;
        let saved = &self.verified.capture;
        if !saved.matches(launch) {
            return Err(stale());
        }
        BundledSource {
            profile: &saved.profile,
            context,
            original,
            base: saved.text.base(),
            effective: saved.text.effective(),
            delivered: saved.text.delivered().as_bytes(),
        }
        .seal(launch, key, id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::supervisor::{ProcessOwner, Supervisor};
    use std::{fs, net::TcpListener, path::PathBuf, process::Stdio, time::Duration};
    use zephyr_kernel::Platform;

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
            "external-controller: 127.0.0.1:{port}\nsecret: fixture\nmixed-port: {}\nallow-lan: false\nmode: rule\nrules: ['MATCH,REJECT']\n",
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
        assert!(verified.observe(Mode::Direct, until).await.is_none());
        fs::write(&launch.paths().rendered, "mode: direct")?;
        let seal = || observation.seal(config.as_bytes(), b"intent", &[2; 32], [3; 16]);
        let _sealed = seal()?;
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
