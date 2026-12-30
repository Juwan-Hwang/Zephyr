//! Carry a live selection across adapters only through the same accepted
//! profile. A matching tag from an independently fetched provider is not proof.
#[cfg(feature = "xray")]
mod routed;
use super::{AuditIssue, AuditedConfig, BoundRules, Mode, PathIssue, Selection, VerifiedSelection};
use crate::{
    canonical::Projection, managed::SelectionOrigin, mihomo::Choices, Canonical, KernelKind, Mihomo,
};
use serde_yaml::Value;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(PartialEq, Eq)]
pub struct BundledSelections {
    profile: String,
    target: Arc<str>,
    target_digest: [u8; 32],
    mode: Mode,
    choices: Arc<Choices>,
    revision: [u8; 32],
    removed_speed: bool,
}

impl BundledSelections {
    /// Only supply a complete authenticated readback from the primary that
    /// consumed the projection. The host must verify the same run at admission.
    #[must_use]
    pub fn bind(profile: &str, effective: &str, mode: Mode, choices: Arc<Choices>) -> Option<Self> {
        let source: [u8; 32] = Sha256::digest(effective.as_bytes()).into();
        let delivery = match Mihomo::default().project(Canonical::Text(effective), None) {
            Projection::Identity => source,
            Projection::Derived { bytes, .. } => Sha256::digest(bytes).into(),
            Projection::Blocked { .. } => return None,
        };
        if profile.is_empty() || choices.delivery() != delivery {
            return None;
        }
        // A runtime mode PATCH leaves the accepted document unchanged. Bind
        // that document first, then change only the target copy. The same
        // copy is collected, rendered, audited and sealed for offline replay.
        let target = target_source(effective, mode)?;
        let target_digest: [u8; 32] = Sha256::digest(target.as_bytes()).into();
        let bytes =
            serde_json::to_vec(&(profile, source, target_digest, mode, choices.as_ref())).ok()?;
        Some(Self {
            profile: profile.to_owned(),
            target,
            target_digest,
            mode,
            choices,
            revision: Sha256::digest(bytes).into(),
            removed_speed: false,
        })
    }

    /// Project only the switch from an ordinary proxy to a device-only host.
    /// The desktop must obtain consent to close the local proxy ports. The
    /// resulting delivery still needs the full route, DNS and host audits.
    #[must_use]
    pub fn into_private_tun(self, speed: Option<&crate::mihomo::SpeedTest<'_>>) -> Option<Self> {
        let ports = crate::mihomo::RollbackPorts::for_host(self.target.as_bytes(), speed)?;
        self.device_target(&ports, speed)
    }

    /// Only for a separately observed, hosted primary. Do not infer host
    /// authority from a tun.enable field or a saved desktop preference.
    #[must_use]
    pub fn into_hosted_tun(
        self,
        platform: crate::Platform,
        expected: &crate::managed::TunPlan,
        speed: Option<&crate::mihomo::SpeedTest<'_>>,
    ) -> Option<Self> {
        let (plan, ports) =
            crate::managed::TunPlan::from_bundled(self.target.as_bytes(), platform, speed)?;
        if &plan != expected {
            return None;
        }
        self.device_target(&ports, speed)
    }

    fn device_target(
        mut self,
        ports: &crate::mihomo::RollbackPorts,
        speed: Option<&crate::mihomo::SpeedTest<'_>>,
    ) -> Option<Self> {
        use crate::mihomo::speed;
        let diagnostic = if let Some(proof) = speed {
            let source = serde_yaml::from_str(&self.target).ok()?;
            if !proof.isolated(&self.target)
                || self
                    .choices
                    .selections()
                    .values()
                    .any(|pin| pin == speed::GROUP)
            {
                return None;
            }
            Some(speed::owned(&source, proof)?)
        } else {
            None
        };
        let text = crate::managed::project_device(ports, diagnostic)?;
        self.removed_speed = diagnostic.is_some();
        self.target = text.into();
        self.target_digest = Sha256::digest(self.target.as_bytes()).into();
        self.revision = Sha256::new()
            .chain_update(b"zephyr/bundled-device-switch/v1")
            .chain_update(self.revision)
            .chain_update(self.target_digest)
            .finalize()
            .into();
        Some(self)
    }

    #[must_use]
    pub fn target_source(&self) -> Arc<str> {
        Arc::clone(&self.target)
    }

    #[must_use]
    pub const fn revision(&self) -> [u8; 32] {
        self.revision
    }

    /// Follow every selected group, including the implicit GLOBAL selector.
    /// Expansion preserves original positions. Only inline provider contents
    /// are authenticated by the accepted document itself.
    fn paths(&self, rules: &BoundRules) -> Option<BTreeMap<String, String>> {
        let managed = &rules.managed;
        if self.profile != managed.profile_id() || self.target_digest != managed.0.source_revision {
            return None;
        }
        let expansion = &managed.0.expansion;
        let proxies = managed
            .0
            .source
            .get("proxies")
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, value)| Some((value.get("name")?.as_str()?, (i, value))))
            .collect::<Option<BTreeMap<_, _>>>()?;
        let mut pins = self.choices.selections();
        if self.removed_speed || managed.2.is_some() {
            pins.remove(crate::singbox::speed::GROUP)?;
        }
        let mut visited = BTreeSet::new();
        for root in pins.keys() {
            let mut name = root.as_str();
            while visited.insert(name) {
                let (kind, provider, dialer) = self.choices.route_node(name)?;
                if let Some(member) = pins.get(name) {
                    if kind != "Selector" || !provider.is_empty() || !dialer.is_empty() {
                        return None;
                    }
                    name = member;
                    continue;
                }
                if matches!((name, kind), ("DIRECT", "Direct") | ("REJECT", "Reject"))
                    && provider.is_empty()
                    && dialer.is_empty()
                {
                    break;
                }
                let &(index, node) = proxies.get(name)?;
                let origin = match expansion.origins.get(&index) {
                    Some(id) => expansion.inline.get(&id.provider)?.as_str(),
                    None => "",
                };
                if provider != origin || !matches_proxy(node, kind, dialer)? {
                    return None;
                }
                if dialer.is_empty() {
                    break;
                }
                name = dialer;
            }
        }
        Some(pins)
    }
}

fn target_source(effective: &str, mode: Mode) -> Option<Arc<str>> {
    let mut document: Value = serde_yaml::from_str(effective).ok()?;
    let root = document.as_mapping_mut()?;
    if crate::mihomo::configured_mode(root)? == mode {
        return Some(Arc::from(effective));
    }
    root.insert(Value::from("mode"), Value::from(mode.as_str()));
    let projected = serde_yaml::to_string(&document).ok()?;
    let parsed = serde_yaml::from_str::<Value>(&projected).ok()?;
    if parsed != document || crate::mihomo::configured_mode(parsed.as_mapping()?)? != mode {
        return None;
    }
    Some(Arc::from(projected))
}

fn matches_proxy(node: &Value, kind: &str, dialer: &str) -> Option<bool> {
    let target = crate::canonical::target_form(node, KernelKind::SingBox.id())?;
    let source_type = node.get("type")?.as_str()?;
    let expected = match source_type {
        "ss" => "Shadowsocks",
        "ssr" => "ShadowsocksR",
        other => other,
    };
    if let std::borrow::Cow::Owned(patched) = target {
        // A change to credentials, TLS or a transport can redirect a request
        // even when server and port remain the same.
        let mut base = node.as_mapping()?.clone();
        for field in crate::canonical::VARIANT_KEYS {
            base.remove(field);
        }
        if patched.as_mapping()? != &base {
            return Some(false);
        }
    }
    Some(
        expected.eq_ignore_ascii_case(kind)
            && node.get("dialer-proxy").map_or(Some(""), Value::as_str)? == dialer,
    )
}

impl BoundRules {
    /// Apply the verified current paths before the first connection. The
    /// resulting receipts are also used to reproduce the encrypted snapshot.
    pub fn finish_bundled(
        self,
        live: &BundledSelections,
    ) -> Result<(AuditedConfig, Vec<VerifiedSelection>), AuditIssue> {
        let lost = AuditIssue::Path(PathIssue::Graph);
        let pins = live.paths(&self).ok_or(lost)?;
        let pairs: Vec<_> = pins
            .iter()
            .map(|(group, member)| Selection {
                group,
                member,
                origin: SelectionOrigin::Manual,
            })
            .collect();
        let (config, choices) = self.finish_with(&pairs, |graph| graph.record(&pairs))?;
        if config.modes().initial() != live.mode.as_str() {
            return Err(lost);
        }
        Ok((config, choices))
    }
}
