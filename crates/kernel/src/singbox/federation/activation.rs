//! The pinned primary resolves a proxy server name as part of dialing it.
//! A dedicated TCP resolver can hold that lookup through cold start without
//! receiving or forwarding any business payload. Only a process-verified
//! primary may submit the exact per-delivery A questions below.
use super::{BridgeIssue, BridgePlan};
use crate::bridge::SourceId;
use serde_yaml::{Mapping, Value};
use std::collections::BTreeMap;

const QUESTION_HEADER: [u8; 10] = [1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
const QUESTION_SUFFIX: &[u8] = b"\x07invalid\0\0\x01\0\x01";
const LOOPBACK: [u8; 16] = [0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 0, 0, 4, 127, 0, 0, 1];

/// No wildcard answering, address parameters, logging, cache or forwarding.
pub struct DialGate {
    port: u16,
    questions: BTreeMap<Vec<u8>, SourceId>,
}

impl DialGate {
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Accept only the exact uncompressed, single-question TCP wire shape
    /// used by the pinned build. No parsing of arbitrary names or records.
    #[must_use]
    pub fn query<'a>(&'a self, packet: &'a [u8]) -> Option<DialQuery<'a>> {
        if packet.get(2..12)? != QUESTION_HEADER {
            return None;
        }
        let question = packet.get(12..)?;
        Some(DialQuery {
            id: packet.get(..2)?,
            question,
            source: self.questions.get(question)?,
        })
    }
}

pub struct DialQuery<'a> {
    id: &'a [u8],
    question: &'a [u8],
    source: &'a SourceId,
}

impl DialQuery<'_> {
    #[must_use]
    pub const fn source(&self) -> &SourceId {
        self.source
    }

    /// No forwarding on failure. NXDOMAIN has no negative-cache SOA. The
    /// positive A record has TTL zero so the next dial checks readiness again.
    #[must_use]
    pub fn answer(&self, ready: bool) -> Vec<u8> {
        let mut packet = Vec::with_capacity(12 + self.question.len() + LOOPBACK.len());
        packet.extend_from_slice(self.id);
        packet.extend([
            0x81,
            if ready { 0x80 } else { 0x83 },
            0,
            1,
            0,
            u8::from(ready),
            0,
            0,
            0,
            0,
        ]);
        packet.extend_from_slice(self.question);
        if ready {
            packet.extend(LOOPBACK);
        }
        packet
    }
}

impl BridgePlan {
    /// Do not commit an optional subscription edit that depends on changing
    /// native DNS precedence. The final runtime projection is checked again.
    pub(crate) fn supports_dial_gate(document: &Value) -> bool {
        document.as_mapping().and_then(check_resolver).is_some()
    }

    #[must_use]
    pub const fn dial_gate(&self) -> Option<&DialGate> {
        self.gate.as_ref()
    }

    /// Consume the unarmed delivery. The desktop supplies an already bound
    /// loopback TCP port and a fresh random nonce independent of credentials.
    /// Never change the resolver used for any existing server or client name.
    pub fn with_dial_gate(mut self, port: u16, nonce: [u8; 16]) -> Result<Self, BridgeIssue> {
        if self.gate.is_some()
            || port == 0
            || nonce == [0; 16]
            || self
                .bindings
                .entries()
                .any(|(_, entry)| entry.port() == port)
        {
            return Err(BridgeIssue::Mapping);
        }
        let mut document: Value =
            serde_yaml::from_slice(&self.primary).map_err(|_error| BridgeIssue::Delivery)?;
        if !Self::supports_dial_gate(&document) {
            return Err(BridgeIssue::DynamicPolicy);
        }
        let root = document.as_mapping_mut().ok_or(BridgeIssue::Delivery)?;
        let nodes = root
            .get_mut("proxies")
            .and_then(Value::as_sequence_mut)
            .ok_or(BridgeIssue::Delivery)?;
        let prefix = hex::encode(nonce);
        if self
            .primary
            .windows(prefix.len())
            .any(|bytes| bytes.eq_ignore_ascii_case(prefix.as_bytes()))
        {
            return Err(BridgeIssue::Mapping);
        }
        let mut policy = Mapping::new();
        let mut questions = BTreeMap::new();
        for (index, node) in nodes.iter_mut().enumerate() {
            if self.bindings.entry_for_proxy(index).is_none() {
                continue;
            }
            let label = format!("{prefix}-{index:x}");
            let name = format!("{label}.invalid");
            let mut wire = vec![u8::try_from(label.len()).map_err(|_error| BridgeIssue::Mapping)?];
            wire.extend_from_slice(label.as_bytes());
            wire.extend_from_slice(QUESTION_SUFFIX);
            let id = SourceId::proxy_slot(index).ok_or(BridgeIssue::Mapping)?;
            questions.insert(wire, id);
            let proxy = node.as_mapping_mut().ok_or(BridgeIssue::Delivery)?;
            proxy.insert(Value::from("server"), Value::from(name.clone()));
            proxy.insert(Value::from("ip-version"), Value::from("ipv4"));
            policy.insert(
                Value::from(name),
                Value::Sequence(vec![Value::from(format!("tcp://127.0.0.1:{port}"))]),
            );
        }
        if questions.len() != self.bindings.entries().count() {
            return Err(BridgeIssue::Mapping);
        }
        let dns = root
            .get_mut("dns")
            .and_then(Value::as_mapping_mut)
            .ok_or(BridgeIssue::DynamicPolicy)?;
        dns.insert(
            Value::from("proxy-server-nameserver-policy"),
            Value::Mapping(policy),
        );
        let yaml = serde_yaml::to_string(&document).map_err(|_error| BridgeIssue::Delivery)?;
        if serde_yaml::from_str::<Value>(&yaml).ok().as_ref() != Some(&document) {
            return Err(BridgeIssue::Delivery);
        }
        self.primary = yaml.into_bytes();
        self.gate = Some(DialGate { port, questions });
        Ok(self)
    }
}

// Proxy resolution must already have its own explicit upstreams. Introducing
// a new proxy resolver or changing hosts precedence would affect native paths.
fn check_resolver(root: &Mapping) -> Option<()> {
    let dns = root.get("dns")?.as_mapping()?;
    if root.contains_key("hosts")
        || dns.contains_key("<<")
        || dns.contains_key("proxy-server-nameserver-policy")
        || !dns.get("enable")?.as_bool()?
        || dns.get("use-hosts")?.as_bool()?
        || dns.get("use-system-hosts")?.as_bool()?
        || !root.keys().chain(dns.keys()).all(|key| {
            key.as_str()
                .is_some_and(|k| !k.bytes().any(|b| b.is_ascii_uppercase()))
        })
    {
        return None;
    }
    let servers = dns.get("proxy-server-nameserver")?.as_sequence()?;
    (!servers.is_empty()
        && servers
            .iter()
            .all(|s| s.as_str().is_some_and(|v| !v.trim().is_empty())))
    .then_some(())
}
