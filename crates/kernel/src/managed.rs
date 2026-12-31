//! Desktop entry point for offline preparation. No bytes leave the adapter
//! until dependencies, policy and the build-specific checks are complete.
use crate::{singbox::render::translate, BuildFeatures, KernelKind};
use std::{collections::BTreeSet, net::SocketAddr, sync::Arc};

mod tun;
pub(crate) use tun::{captures_dns, project_device};
pub use tun::{device_only_source, TunPlan};

pub use crate::singbox::{
    paths::{PathIssue, Selection, SelectionOrigin},
    post::{Host, HostIssue},
    render::{Providers, TranslationIssue},
    routes::RouteIssue,
    rules::{BoundRules, Format as RuleFormat, PendingRules, RuleIssue, RuleKey},
    selection::{SelectorComparison, VerifiedSelection},
    speed::SpeedTest,
    AuditIssue, AuditedConfig, BundledSelections, FetchPolicy, ModePolicy, NativeTrust,
    ProviderFormat, ProviderKey, ProviderManifest, ProviderNode, ProviderPlan, ProviderRef,
    ProviderSource, RuleBehavior,
};

impl AuditedConfig {
    /// Startup sockets for an ordinary local launch. A LAN listener,
    /// transparent proxy or device needs separate platform authorization.
    /// The controller is also a required socket, even with no proxy ports.
    #[must_use]
    pub fn loopback_bindings(&self) -> Option<BTreeSet<(SocketAddr, crate::NativeTransport)>> {
        use crate::{
            control::Fact,
            singbox::listeners::Protocol,
            NativeTransport::{Tcp, Udp},
        };
        if self.expected_facts().tun_enabled != Fact::Expected(false) {
            return None;
        }
        let controller = SocketAddr::from(([127, 0, 0, 1], self.host()?.controller_port));
        let mut required = BTreeSet::from([(controller, Tcp)]);
        for listener in self.listeners() {
            if !listener.address.ip().is_loopback() {
                return None;
            }
            required.insert((listener.address, Tcp));
            match listener.protocol {
                Protocol::Dns => {
                    required.insert((listener.address, Udp));
                }
                // SOCKS allocates each UDP association on demand.
                Protocol::Mixed | Protocol::Http | Protocol::Socks => (),
                Protocol::Redirect | Protocol::TProxy => return None,
            }
        }
        Some(required)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareIssue {
    Unsupported,
    Translate(TranslationIssue),
    Host(HostIssue),
    Rules(RuleIssue),
}

pub fn prepare(
    source: &str,
    build: &BuildFeatures,
    providers: Providers,
    trust: NativeTrust,
    host: &Host<'_>,
    speed: Option<&SpeedTest<'_>>,
    scope: [u8; 32],
) -> Result<PendingRules, PrepareIssue> {
    if build.identity.kind != KernelKind::SingBox {
        return Err(PrepareIssue::Unsupported);
    }
    let mut managed = translate(source, build, providers, trust)
        .map_err(PrepareIssue::Translate)?
        .apply_host(host)
        .map_err(PrepareIssue::Host)?;
    if let Some(proof) = speed {
        managed = managed.with_speed_test(proof).map_err(PrepareIssue::Host)?;
    }
    managed.collect_rules(scope).map_err(PrepareIssue::Rules)
}

/// A same-process delivery awaiting the kernel's built-in validation. Both
/// generations stay alive until the host has proved acceptance or recovery.
/// This pair cannot be used as a checked launch receipt.
pub struct PendingSignal {
    previous: Arc<AuditedConfig>,
    next: Arc<AuditedConfig>,
}

impl PendingSignal {
    /// The host checks process ownership, authorization and the pinned build's
    /// signal contract separately. Changed files require an isolated restart
    /// until a complete second dependency set can be pinned in the live home.
    #[must_use]
    pub fn prepare(
        previous: Arc<AuditedConfig>,
        candidate: &AuditedConfig,
        fresh_secret: &str,
    ) -> Option<Self> {
        let host = previous.host()?;
        if previous.build() != candidate.build()
            || previous.profile_id() != candidate.profile_id()
            || host.controller_port != candidate.host()?.controller_port
            || host.secret == fresh_secret
            || previous.effective_output() == candidate.effective_output()
            || previous.fake_ip_database() != candidate.fake_ip_database()
            || previous.fake_ip_pool() != candidate.fake_ip_pool()
            || previous.files() != candidate.files()
        {
            return None;
        }
        let next = Arc::new(candidate.rotate_controller(fresh_secret).ok()?);
        Some(Self { previous, next })
    }

    #[must_use]
    pub fn previous(&self) -> &AuditedConfig {
        &self.previous
    }

    #[must_use]
    pub const fn next(&self) -> &Arc<AuditedConfig> {
        &self.next
    }
}
