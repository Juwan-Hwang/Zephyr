//! Prepare on the blocking pool before lifecycle admission. Port reservations,
//! the verified launch image and the helper lease stay with the delivery.
use super::super::{network, ManagedChild, Supervisor};
use super::LiveBridge;
use crate::kernel::state::AppliedConfig;
use std::{
    net::{Ipv4Addr, TcpListener},
    sync::Arc,
};
use zephyr_kernel::{
    bridge::{Assignment, BridgeEntry, BridgeIssue, BridgeMap, BridgePlan, SourceId},
    managed::NativeTrust,
    Mihomo,
};
use zephyr_kernel_install::{recovery::BundledLaunch, ProbedBuild, VerifiedBuild};

pub struct PreparedBridge {
    listener: TcpListener,
    reserved: Vec<TcpListener>,
    primary: BundledLaunch,
    plan: Arc<BridgePlan>,
    helper: VerifiedBuild,
    checked: zephyr_kernel_install::CheckedConfig,
    revision: u64,
}

fn reserve() -> Result<TcpListener, BridgeIssue> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_error| BridgeIssue::Mapping)
}

fn port(listener: &TcpListener) -> Result<u16, BridgeIssue> {
    listener
        .local_addr()
        .map(|address| address.port())
        .map_err(|_error| BridgeIssue::Mapping)
}

fn bindings(
    source: &str,
    build: &VerifiedBuild,
) -> Result<(BridgeMap, Vec<TcpListener>), BridgeIssue> {
    let document: serde_yaml::Value =
        serde_yaml::from_str(source).map_err(|_error| BridgeIssue::Source)?;
    let proxies = document
        .get("proxies")
        .and_then(serde_yaml::Value::as_sequence)
        .ok_or(BridgeIssue::Source)?;
    let assignments = BridgePlan::classify_source(&document, Mihomo::default(), true)?;
    let mut reserved = Vec::new();
    let mut entries = Vec::new();
    for index in 0..proxies.len() {
        let source_id = SourceId::proxy_slot(index).ok_or(BridgeIssue::Mapping)?;
        match assignments.get(&source_id).ok_or(BridgeIssue::Mapping)? {
            Assignment::Primary { .. } => continue,
            Assignment::Unavailable { reason } => {
                return Err(BridgeIssue::Assignment(index, *reason))
            }
            Assignment::Helper { kind } if *kind == build.identity().kind => (),
            Assignment::Helper { .. } => return Err(BridgeIssue::Mapping),
        }
        let socket = reserve()?;
        let secret = || uuid::Uuid::new_v4().simple().to_string();
        let entry = BridgeEntry::new(port(&socket)?, secret(), secret(), false)
            .ok_or(BridgeIssue::Mapping)?;
        entries.push((index, entry));
        reserved.push(socket);
    }
    let map = BridgeMap::new(build.identity().kind, entries).ok_or(BridgeIssue::Mapping)?;
    Ok((map, reserved))
}

impl PreparedBridge {
    /// Only for a locally authorized build pair. Never run helper traffic or
    /// launch a production process here. Neither document is exposed to IPC.
    pub fn prepare(
        source: &str,
        primary: BundledLaunch,
        helper: ProbedBuild,
        trust: NativeTrust,
        active: &dyn Fn() -> bool,
    ) -> Result<Self, BridgeIssue> {
        let revision = network::awake_revision().ok_or(BridgeIssue::Delivery)?;
        let current = || active() && network::awake_at(revision);
        if !current() || !primary.identity().version.version.pre.is_empty() {
            return Err(BridgeIssue::Delivery);
        }
        let (bindings, reserved) = bindings(source, &helper.build)?;
        let listener = reserve()?;
        listener
            .set_nonblocking(true)
            .map_err(|_error| BridgeIssue::Mapping)?;
        let plan = BridgePlan::compile(
            source,
            Mihomo::default(),
            helper.evidence.features(),
            true,
            trust,
            bindings,
        )?
        .with_dial_gate(port(&listener)?, uuid::Uuid::new_v4().into_bytes())?;
        let paths = primary.paths();
        crate::kernel::launch::check_candidate(
            &paths.exe,
            &paths.home,
            &[],
            plan.primary(),
            current,
        )
        .map_err(|_error| BridgeIssue::Delivery)?;
        // Keep the isolated document for a fresh, byte-identical demand check.
        let checked = helper
            .build
            .recheck_helper(&plan, source, &current)
            .map_err(|_error| BridgeIssue::Delivery)?;
        if !current() || primary.confirm().is_err() {
            return Err(BridgeIssue::Delivery);
        }
        Ok(Self {
            listener,
            reserved,
            primary,
            plan: Arc::new(plan),
            helper: helper.build,
            checked,
            revision,
        })
    }

    #[must_use]
    pub fn delivery(&self) -> &[u8] {
        self.plan.primary()
    }

    /// After authenticated primary readiness. The held TCP listener becomes
    /// the resolver, without closing and rebinding its port in between.
    #[must_use]
    pub fn publish(
        self,
        supervisor: &Supervisor,
        primary: &ManagedChild,
        applied: &AppliedConfig,
    ) -> Option<()> {
        if !network::awake_at(self.revision)
            || self.primary.confirm().is_err()
            || !primary
                .primary_peer(applied.run)
                .owns_launch(self.primary.run(), true)
        {
            return None;
        }
        let listener = tokio::net::TcpListener::from_std(self.listener).ok()?;
        drop(self.reserved);
        let bridge = LiveBridge::activate(
            supervisor,
            listener,
            primary,
            applied,
            self.plan,
            self.helper,
            self.checked,
        )?;
        let mut process = primary.0.lock().ok()?;
        if !network::awake_at(self.revision)
            || process.requested
            || process.bridge.is_some()
            || process.delivery.frozen()
            || process.registration.as_ref()?.owner.run != applied.run
            || process.try_wait().ok()?.is_some()
        {
            return None;
        }
        process.bridge = Some(bridge);
        drop(process);
        Some(())
    }
}

/// Inspect the proxy list before ordinary projection can remove nodes.
pub(crate) fn needs_helper(document: &serde_yaml::Value) -> bool {
    let unsupported = Mihomo::default().unsupported_proxy_types();
    document
        .get("proxies")
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|nodes| {
            nodes.iter().any(|node| {
                node.get("type")
                    .and_then(serde_yaml::Value::as_str)
                    .is_some_and(|kind| {
                        unsupported
                            .iter()
                            .any(|item| item.eq_ignore_ascii_case(kind))
                    })
            })
        })
}

impl PreparedBridge {
    pub(crate) fn for_start(
        source: &str,
        paths: &crate::core_manager::core::AppPaths,
        exe: &std::path::Path,
        custom: &[String],
        active: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, String> {
        let document =
            serde_yaml::from_str(source).map_err(|_error| "Invalid federation source")?;
        if !needs_helper(&document) {
            return Ok(None);
        }
        let failure = |reason: &str| {
            if active() {
                reason
            } else {
                "Startup cancelled"
            }
            .to_owned()
        };
        const PROFILE: &str = "KERNEL_FEDERATION_PROFILE_UNSUPPORTED";
        if !custom.is_empty() {
            return Err(failure(PROFILE));
        }
        let primary = BundledLaunch::verify(&paths.core_dir, exe, custom, active)
            .map_err(|_error| failure(PROFILE))?;
        let helper = VerifiedBuild::open(
            &paths.app_data_dir.join("kernels"),
            zephyr_kernel::KernelKind::SingBox,
        )
        .and_then(|build| build.probe_native_if(active))
        .map_err(|_error| failure("KERNEL_FEDERATION_HELPER_REQUIRED"))?;
        // The global preference does not confer native outbound trust on a revision.
        Self::prepare(source, primary, helper, NativeTrust::Unconfirmed, active)
            .map(Some)
            .map_err(|_issue| failure(PROFILE))
    }

    pub(crate) fn current(&self) -> bool {
        network::awake_at(self.revision) && self.primary.confirm().is_ok()
    }
}
