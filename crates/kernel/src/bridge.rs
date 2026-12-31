//! Pure policy and lazy lifecycle for the optional one-helper node federation.
//!
//! This module does not spawn a process or create forwarding listeners. The
//! desktop supervisor must bind every transition to a checked build, profile,
//! authorization and generation before performing I/O.
#[cfg(feature = "singbox")]
pub use crate::singbox::federation::{BridgeIssue, BridgePlan, DialGate, DialQuery};
use crate::KernelKind;
use std::collections::{BTreeMap, BTreeSet};

/// Stable identity retained from the imported source, never a display label.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceId(String);

impl SourceId {
    /// Construct a bounded identifier that is safe to persist and compare.
    pub fn new(input: impl Into<String>) -> Option<Self> {
        let value = input.into();
        (!value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte)))
        .then_some(Self(value))
    }

    /// The opaque source identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Bind an ephemeral assignment to one proxy slot in its immutable plan.
    #[must_use]
    pub fn proxy_slot(index: usize) -> Option<Self> {
        Self::new(format!("proxy:{index}"))
    }
}

/// Credentials and port for one authenticated loopback ingress. Deliberately
/// has no `Debug`, `Serialize` or `Clone` implementation.
pub struct BridgeEntry {
    port: u16,
    username: String,
    password: String,
    udp: bool,
}

impl BridgeEntry {
    /// Construct an entry only for a usable loopback SOCKS listener.
    #[must_use]
    pub fn new(port: u16, username: String, password: String, udp: bool) -> Option<Self> {
        let valid_secret = |value: &str| {
            !value.is_empty()
                && value.len() <= u8::MAX as usize
                && !value.bytes().any(|byte| byte.is_ascii_control())
        };
        (port != 0 && valid_secret(&username) && valid_secret(&password)).then_some(Self {
            port,
            username,
            password,
            udp,
        })
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    #[must_use]
    pub fn password(&self) -> &str {
        &self.password
    }

    #[must_use]
    pub const fn udp(&self) -> bool {
        self.udp
    }
}

/// Per-render bridge assignments. The caller must bind this map to the exact
/// canonical revision and verified helper build before passing it to render.
pub struct BridgeMap {
    helper: KernelKind,
    entries: BTreeMap<SourceId, BridgeEntry>,
}

impl BridgeMap {
    /// Create a map from source proxy slots; duplicate slots are rejected.
    #[must_use]
    pub fn new(
        helper: KernelKind,
        entries: impl IntoIterator<Item = (usize, BridgeEntry)>,
    ) -> Option<Self> {
        let mut mapped = BTreeMap::new();
        for (index, entry) in entries {
            if mapped.insert(SourceId::proxy_slot(index)?, entry).is_some() {
                return None;
            }
        }
        (!mapped.is_empty()).then_some(Self {
            helper,
            entries: mapped,
        })
    }

    #[must_use]
    pub const fn helper(&self) -> KernelKind {
        self.helper
    }

    #[must_use]
    pub fn entry_for_proxy(&self, index: usize) -> Option<&BridgeEntry> {
        self.entries.get(&SourceId::proxy_slot(index)?)
    }

    pub fn entries(&self) -> impl Iterator<Item = (&SourceId, &BridgeEntry)> {
        self.entries.iter()
    }
}

/// Facts required before a node can be assigned to the single helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeFacts {
    pub primary_supported: bool,
    pub helper_supported: bool,
    pub chain_closed: bool,
    pub dns_owned: bool,
    pub udp_verified: bool,
    pub tun_loop_free: bool,
}

/// Explicit result; unavailable nodes must never become implicit DIRECT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assignment {
    Primary { kind: KernelKind },
    Helper { kind: KernelKind },
    Unavailable { reason: UnavailableReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    NoSupportedKernel,
    HelperNotAuthorized,
    OpenDialChain,
    DnsOwnershipUnknown,
    UdpNotVerified,
    TunLoopUnknown,
}

/// Deterministically assign native nodes first and unsupported nodes to at
/// most one authorized helper. The source map order is stable across runs.
#[must_use]
pub fn assign_nodes(
    primary: KernelKind,
    helper: KernelKind,
    helper_authorized: bool,
    nodes: &BTreeMap<SourceId, NodeFacts>,
) -> BTreeMap<SourceId, Assignment> {
    nodes
        .iter()
        .map(|(source, facts)| {
            let assignment = if facts.primary_supported {
                Assignment::Primary { kind: primary }
            } else if !facts.helper_supported {
                Assignment::Unavailable {
                    reason: UnavailableReason::NoSupportedKernel,
                }
            } else if !helper_authorized {
                Assignment::Unavailable {
                    reason: UnavailableReason::HelperNotAuthorized,
                }
            } else if !facts.chain_closed {
                Assignment::Unavailable {
                    reason: UnavailableReason::OpenDialChain,
                }
            } else if !facts.dns_owned {
                Assignment::Unavailable {
                    reason: UnavailableReason::DnsOwnershipUnknown,
                }
            } else if !facts.udp_verified {
                Assignment::Unavailable {
                    reason: UnavailableReason::UdpNotVerified,
                }
            } else if !facts.tun_loop_free {
                Assignment::Unavailable {
                    reason: UnavailableReason::TunLoopUnknown,
                }
            } else {
                Assignment::Helper { kind: helper }
            };
            (source.clone(), assignment)
        })
        .collect()
}

const IDLE_RELEASE_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Phase {
    #[default]
    Dormant,
    Starting,
    Ready,
    Retiring,
    Failed,
}

/// Opaque handle for one request held across helper startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestToken(u64);

/// Opaque handle for one admitted flow. A flow can release only its own lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionToken(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Demand {
    StartHelper {
        generation: u64,
        request: RequestToken,
    },
    WaitForHelper {
        generation: u64,
        request: RequestToken,
    },
    Forward {
        session: SessionToken,
    },
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperStopStatus {
    Stopped,
    StillRunning,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimOutcome {
    Stale,
    Stopped,
    StillRunning,
    RestartRequired {
        generation: u64,
        request: RequestToken,
    },
    Failed,
}

/// Coalesces demand, holds first requests across startup, and fails closed.
#[derive(Debug, Default)]
pub struct BridgeLifecycle {
    phase: Phase,
    generation: u64,
    next_token: u64,
    active_sessions: BTreeSet<SessionToken>,
    pending_requests: BTreeSet<RequestToken>,
    last_demand_ms: u64,
}

impl BridgeLifecycle {
    fn next_request(&mut self) -> Option<RequestToken> {
        self.next_token = self.next_token.checked_add(1)?;
        Some(RequestToken(self.next_token))
    }

    /// Register actual traffic demand. No caller may invoke this for listing,
    /// preflight, health checks or speed tests.
    pub fn demand(&mut self, now_ms: u64) -> Demand {
        match self.phase {
            Phase::Dormant => {
                let Some(generation) = self.generation.checked_add(1) else {
                    self.phase = Phase::Failed;
                    return Demand::Blocked;
                };
                let Some(request) = self.next_request() else {
                    self.phase = Phase::Failed;
                    return Demand::Blocked;
                };
                self.generation = generation;
                self.phase = Phase::Starting;
                self.pending_requests.insert(request);
                self.last_demand_ms = now_ms;
                Demand::StartHelper {
                    generation: self.generation,
                    request,
                }
            }
            Phase::Starting | Phase::Retiring => {
                let Some(request) = self.next_request() else {
                    self.phase = Phase::Failed;
                    self.pending_requests.clear();
                    return Demand::Blocked;
                };
                self.pending_requests.insert(request);
                self.last_demand_ms = now_ms;
                Demand::WaitForHelper {
                    generation: self.generation,
                    request,
                }
            }
            Phase::Ready => {
                let Some(request) = self.next_request() else {
                    self.phase = Phase::Failed;
                    self.active_sessions.clear();
                    self.pending_requests.clear();
                    return Demand::Blocked;
                };
                self.active_sessions.insert(SessionToken(request.0));
                self.last_demand_ms = now_ms;
                Demand::Forward {
                    session: SessionToken(request.0),
                }
            }
            Phase::Failed => Demand::Blocked,
        }
    }

    /// Publish startup only for the exact in-flight helper generation.
    pub fn finish_start(&mut self, generation: u64, ready: bool) -> bool {
        if self.phase != Phase::Starting || self.generation != generation {
            return false;
        }
        self.phase = if ready { Phase::Ready } else { Phase::Failed };
        if !ready {
            self.pending_requests.clear();
        }
        true
    }

    /// Resume one request that was held while the helper started.
    pub fn admit_waiter(&mut self, request: RequestToken, now_ms: u64) -> Demand {
        if !self.pending_requests.contains(&request) {
            return Demand::Blocked;
        }
        if self.phase != Phase::Ready {
            return Demand::Blocked;
        }
        self.pending_requests.remove(&request);
        self.active_sessions.insert(SessionToken(request.0));
        self.last_demand_ms = now_ms;
        Demand::Forward {
            session: SessionToken(request.0),
        }
    }

    /// Cancel a held request without affecting other waiters.
    pub fn cancel_waiter(&mut self, request: RequestToken) -> bool {
        self.pending_requests.remove(&request)
    }

    /// Release a session when its traffic flow has actually ended.
    pub fn close_session(&mut self, session: SessionToken, now_ms: u64) -> bool {
        if !self.active_sessions.remove(&session) {
            return false;
        }
        self.last_demand_ms = now_ms;
        true
    }

    /// Unexpected helper loss blocks only dependent nodes until an explicit,
    /// externally revalidated retry begins a new generation.
    pub fn helper_failed(&mut self, generation: u64) -> bool {
        if self.generation != generation || !matches!(self.phase, Phase::Starting | Phase::Ready) {
            return false;
        }
        self.phase = Phase::Failed;
        self.active_sessions.clear();
        self.pending_requests.clear();
        true
    }

    /// Retry is separate from failure handling so the supervisor can recheck
    /// profile intent, build identity, authorization and network generation.
    pub fn retry_after_revalidation(&mut self) -> bool {
        if self.phase != Phase::Failed {
            return false;
        }
        self.phase = Phase::Dormant;
        true
    }

    /// Begin retirement after 60 seconds with no sessions, requests, or demand.
    /// The supervisor must confirm the process is stopped before another helper
    /// can start.
    pub fn begin_reclaim(&mut self, now_ms: u64) -> Option<u64> {
        if self.phase != Phase::Ready
            || !self.active_sessions.is_empty()
            || !self.pending_requests.is_empty()
            || now_ms.saturating_sub(self.last_demand_ms) < IDLE_RELEASE_MS
        {
            return None;
        }
        self.phase = Phase::Retiring;
        Some(self.generation)
    }

    /// Complete retirement only after the supervisor reconciles process state.
    /// Demand arriving during retirement is retained and restarts exactly one
    /// helper after the old process is confirmed stopped.
    pub fn finish_reclaim(&mut self, generation: u64, status: HelperStopStatus) -> ReclaimOutcome {
        if self.phase != Phase::Retiring || self.generation != generation {
            return ReclaimOutcome::Stale;
        }
        match status {
            HelperStopStatus::StillRunning => {
                self.phase = Phase::Ready;
                ReclaimOutcome::StillRunning
            }
            HelperStopStatus::Unknown => {
                self.phase = Phase::Failed;
                self.active_sessions.clear();
                self.pending_requests.clear();
                ReclaimOutcome::Failed
            }
            HelperStopStatus::Stopped if self.pending_requests.is_empty() => {
                self.phase = Phase::Dormant;
                ReclaimOutcome::Stopped
            }
            HelperStopStatus::Stopped => {
                let Some(next_generation) = self.generation.checked_add(1) else {
                    self.phase = Phase::Failed;
                    self.pending_requests.clear();
                    return ReclaimOutcome::Failed;
                };
                let Some(request) = self.pending_requests.iter().next().copied() else {
                    self.phase = Phase::Failed;
                    return ReclaimOutcome::Failed;
                };
                self.generation = next_generation;
                self.phase = Phase::Starting;
                ReclaimOutcome::RestartRequired {
                    generation: next_generation,
                    request,
                }
            }
        }
    }

    #[must_use]
    pub fn active_sessions(&self) -> usize {
        self.active_sessions.len()
    }

    #[must_use]
    pub fn pending_requests(&self) -> usize {
        self.pending_requests.len()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
    use super::*;

    fn source(value: &str) -> SourceId {
        SourceId::new(value).expect("valid fixture source id")
    }

    #[test]
    fn source_ids_are_bounded_and_not_display_text() {
        assert!(SourceId::new("node:17").is_some());
        assert!(SourceId::new("node label").is_none());
        assert!(SourceId::new("x".repeat(129)).is_none());
    }

    #[test]
    fn bridge_entry_and_map_validate_safely() {
        let entry = || {
            BridgeEntry::new(1080, "user".into(), "secret".into(), true)
                .expect("valid bridge fixture")
        };
        assert_eq!(entry().port(), 1080);
        assert_eq!(entry().username(), "user");
        assert_eq!(entry().password(), "secret");
        assert!(entry().udp());
        assert!(BridgeEntry::new(0, "user".into(), "secret".into(), false).is_none());
        assert!(BridgeEntry::new(1080, String::new(), "secret".into(), false).is_none());
        assert!(BridgeEntry::new(1080, "user".into(), "secret\nvalue".into(), false).is_none());
        assert!(BridgeEntry::new(1080, "x".repeat(256), "secret".into(), false).is_none());
        assert!(BridgeMap::new(KernelKind::SingBox, []).is_none());
        assert!(BridgeMap::new(KernelKind::SingBox, [(3, entry()), (3, entry())]).is_none());
        let map = BridgeMap::new(KernelKind::SingBox, [(3, entry()), (7, entry())])
            .expect("distinct slots form a bridge map");
        assert_eq!(map.helper(), KernelKind::SingBox);
        assert!(map.entry_for_proxy(3).is_some());
        assert!(map.entry_for_proxy(4).is_none());
        assert_eq!(map.entries().count(), 2);
    }

    #[test]
    fn assignment_keeps_native_nodes_and_rejects_unsafe_helper_facts() {
        let mut nodes = BTreeMap::new();
        let safe = NodeFacts {
            primary_supported: false,
            helper_supported: true,
            chain_closed: true,
            dns_owned: true,
            udp_verified: true,
            tun_loop_free: true,
        };
        nodes.insert(
            source("native"),
            NodeFacts {
                primary_supported: true,
                ..safe
            },
        );
        nodes.insert(
            source("unknown-dns"),
            NodeFacts {
                dns_owned: false,
                ..safe
            },
        );
        nodes.insert(source("helper"), safe);
        let assigned = assign_nodes(KernelKind::Mihomo, KernelKind::SingBox, true, &nodes);
        assert_eq!(
            assigned[&source("native")],
            Assignment::Primary {
                kind: KernelKind::Mihomo
            }
        );
        assert_eq!(
            assigned[&source("unknown-dns")],
            Assignment::Unavailable {
                reason: UnavailableReason::DnsOwnershipUnknown
            }
        );
        assert_eq!(
            assigned[&source("helper")],
            Assignment::Helper {
                kind: KernelKind::SingBox
            }
        );
    }

    #[test]
    fn concurrent_first_hits_coalesce_and_hold_requests_until_ready() {
        let mut lifecycle = BridgeLifecycle::default();
        let Demand::StartHelper {
            generation,
            request: first,
        } = lifecycle.demand(10)
        else {
            panic!("first hit starts helper")
        };
        let Demand::WaitForHelper {
            generation: waiting_generation,
            request: second,
        } = lifecycle.demand(11)
        else {
            panic!("concurrent hit waits")
        };
        assert_eq!(waiting_generation, generation);
        assert_eq!(lifecycle.pending_requests(), 2);
        assert!(lifecycle.finish_start(generation, true));
        let Demand::Forward {
            session: first_session,
        } = lifecycle.admit_waiter(first, 12)
        else {
            panic!("first hit is admitted")
        };
        let Demand::Forward {
            session: second_session,
        } = lifecycle.admit_waiter(second, 13)
        else {
            panic!("concurrent hit is admitted")
        };
        assert_ne!(first_session, second_session);
        assert_eq!(lifecycle.active_sessions(), 2);
    }

    #[test]
    fn failed_helper_is_closed_until_supervisor_revalidates_retry() {
        let mut lifecycle = BridgeLifecycle::default();
        let Demand::StartHelper {
            generation,
            request,
        } = lifecycle.demand(0)
        else {
            panic!("first hit starts helper")
        };
        assert!(lifecycle.finish_start(generation, false));
        assert_eq!(lifecycle.admit_waiter(request, 1), Demand::Blocked);
        assert_eq!(lifecycle.demand(2), Demand::Blocked);
        assert!(!lifecycle.finish_start(generation + 1, true));
        assert!(lifecycle.retry_after_revalidation());
        assert!(matches!(lifecycle.demand(3), Demand::StartHelper { .. }));
    }

    #[test]
    fn cancelled_waiter_and_duplicate_session_close_do_not_change_other_leases() {
        let mut lifecycle = BridgeLifecycle::default();
        let Demand::StartHelper {
            generation,
            request: cancelled,
        } = lifecycle.demand(0)
        else {
            panic!("first hit starts helper")
        };
        let Demand::WaitForHelper { request, .. } = lifecycle.demand(1) else {
            panic!("second hit waits")
        };
        assert!(lifecycle.cancel_waiter(cancelled));
        assert!(!lifecycle.cancel_waiter(cancelled));
        assert_eq!(lifecycle.pending_requests(), 1);
        assert!(lifecycle.finish_start(generation, true));
        assert_eq!(lifecycle.admit_waiter(cancelled, 2), Demand::Blocked);
        let Demand::Forward { session } = lifecycle.admit_waiter(request, 3) else {
            panic!("uncancelled request is admitted")
        };
        assert!(lifecycle.close_session(session, 4));
        assert!(!lifecycle.close_session(session, 5));
        assert_eq!(lifecycle.active_sessions(), 0);
    }

    #[test]
    fn demand_during_reclaim_waits_for_old_process_exit_before_restart() {
        let mut lifecycle = BridgeLifecycle::default();
        let Demand::StartHelper {
            generation,
            request,
        } = lifecycle.demand(1_000)
        else {
            panic!("first hit starts helper")
        };
        assert!(lifecycle.finish_start(generation, true));
        let Demand::Forward { session } = lifecycle.admit_waiter(request, 1_001) else {
            panic!("first hit is admitted")
        };
        assert!(lifecycle.begin_reclaim(100_000).is_none());
        assert!(lifecycle.close_session(session, 100_000));
        assert!(lifecycle.begin_reclaim(159_999).is_none());
        assert_eq!(lifecycle.begin_reclaim(160_000), Some(generation));
        let Demand::WaitForHelper {
            generation: retiring_generation,
            request: waiting,
        } = lifecycle.demand(160_001)
        else {
            panic!("demand waits while old helper retires")
        };
        assert_eq!(retiring_generation, generation);
        assert_eq!(
            lifecycle.finish_reclaim(generation, HelperStopStatus::Stopped),
            ReclaimOutcome::RestartRequired {
                generation: generation + 1,
                request: waiting,
            }
        );
        assert!(lifecycle.finish_start(generation + 1, true));
        assert!(matches!(
            lifecycle.admit_waiter(waiting, 160_010),
            Demand::Forward { .. }
        ));
        assert_eq!(
            lifecycle.finish_reclaim(generation, HelperStopStatus::Stopped),
            ReclaimOutcome::Stale
        );
    }

    #[test]
    fn unknown_reclaim_result_fails_closed() {
        let mut lifecycle = BridgeLifecycle::default();
        let Demand::StartHelper {
            generation,
            request,
        } = lifecycle.demand(0)
        else {
            panic!("first hit starts helper")
        };
        assert!(lifecycle.finish_start(generation, true));
        let Demand::Forward { session } = lifecycle.admit_waiter(request, 1) else {
            panic!("first hit is admitted")
        };
        assert!(lifecycle.close_session(session, 1));
        assert_eq!(lifecycle.begin_reclaim(60_001), Some(generation));
        assert_eq!(
            lifecycle.finish_reclaim(generation, HelperStopStatus::Unknown),
            ReclaimOutcome::Failed
        );
        assert_eq!(lifecycle.demand(60_001), Demand::Blocked);
    }
}
