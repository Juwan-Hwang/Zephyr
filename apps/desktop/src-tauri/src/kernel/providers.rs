//! Scoped, read-only preparation. The source and the rendered config never
//! grant access to a local path, private URL or temporary global mode.
mod effective;
mod pool;
pub mod recovery;
mod render;
mod runtime;
mod session;
use crate::core_manager::core::fetch_util::{fetch_dependency, DependencyError, DependencyRoute};
pub use effective::{Effective, Launch, Retention, Running};
use futures_util::{stream, StreamExt as _};
pub use pool::Failure;
use pool::{Freshness, Loaded, Pool, PARALLEL};
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) use session::{download_ranges, ManagedProxy};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};
use zephyr_core::config::FakeIpRanges;
use zephyr_kernel::managed::{self, ProviderKey, ProviderPlan, ProviderSource, RuleKey};
use zephyr_kernel_install::{read_provider_file, CheckedConfig, ProbedBuild, ProviderFile};

const PROVIDER_BYTES: usize = 32 * 1024 * 1024;
const RULE_BYTES: usize = 128 * 1024 * 1024;

/// Eligibility of the delivered bytes only. The host still requires an
/// explicit grant, the pinned installation and a live service reservation.
pub(super) fn hosted_tun(config: &managed::AuditedConfig) -> Option<&managed::TunPlan> {
    config.private_tun().filter(|plan| {
        cfg!(any(windows, target_os = "macos"))
            && plan.strict_route
            && config.fake_ip_pool().is_none()
    })
}

/// Never pass this object over IPC. Grants are independent of subscription data.
pub struct Policy {
    profile: String,
    home: PathBuf,
    files: BTreeSet<String>,
    private: BTreeSet<String>,
    ranges: FakeIpRanges,
    local_only: bool,
    runtime: Option<runtime::Runtime>,
    scope: [u8; 32],
}

impl Policy {
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn local_fixture(home: PathBuf, file: String) -> Self {
        Self::new(
            "test".to_owned(),
            home,
            BTreeSet::from([file]),
            BTreeSet::new(),
            FakeIpRanges::default(),
        )
    }

    /// Bind the effective network policy and independently granted resources
    /// with explicit field boundaries. Never use a tag or URL as a filename.
    fn new(
        profile: String,
        home: PathBuf,
        files: BTreeSet<String>,
        private: BTreeSet<String>,
        ranges: FakeIpRanges,
    ) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"zephyr/dependency-scope/v2");
        for (address, prefix) in ranges.networks() {
            match address {
                std::net::IpAddr::V4(ip) => {
                    hash.update([4, prefix]);
                    hash.update(ip.octets());
                }
                std::net::IpAddr::V6(ip) => {
                    hash.update([6, prefix]);
                    hash.update(ip.octets());
                }
            }
        }
        let path = home.as_os_str().as_encoded_bytes();
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path);
        for grants in [&files, &private] {
            hash.update((grants.len() as u64).to_be_bytes());
            for item in grants {
                hash.update((item.len() as u64).to_be_bytes());
                hash.update(item.as_bytes());
            }
        }
        Self {
            profile,
            home,
            files,
            private,
            ranges,
            local_only: false,
            runtime: None,
            scope: hash.finalize().into(),
        }
    }

    fn validate(&self, key: &Key) -> Result<(), Failure> {
        let (profile, scope, detour) = match key {
            Key::Provider(k) => (&k.profile_id, k.scope, &k.detour),
            Key::Rule(k) => (&k.profile_id, k.scope, &k.detour),
        };
        if (self.local_only && key.file().is_none())
            || profile != &self.profile
            || scope != self.scope
            || !matches!(detour.as_deref(), None | Some("DIRECT"))
            || key.file().is_some_and(|file| !self.files.contains(file))
        {
            return Err(Failure::Policy);
        }
        Ok(())
    }

    async fn fetch(
        &self,
        key: &Key,
        permit: OwnedSemaphorePermit,
        max_bytes: u64,
    ) -> Result<Vec<u8>, Failure> {
        let url = match key {
            Key::Provider(k) => match &k.source {
                ProviderSource::File(path) => {
                    let home = self.home.clone();
                    let relative = path.clone();
                    let owner = Arc::new(());
                    let active = Arc::downgrade(&owner);
                    let result = tokio::task::spawn_blocking(move || {
                        let bytes =
                            read_provider_file(&home, &relative, PROVIDER_BYTES as u64, &|| {
                                active.strong_count() != 0
                            });
                        drop(permit);
                        bytes.map_err(|_e| Failure::File)
                    })
                    .await
                    .map_err(|_e| Failure::File)?;
                    drop(owner);
                    return result;
                }
                ProviderSource::Http(url) => url,
            },
            Key::Rule(k) => &k.url,
        };
        let approved_private_url = self.private.get(url).map(String::as_str);
        if let Some(runtime) = &self.runtime {
            super::prepared::native::startup::require_outbound(&runtime.app)
                .await
                .map_err(|_guard| Failure::Policy)?;
        }
        self.current()?;
        let fallback = self.runtime.as_ref().filter(|runtime| {
            runtime.running() && key.implicit_route() && approved_private_url.is_none()
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        let direct_deadline =
            fallback.map_or(deadline, |_| Instant::now() + Duration::from_secs(15));
        let direct = fetch_dependency(
            None,
            url,
            DependencyRoute::Direct {
                approved_private_url,
            },
            direct_deadline,
            &self.ranges,
            max_bytes,
        )
        .await;
        let result = match (direct, fallback) {
            (Err(DependencyError::Transport | DependencyError::Deadline), Some(runtime)) => {
                runtime
                    .retry(url, &self.ranges, deadline, max_bytes)
                    .await?
            }
            (other, _) => other,
        };
        drop(permit);
        self.current()?;
        result.map_err(|error| match error {
            DependencyError::Policy => Failure::Policy,
            DependencyError::SizeLimit => Failure::BodyLimit,
            DependencyError::Response => Failure::Invalid,
            DependencyError::Transport | DependencyError::Deadline => Failure::Offline,
        })
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Provider(ProviderKey),
    Rule(RuleKey),
}

impl Key {
    const fn implicit_route(&self) -> bool {
        match self {
            Self::Provider(k) => k.detour.is_none(),
            Self::Rule(k) => k.detour.is_none(),
        }
    }

    fn file(&self) -> Option<&str> {
        match self {
            Self::Provider(ProviderKey {
                source: ProviderSource::File(path),
                ..
            }) => Some(path),
            Self::Provider(_) | Self::Rule(_) => None,
        }
    }
}

#[derive(Default)]
pub struct Store {
    pool: Pool<Key>,
    cache: render::Cache,
}

struct Batch<K>(BTreeMap<K, Loaded>);

impl<K: Ord + Clone> Batch<K> {
    fn contents(&self) -> BTreeMap<K, Arc<[u8]>> {
        self.0
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(&v.sample.bytes)))
            .collect()
    }

    fn promote(&self, store: &Store, wrap: fn(K) -> Key) {
        for (k, item) in &self.0 {
            let key = wrap(k.clone());
            if !item.stale && key.file().is_none() {
                store.pool.remember(&key, &item.sample);
            }
        }
    }
}

impl Store {
    async fn batch<K: Ord + Clone + Send + Sync>(
        &self,
        policy: &Arc<Policy>,
        requests: &BTreeMap<K, managed::FetchPolicy>,
        wrap: fn(K) -> Key,
        limit: usize,
    ) -> Result<Batch<K>, Issue> {
        let mut jobs = Vec::with_capacity(requests.len());
        for (k, request) in requests {
            let key = wrap(k.clone());
            policy.validate(&key)?;
            jobs.push(async move {
                let duration = key.file().is_none().then_some(request.interval);
                let host_limit = limit.min(crate::core_manager::core::MAX_RESPONSE_SIZE) as u64;
                let max_bytes = request.max_bytes.min(host_limit);
                let scope = Arc::clone(policy);
                let source = key.clone();
                let item = self
                    .pool
                    .load(
                        &key,
                        policy.flight(),
                        duration,
                        max_bytes,
                        move |slot| async move { scope.fetch(&source, slot, max_bytes).await },
                    )
                    .await
                    .map_err(|error| {
                        // Each waiter owns its source location, even when other
                        // revisions share the transport result.
                        if error == Failure::BodyLimit && request.max_bytes <= host_limit {
                            if let Some(declaration) = request.declaration {
                                return Issue::ProviderSizeLimit(declaration);
                            }
                        }
                        Issue::Fetch(error)
                    })?;
                Ok::<_, Issue>((k.clone(), item))
            });
        }
        let mut pending = stream::iter(jobs).buffer_unordered(PARALLEL);
        let mut items = BTreeMap::new();
        let mut remaining = limit;
        while let Some(result) = pending.next().await {
            let (k, item) = result?;
            remaining = remaining
                .checked_sub(item.sample.bytes.len())
                .ok_or(Failure::Limit)?;
            items.insert(k, item);
        }
        Ok(Batch(items))
    }
}

/// A readback from the bundled primary still needs cross-adapter validation.
/// Only the final audited target can turn it into restorable path receipts.
#[derive(PartialEq, Eq)]
pub enum Selections {
    /// A new profile can name a remembered path but cannot supply a receipt.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    Profile(Option<(Option<String>, String)>),
    #[cfg(target_os = "linux")]
    Routed(Arc<zephyr_kernel::xray::render::StaticPaths>),
    Managed(Arc<[managed::VerifiedSelection]>),
    Bundled(Arc<managed::BundledSelections>),
}

impl Default for Selections {
    fn default() -> Self {
        Self::Managed(Arc::default())
    }
}

/// The desktop takes one immutable source snapshot before leaving the locks.
#[derive(PartialEq, Eq)]
pub struct Input {
    pub source: Arc<str>,
    pub controller_port: u16,
    pub launch: Launch,
    pub secret: String,
    /// Independent approval is specific to the exact snapshot.
    pub approved_native_revision: Option<[u8; 32]>,
    pub speed: Option<Speed>,
    pub selections: Selections,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Speed {
    pub owner: String,
    pub username: String,
    pub password: String,
    pub port: u16,
}

impl Speed {
    pub(crate) fn proof(&self) -> managed::SpeedTest<'_> {
        managed::SpeedTest {
            owner: &self.owner,
            username: &self.username,
            password: &self.password,
            port: self.port,
        }
    }
}

impl From<managed::SpeedTest<'_>> for Speed {
    fn from(proof: managed::SpeedTest<'_>) -> Self {
        Self {
            owner: proof.owner.to_owned(),
            username: proof.username.to_owned(),
            password: proof.password.to_owned(),
            port: proof.port,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Issue {
    Fetch(Failure),
    ProviderSizeLimit(managed::ProviderRef),
    Source(managed::TranslationIssue),
    Prepare(managed::PrepareIssue),
    Rule(managed::RuleIssue),
    Audit(managed::AuditIssue),
    CacheUnavailable,
    Check,
    Worker,
}

impl From<Failure> for Issue {
    fn from(value: Failure) -> Self {
        Self::Fetch(value)
    }
}

pub enum Decision {
    CheckPassed(Box<Candidate>),
    Retain(Retention),
}

impl Decision {
    /// Re-read only explicitly granted local sources. Both delivery and
    /// retention rely on their exact contents. Remote files are immutable
    /// checked snapshots and must never be fetched again at admission.
    pub(crate) fn verify_files(
        &self,
        home: &std::path::Path,
        files: &BTreeSet<String>,
        active: &dyn Fn() -> bool,
    ) -> Result<Vec<ProviderFile>, Failure> {
        let audit = match self {
            Self::CheckPassed(candidate) => candidate.audited(),
            Self::Retain(keep) => keep.audited(),
        };
        let mut versions = Vec::new();
        for (key, (_, digest)) in audit.providers() {
            if let ProviderSource::File(path) = &key.source {
                if !files.contains(path) {
                    return Err(Failure::Policy);
                }
                let version = ProviderFile::verify(home, path, *digest, active).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        Failure::Cancelled
                    } else if e.kind() == std::io::ErrorKind::InvalidInput {
                        Failure::Invalid
                    } else {
                        Failure::File
                    }
                })?;
                versions.push(version);
            }
        }
        Ok(versions)
    }
}

pub struct Candidate {
    choices: Arc<[managed::VerifiedSelection]>,
    input: Arc<Input>,
    scope: [u8; 32],
    effective: Arc<Effective>,
    audited: managed::AuditedConfig,
    controller_secret: String,
    checked: CheckedConfig,
    freshness: Freshness,
    // Retain the exact provider payloads even if newer entries replace them.
    providers: Batch<ProviderKey>,
}

impl Candidate {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn version(&self) -> &str {
        &self.checked.identity().version.raw
    }

    #[must_use]
    pub fn effective(&self) -> Arc<Effective> {
        Arc::clone(&self.effective)
    }

    #[must_use]
    pub const fn audited(&self) -> &managed::AuditedConfig {
        &self.audited
    }

    #[must_use]
    pub fn controller_secret(&self) -> &str {
        &self.controller_secret
    }

    #[must_use]
    pub fn stale_ages(&self) -> Vec<Duration> {
        self.freshness.stale.iter().map(Instant::elapsed).collect()
    }

    #[must_use]
    pub fn provider_count(&self) -> usize {
        self.providers.0.len()
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn checked_mut(
        &mut self,
        accepted_stale: bool,
    ) -> Result<&mut CheckedConfig, Failure> {
        self.freshness.require(accepted_stale)?;
        Ok(&mut self.checked)
    }

    /// A stale candidate is gated by consent on the specific opaque plan.
    pub fn checked(&self, accepted_stale: bool) -> Result<&CheckedConfig, Failure> {
        self.freshness.require(accepted_stale)?;
        Ok(&self.checked)
    }
}

type Active = Arc<dyn Fn() -> bool + Send + Sync>;

async fn work<T: Send + 'static>(
    active: &Active,
    task: impl FnOnce() -> Result<T, Issue> + Send + 'static,
) -> Result<T, Issue> {
    let live = Arc::clone(active);
    tokio::task::spawn_blocking(move || {
        if !live() {
            return Err(Failure::Cancelled.into());
        }
        task()
    })
    .await
    .map_err(|_e| Issue::Worker)?
}

impl Store {
    /// One concurrency limit covers both batches. Cancellation drops only this
    /// operation's subscriptions and interrupts a running kernel check.
    pub async fn check(
        &self,
        policy: Arc<Policy>,
        input: Arc<Input>,
        build: ProbedBuild,
        active: Active,
    ) -> Result<Candidate, Issue> {
        match self.preflight(policy, input, build, active, None).await? {
            Decision::CheckPassed(candidate) => Ok(*candidate),
            Decision::Retain(_) => Err(Issue::Check),
        }
    }

    /// Supply a running receipt only for ordinary reapplication. Explicit
    /// checks, restarts and switches must always verify a fresh delivery.
    pub async fn preflight(
        &self,
        policy: Arc<Policy>,
        input: Arc<Input>,
        build: ProbedBuild,
        active: Active,
        running: Option<&Running>,
    ) -> Result<Decision, Issue> {
        policy.current()?;
        if build.build.identity() != &build.evidence.features().identity {
            return Err(Issue::Check);
        }
        let prepare = self.prepare(&policy, &input, build, &active, running);
        let cancelled = async {
            while active() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            biased;
            () = cancelled => Err(Failure::Cancelled.into()),
            result = prepare => result,
        }
    }

    async fn prepare(
        &self,
        policy: &Arc<Policy>,
        input: &Arc<Input>,
        build: ProbedBuild,
        active: &Active,
        running: Option<&Running>,
    ) -> Result<Decision, Issue> {
        use rand::RngExt as _;
        let snapshot = self.render(policy, input, &build.evidence, active).await?;
        if !active() {
            return Err(Failure::Cancelled.into());
        }
        policy.current()?;
        if let Some(retained) = running.and_then(|old| snapshot.retain(self, policy.run(), old)) {
            return Ok(Decision::Retain(retained));
        }
        let render::Snapshot {
            render,
            providers,
            rules,
        } = snapshot;
        let effective = Arc::clone(&render.effective);
        let live = Arc::clone(active);
        let cached = Arc::clone(&render);
        let (audited, checked, controller_secret) = work(active, move || {
            let secret: String = rand::rng()
                .sample_iter(rand::distr::Alphanumeric)
                .take(32)
                .map(char::from)
                .collect();
            let audited = cached
                .template
                .rotate_controller(&secret)
                .map_err(Issue::Audit)?;
            let checked = build.check_managed(&audited, &*live).map_err(|error| {
                if CheckedConfig::cache_unavailable(&error) {
                    Issue::CacheUnavailable
                } else {
                    Issue::Check
                }
            })?;
            Ok((audited, checked, secret))
        })
        .await?;
        if !active() {
            return Err(Failure::Cancelled.into());
        }
        policy.current()?;
        let freshness = Freshness::capture(providers.0.values().chain(rules.0.values()));
        providers.promote(self, Key::Provider);
        rules.promote(self, Key::Rule);
        self.cache.remember(&render);
        Ok(Decision::CheckPassed(Box::new(Candidate {
            choices: Arc::clone(&render.choices),
            input: Arc::clone(input),
            scope: policy.scope,
            effective,
            audited,
            controller_secret,
            checked,
            freshness,
            providers,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use zephyr_kernel::managed::ProviderFormat;

    #[cfg(target_os = "linux")]
    mod continuity;

    #[tokio::test]
    async fn http_size_errors_retain_only_the_waiting_declaration() -> std::io::Result<()> {
        use managed::ProviderRef;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/private?token=hidden", server.local_addr()?);
        let policy = Arc::new(Policy::new(
            "profile".to_owned(),
            PathBuf::new(),
            BTreeSet::new(),
            BTreeSet::from([url.clone()]),
            FakeIpRanges::default(),
        ));
        let store = Store::default();
        for declaration in [
            ProviderRef::Proxy(5),
            ProviderRef::Rule(2),
            ProviderRef::Rule(7),
        ] {
            let source = match declaration {
                ProviderRef::Proxy(_) => Key::Provider(ProviderKey {
                    profile_id: policy.profile.clone(),
                    scope: policy.scope,
                    source: ProviderSource::Http(url.clone()),
                    format: ProviderFormat::Proxies,
                    detour: None,
                }),
                ProviderRef::Rule(_) => Key::Rule(RuleKey {
                    profile_id: policy.profile.clone(),
                    scope: policy.scope,
                    url: url.clone(),
                    format: managed::RuleFormat::Source,
                    detour: None,
                }),
            };
            let requests = BTreeMap::from([(
                source,
                managed::FetchPolicy {
                    interval: Duration::from_secs(60),
                    max_bytes: 5,
                    declaration: Some(declaration),
                },
            )]);
            let serve = async {
                let (mut conn, _) = server.accept().await?;
                let mut request = [0; 2048];
                let _count = conn.read(&mut request).await?;
                conn.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef",
                )
                .await
            };
            let batch = store.batch(&policy, &requests, std::convert::identity, RULE_BYTES);
            let (sent, result) =
                tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(serve, batch) })
                    .await?;
            sent?;
            assert_eq!(result.err(), Some(Issue::ProviderSizeLimit(declaration)));
        }
        Ok(())
    }

    #[test]
    fn native_session_has_no_network_authority_even_with_an_explicit_private_grant() {
        let url = "http://127.0.0.1/rules".to_owned();
        let mut policy = Policy::new(
            "test".to_owned(),
            PathBuf::new(),
            BTreeSet::from(["nodes".to_owned()]),
            BTreeSet::from([url.clone()]),
            FakeIpRanges::default(),
        );
        let request = |source| {
            Key::Provider(ProviderKey {
                profile_id: "test".to_owned(),
                scope: policy.scope,
                source,
                format: ProviderFormat::Proxies,
                detour: None,
            })
        };
        let remote = request(ProviderSource::Http(url));
        let local = request(ProviderSource::File("nodes".to_owned()));
        assert!(policy.validate(&remote).is_ok());
        policy.local_only = true;
        assert_eq!(policy.validate(&remote), Err(Failure::Policy));
        assert!(policy.validate(&local).is_ok());
    }

    #[tokio::test]
    async fn exact_file_authority_budget_and_edits() -> Result<(), Issue> {
        let home = tempfile::tempdir().map_err(|_e| Failure::File)?;
        let file = home.path().join("source");
        fs::write(&file, b"abc").map_err(|_e| Failure::File)?;
        let policy = Arc::new(Policy::new(
            "profile".to_owned(),
            home.path().to_owned(),
            BTreeSet::from(["source".to_owned()]),
            BTreeSet::new(),
            FakeIpRanges::default(),
        ));
        let key = ProviderKey {
            profile_id: policy.profile.clone(),
            scope: policy.scope,
            source: ProviderSource::File("source".to_owned()),
            format: ProviderFormat::Proxies,
            detour: None,
        };
        let requests = BTreeMap::from([(
            key.clone(),
            managed::FetchPolicy {
                interval: Duration::from_secs(20),
                max_bytes: u64::MAX,
                declaration: Some(managed::ProviderRef::Proxy(0)),
            },
        )]);
        let store = Store::default();
        let read = |limit| store.batch(&policy, &requests, Key::Provider, limit);
        let first = read(3).await?;
        assert!(matches!(read(2).await, Err(Issue::Fetch(Failure::Limit))));
        first.promote(&store, Key::Provider);
        fs::write(&file, b"def").map_err(|_e| Failure::File)?;
        assert_eq!(read(3).await?.contents()[&key].as_ref(), b"def");
        assert_eq!(first.contents()[&key].as_ref(), b"abc");
        for change in ["scope", "profile", "file", "detour"] {
            let mut other = key.clone();
            match change {
                "scope" => other.scope = [9; 32],
                "profile" => other.profile_id.push('2'),
                "file" => other.source = ProviderSource::File("other".to_owned()),
                _ => other.detour = Some("GLOBAL".to_owned()),
            }
            assert_eq!(policy.validate(&Key::Provider(other)), Err(Failure::Policy));
        }
        Ok(())
    }

    #[test]
    fn authority_fields_have_distinct_boundaries() {
        let policy = |files: &[&str], urls: &[&str], config: Option<&str>| {
            Policy::new(
                "profile".to_owned(),
                PathBuf::from("home"),
                files.iter().map(|s| (*s).to_owned()).collect(),
                urls.iter().map(|s| (*s).to_owned()).collect(),
                config.map_or_else(FakeIpRanges::default, |yaml| {
                    FakeIpRanges::confirmed(&serde_yaml::from_str(yaml).unwrap()).unwrap()
                }),
            )
            .scope
        };
        let expected = policy(&["ab", "c"], &[], None);
        assert_ne!(expected, policy(&["a", "bc"], &[], None));
        assert_ne!(expected, policy(&["ab"], &["c"], None));
        assert_eq!(expected, policy(&["ab", "c"], &[], Some("secret: rotated")));
        assert_ne!(
            expected,
            policy(
                &["ab", "c"],
                &[],
                Some("dns: {fake-ip-range: 198.18.0.0/16}")
            )
        );
    }

    #[tokio::test]
    #[ignore = "requires ZEPHYR_RELEASE_DIR with the pinned host archive"]
    async fn official_managed_dependencies_are_pinned_before_check(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use zephyr_kernel::{extension::pinned_plan, KernelKind};
        use zephyr_kernel_install::{StagedBuild, VerifiedBuild};
        let home = tempfile::tempdir()?;
        let kind = KernelKind::SingBox;
        let plan = pinned_plan(kind)?;
        let name = plan
            .url
            .path()
            .rsplit('/')
            .next()
            .ok_or("missing filename")?;
        let releases = std::env::var_os("ZEPHYR_RELEASE_DIR").ok_or("release dir")?;
        let archive = fs::read(PathBuf::from(releases).join(name))?;
        let build = StagedBuild::pinned(home.path(), kind, &archive)?.install()?;
        let other = home.path().join("other.yaml");
        fs::write(&other, b"payload: [other.invalid]\n")?;
        let local = home.path().join("local.yaml");
        fs::write(&local, b"payload: [local.invalid]\n")?;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = server.local_addr()?;
        let policy = Arc::new(Policy::new(
            "test".to_owned(),
            home.path().to_owned(),
            BTreeSet::from(["local.yaml".to_owned(), "other.yaml".to_owned()]),
            BTreeSet::from([format!("http://{addr}/list")]),
            FakeIpRanges::default(),
        ));
        let secret = crate::core_manager::core::core_process::generate_secret();
        let text = include_str!("testdata/managed-dependencies.yaml")
            .replace("PORT", &addr.port().to_string())
            .replace("CONTROLLER_SECRET", &secret);
        let input = Arc::new(Input {
            source: text.into(),
            controller_port: 19090,
            launch: Launch::default(),
            secret,
            approved_native_revision: None,
            speed: None,
            selections: Selections::default(),
        });
        let body = r#"{"version":3,"rules":[{"domain":["remote.invalid"]}]}"#;
        let receive = async {
            let (mut conn, _) = server.accept().await?;
            let mut request = [0; 2048];
            let _count = conn.read(&mut request).await?;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            conn.write_all(response.as_bytes()).await
        };
        let store = Store::default();
        let evidence = build.evidence.clone();
        let check = Box::pin(store.check(
            Arc::clone(&policy),
            Arc::clone(&input),
            build,
            Arc::new(|| true),
        ));
        let (first, ()) = tokio::time::timeout(Duration::from_secs(45), async {
            tokio::try_join!(
                async {
                    check
                        .await
                        .map_err(|e| std::io::Error::other(format!("first check {e:?}")))
                },
                receive
            )
        })
        .await??;
        let checked = first.checked(false).map_err(|_e| "stale")?;
        checked.verify()?;
        assert!(fs::read(checked.path())? == first.audited().bytes());
        assert_eq!(first.provider_count(), 2);
        assert!(first.stale_ages().is_empty());
        let (path, bytes) = first
            .audited()
            .files()
            .first_key_value()
            .ok_or("missing rule")?;
        assert_eq!(&**bytes, body.as_bytes());
        assert_eq!(
            fs::read(checked.working_directory().join(path))?,
            body.as_bytes()
        );
        // A second request would have no responder. This must be a fresh hit,
        // while the file must be reread.
        let probe = || VerifiedBuild::open(home.path(), kind)?.probe();
        let second = store
            .check(
                Arc::clone(&policy),
                Arc::clone(&input),
                probe()?,
                Arc::new(|| true),
            )
            .await
            .map_err(|e| format!("second check {e:?}"))?;
        assert!(second.stale_ages().is_empty());
        // Explicit checks always validate fresh bytes. A hit shares the
        // immutable audit, with no second conversion or stale file reuse.
        assert!(std::ptr::eq(
            first.audited().paths(),
            second.audited().paths()
        ));
        assert!(first.controller_secret() != second.controller_secret());
        assert_eq!(
            first.audited().effective_output(),
            second.audited().effective_output()
        );
        assert_ne!(
            checked.rendered_sha256(),
            second
                .checked(false)
                .map_err(|_e| "stale")?
                .rendered_sha256()
        );
        assert!(first.effective() == second.effective());
        let active: Active = Arc::new(|| true);
        let refresh = || store.render(&policy, &input, &evidence, &active);
        let run = crate::kernel::state::RunRef {
            session: "test",
            instance: 4,
            apply: 3,
        };
        let mut observed = Running {
            run,
            effective: first.effective(),
            healthy: true,
            repair_pending: false,
        };
        #[cfg(target_os = "linux")]
        let mut same = Box::pin(continuity::exercise(&server, &policy, &second, refresh())).await?;
        #[cfg(not(target_os = "linux"))]
        let mut same = refresh().await.map_err(|e| format!("warm {e:?}"))?;
        drop(server);
        // Expire the old sample and fetch identical bytes once. Exercise the
        // retention decision itself and verify the next offline read is fresh.
        let rule = first.audited().manifest().keys().next().ok_or("rule key")?;
        let key = Key::Rule(rule.clone());
        let interval = Some(Duration::from_secs(3600));
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(3601)).await;
        let refreshed = store
            .pool
            .load(
                &key,
                policy.flight(),
                interval,
                u64::MAX,
                move |_| async move { Ok(body.as_bytes().to_vec()) },
            )
            .await
            .map_err(|_e| "refresh")?;
        let fetched = refreshed.sample.fetched;
        same.rules.0.insert(rule.clone(), refreshed);
        assert!(same.retain(&store, None, &observed).is_none());
        let offline = |_| async { Err(Failure::Offline) };
        assert!(
            store
                .pool
                .load(&key, policy.flight(), interval, u64::MAX, offline)
                .await
                .map_err(|_e| "old")?
                .stale
        );
        let retained = same
            .retain(&store, Some(run), &observed)
            .ok_or("warm miss")?;
        let hit = store
            .pool
            .load(&key, policy.flight(), interval, u64::MAX, offline)
            .await
            .map_err(|_e| "hit")?;
        assert!(!hit.stale);
        assert_eq!(hit.sample.fetched, fetched);
        tokio::time::resume();
        assert!(retained.revalidate(&observed).is_ok());
        assert!(same.retain(&store, None, &observed).is_none());
        observed.run.apply += 1;
        assert!(retained.revalidate(&observed).is_err());
        observed.run = run;
        observed.healthy = false;
        assert!(same.retain(&store, Some(run), &observed).is_none());
        observed.healthy = true;
        observed.repair_pending = true;
        assert!(retained.revalidate(&observed).is_err());
        observed.repair_pending = false;
        same.rules.0.values_mut().next().ok_or("rule")?.stale = true;
        assert!(same.retain(&store, Some(run), &observed).is_none());
        let unchanged = Decision::Retain(retained);
        let delivery = Decision::CheckPassed(Box::new(second));
        for decision in [&unchanged, &delivery] {
            assert_eq!(
                decision
                    .verify_files(&policy.home, &BTreeSet::new(), &|| true)
                    .err(),
                Some(Failure::Policy)
            );
            assert_eq!(
                decision
                    .verify_files(&policy.home, &policy.files, &|| false)
                    .err(),
                Some(Failure::Cancelled)
            );
            let versions = decision
                .verify_files(&policy.home, &policy.files, &|| true)
                .map_err(|_e| "versions")?;
            assert_eq!(versions.len(), 2);
            ProviderFile::confirm_batch(&versions, &policy.home)?;
            #[cfg(unix)]
            for (reverse, victim) in [(false, &local), (true, &other)] {
                let original = fs::read(victim)?;
                for mutation in ["edit", "rename", "remove"] {
                    let mut files = decision
                        .verify_files(&policy.home, &policy.files, &|| true)
                        .map_err(|_e| "versions")?;
                    if reverse {
                        files.reverse();
                    }
                    let [a, b] = files.as_slice() else {
                        return Err("file count".into());
                    };
                    a.revalidate(&policy.home, &|| true)?;
                    let changed = std::cell::Cell::new(false);
                    let mutate = || -> std::io::Result<()> {
                        match mutation {
                            "edit" => fs::write(victim, b"payload: [newer.invalid]\n"),
                            "rename" => {
                                let replacement = policy.home.join("next.yaml");
                                fs::write(&replacement, &original)?;
                                fs::rename(replacement, victim)
                            }
                            _ => fs::remove_file(victim),
                        }
                    };
                    let calls = std::cell::Cell::new(0);
                    b.revalidate(&policy.home, &|| {
                        calls.set(calls.get() + 1);
                        if calls.get() == 2 {
                            changed.set(mutate().is_ok());
                        }
                        true
                    })?;
                    assert!(changed.get());
                    assert!(ProviderFile::confirm_batch(&files, &policy.home).is_err());
                    fs::write(victim, &original)?;
                }
            }
        }
        fs::write(&local, b"payload: [changed.invalid]\n")?;
        for decision in [&unchanged, &delivery] {
            assert_eq!(
                decision
                    .verify_files(&policy.home, &policy.files, &|| true)
                    .err(),
                Some(Failure::Invalid)
            );
        }
        let edited = refresh().await.map_err(|e| format!("local change {e:?}"))?;
        assert!(edited.retain(&store, Some(run), &observed).is_none());
        assert_ne!(
            edited.render.template.effective_output(),
            first.audited().effective_output()
        );
        fs::write(&local, b"payload: [local.invalid]\n")?;
        let replacement = store
            .pool
            .load(
                &key,
                policy.flight(),
                Some(Duration::ZERO),
                u64::MAX,
                |_| async { Ok(body.replace("remote.invalid", "new.invalid").into_bytes()) },
            )
            .await
            .map_err(|_e| "refresh")?;
        store.pool.remember(&key, &replacement.sample);
        let changed = refresh().await.map_err(|e| format!("rule change {e:?}"))?;
        assert!(changed.retain(&store, Some(run), &observed).is_none());
        assert_ne!(
            changed.render.template.effective_output(),
            first.audited().effective_output()
        );
        fs::remove_file(local)?;
        assert!(matches!(
            store
                .check(policy, input, probe()?, Arc::new(|| true))
                .await,
            Err(Issue::Fetch(Failure::File))
        ));
        checked.verify()?;
        // Neither provider is available. The first delivery retained both
        // original payloads even though another candidate replaced the cache.
        fs::remove_file(other)?;
        restore_offline(home.path(), &first)?;
        Ok(())
    }

    fn restore_offline(home: &std::path::Path, first: &Candidate) -> std::io::Result<()> {
        use recovery::Saved;
        use zephyr_kernel::recovery::{Change, Journal, Run, Snapshot};
        use zephyr_kernel_install::{recovery::Store as JournalStore, VerifiedBuild};
        let original = b"# before injection\r\nmixed-port: 17890\r\n";
        let binding = first.binding(Sha256::digest(original).into(), Some([7; 32]), 3);
        let mut wrong_scope = binding.clone();
        wrong_scope.scope[0] ^= 1;
        assert!(first
            .seal(original, &wrong_scope, &[3; 32], [2; 16])
            .is_err());
        let id = [2; 16];
        let key = [3; 32];
        assert!(first.seal(b"changed", &binding, &key, id).is_err());
        let sealed = first.seal(original, &binding, &key, id)?;
        let target = Snapshot {
            id,
            run: Run {
                session: [1; 16],
                instance: 1,
                apply: 0,
            },
        };
        let change = Change {
            operation: 1,
            target,
        };
        let mut journal = JournalStore::acquire(home)?;
        journal.reserve(&Journal::default(), change, None, &[sealed])?;
        drop(journal);
        let read = || Saved::open(&JournalStore::acquire(home)?, &key, id);
        let build = || VerifiedBuild::open(home, zephyr_kernel::KernelKind::SingBox);
        let mut newer = binding.clone();
        newer.intent_revision += 1;
        assert!(read()?.replay(build()?, &newer, &|| true).is_err());
        let delivery = match read()?.replay(build()?, &binding, &|| true)? {
            recovery::Delivery::Clash(clash) => clash,
            #[cfg(target_os = "linux")]
            recovery::Delivery::Routed(_) => return Err(std::io::ErrorKind::InvalidData.into()),
        };
        assert!(delivery.effective == first.effective());
        assert!(delivery.audited.bytes() != first.audited().bytes());
        let current = delivery
            .audited
            .host()
            .ok_or(std::io::ErrorKind::InvalidData)?;
        let previous = first
            .audited()
            .host()
            .ok_or(std::io::ErrorKind::InvalidData)?;
        assert!(current.secret != previous.secret);
        assert!(delivery.checked.checked_managed(&delivery.audited));
        delivery.checked.verify()
    }
}
