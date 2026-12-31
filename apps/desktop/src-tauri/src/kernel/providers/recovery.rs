//! Replay only authenticated local snapshots. Saved selections carry intent,
//! never authorization. Rollback must not contact a provider.
use super::{managed, render::KeyInputs, Candidate, Effective, Input, Launch, Speed};
#[cfg(target_os = "linux")]
use crate::kernel::supervisor::routed;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{io, sync::Arc};
use zephyr_kernel_install::{
    recovery::{ManagedImage, ManagedSource, SealedSnapshot, Store},
    CheckedConfig, VerifiedBuild,
};

/// Stored inside the authenticated image only. The original host revision
/// authorizes admission. This revision authorizes the verified session.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreferenceCommit {
    pub edit: zephyr_kernel::selection::PreferenceEdit,
    pub after: [u8; 32],
}

/// Only inside a sealed image. The previous profile is a conditional edit,
/// never a path or a new file-access grant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileEdit {
    pub previous: String,
    pub previous_host: [u8; 32],
}

/// A live bundled handoff changes just one preference. The destination
/// value is the target host, not evidence that it was authorized to launch.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceEdit {
    pub before: Option<bool>,
    pub previous_host: [u8; 32],
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub profile: String,
    #[serde(default)]
    pub elevated: bool,
    pub build: Box<zephyr_kernel::BuildIdentity>,
    pub scope: [u8; 32],
    /// Only the desktop can bind a replay to durable host preferences.
    pub host_revision: Option<[u8; 32]>,
    pub preference: Option<PreferenceCommit>,
    pub activation: Option<ProfileEdit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<DeviceEdit>,
    pub source_revision: [u8; 32],
    pub selection_revision: Option<[u8; 32]>,
    pub intent_revision: u64,
}

impl Binding {
    pub(crate) const fn writes_settings(&self) -> bool {
        self.preference.is_some() || self.activation.is_some() || self.device.is_some()
    }

    /// A verified preference edit supersedes the source host stamp. Profile
    /// activations already carry the destination's committed stamp.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn committed_host(&self) -> Option<[u8; 32]> {
        self.preference
            .map(|change| change.after)
            .or(self.host_revision)
    }

    fn verify(&self, profile: &str, original: &[u8]) -> io::Result<()> {
        if self.device.is_some()
            || profile != self.profile
            || self.source_revision != <[u8; 32]>::from(Sha256::digest(original))
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
enum Origin {
    Manual,
    Remembered,
    Automatic,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    group: String,
    member: String,
    origin: Origin,
}

impl Choice {
    fn save(choice: &managed::VerifiedSelection) -> Self {
        let pair = choice.pair();
        Self {
            group: pair.group.to_owned(),
            member: pair.member.to_owned(),
            origin: match pair.origin {
                managed::SelectionOrigin::Manual => Origin::Manual,
                managed::SelectionOrigin::Remembered => Origin::Remembered,
                managed::SelectionOrigin::Automatic => Origin::Automatic,
            },
        }
    }

    fn pair(&self) -> managed::Selection<'_> {
        managed::Selection {
            group: &self.group,
            member: &self.member,
            origin: match self.origin {
                Origin::Manual => managed::SelectionOrigin::Manual,
                Origin::Remembered => managed::SelectionOrigin::Remembered,
                Origin::Automatic => managed::SelectionOrigin::Automatic,
            },
        }
    }
}

// Never exposed to IPC, backup export, diagnostics or the journal.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClashContext {
    binding: Binding,
    controller_port: u16,
    injected_secret: String,
    delivered_secret: String,
    approved_native_revision: Option<[u8; 32]>,
    speed: Option<Speed>,
    choices: Vec<Choice>,
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

impl Candidate {
    /// Only the checked delivery supplies build identity and grant scope.
    #[must_use]
    pub fn binding(
        &self,
        source_revision: [u8; 32],
        selection_revision: Option<[u8; 32]>,
        intent_revision: u64,
    ) -> Binding {
        Binding {
            profile: self.audited.profile_id().to_owned(),
            elevated: self.input.launch.elevated,
            build: Box::new(self.checked.identity().clone()),
            scope: self.scope,
            host_revision: None,
            preference: None,
            activation: None,
            device: None,
            source_revision,
            selection_revision,
            intent_revision,
        }
    }

    /// Outside lifecycle locks after consent. This adapter supports the fixed
    /// command only. Never lose flags or silently downgrade a privileged run.
    pub fn seal(
        &self,
        original: &[u8],
        binding: &Binding,
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<SealedSnapshot> {
        binding.verify(self.audited.profile_id(), original)?;
        if binding.build.as_ref() != self.checked.identity() || binding.scope != self.scope {
            return Err(invalid());
        }
        let input = &self.input;
        if let super::Selections::Bundled(live) = &input.selections {
            if binding.selection_revision != Some(live.revision()) {
                return Err(invalid());
            }
        }
        if !input.launch.arguments.is_empty()
            || input.launch.elevated != binding.elevated
            || binding.elevated && super::hosted_tun(&self.audited).is_none()
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let context = ClashContext {
            binding: binding.clone(),
            controller_port: input.controller_port,
            injected_secret: input.secret.clone(),
            delivered_secret: self.controller_secret.clone(),
            approved_native_revision: input.approved_native_revision,
            speed: input.speed.clone(),
            choices: self.choices.iter().map(Choice::save).collect(),
        };
        let bytes = serde_json::to_vec(&context).map_err(|_encoding| invalid())?;
        ManagedSource {
            original,
            effective: &input.source,
            context: &bytes,
            providers: &self.providers.contents(),
        }
        .seal(&self.checked, &self.audited, key, id)
    }

    /// Only after one-shot admission. The durable snapshot owns the rollback copy.
    #[must_use]
    pub fn into_delivery(self) -> Delivery {
        Delivery::Clash(Box::new(ClashDelivery {
            checked: self.checked,
            audited: Arc::new(self.audited),
            effective: self.effective,
        }))
    }
}

pub enum Delivery {
    Clash(Box<ClashDelivery>),
    #[cfg(target_os = "linux")]
    Routed(Box<routed::Candidate>),
}

pub struct ClashDelivery {
    pub checked: CheckedConfig,
    pub audited: Arc<managed::AuditedConfig>,
    pub effective: Arc<Effective>,
}

enum Context {
    Clash(ClashContext),
    #[cfg(target_os = "linux")]
    Routed(routed::recovery::Context),
}

pub struct Saved {
    image: ManagedImage,
    context: Context,
}

impl Saved {
    pub fn open(store: &Store, key: &[u8; 32], id: [u8; 16]) -> io::Result<Self> {
        Self::from_image(ManagedImage::open(store, key, id)?)
    }

    pub fn from_image(image: ManagedImage) -> io::Result<Self> {
        // Both encodings deny unknown fields. The full launch identity is
        // checked against a trusted build before executing even the probe.
        let context = if let Ok(clash) = serde_json::from_slice::<ClashContext>(image.context()) {
            if clash.binding.build.kind != zephyr_kernel::KernelKind::SingBox
                || clash.binding.elevated && !cfg!(any(windows, target_os = "macos"))
            {
                return Err(invalid());
            }
            Context::Clash(clash)
        } else {
            #[cfg(not(target_os = "linux"))]
            return Err(invalid());
            #[cfg(target_os = "linux")]
            {
                let routed: routed::recovery::Context = serde_json::from_slice(image.context())?;
                if routed.binding.build.kind != zephyr_kernel::KernelKind::Xray
                    || routed.binding.elevated
                {
                    return Err(invalid());
                }
                Context::Routed(routed)
            }
        };
        let saved = Self { image, context };
        saved
            .binding()
            .verify(saved.image.profile(), saved.image.original())?;
        Ok(saved)
    }

    #[must_use]
    pub const fn binding(&self) -> &Binding {
        match &self.context {
            Context::Clash(context) => &context.binding,
            #[cfg(target_os = "linux")]
            Context::Routed(context) => &context.binding,
        }
    }

    /// Release the writer before probing. Supply an independently verified
    /// build and a host authorization for the same intent. Admission must
    /// still check ownership, stop and network revisions again.
    pub fn replay(
        self,
        build: VerifiedBuild,
        expected: &Binding,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Delivery> {
        if self.binding() != expected || expected.build.as_ref() != build.identity() {
            return Err(invalid());
        }
        let probed = self.image.probe(build, active)?;
        self.replay_probed(probed, active)
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) fn replay_receipt(
        self,
        root: &std::path::Path,
        receipt: &zephyr_kernel_install::BuildReceipt,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Delivery> {
        let probed = self
            .image
            .probe_receipt(root, &self.binding().build, receipt, active)?;
        self.replay_probed(probed, active)
    }

    fn replay_probed(
        self,
        probed: zephyr_kernel_install::ProbedBuild,
        active: &dyn Fn() -> bool,
    ) -> io::Result<Delivery> {
        let Self {
            image,
            context: stored,
        } = self;
        let context = match stored {
            Context::Clash(value) => value,
            #[cfg(target_os = "linux")]
            Context::Routed(value) => {
                let candidate = routed::Candidate::replay(&image, &value, probed, active)?;
                return Ok(Delivery::Routed(Box::new(candidate)));
            }
        };
        let key = KeyInputs {
            input: Arc::new(Input {
                source: Arc::from(image.effective()),
                controller_port: context.controller_port,
                launch: Launch {
                    elevated: context.binding.elevated,
                    ..Launch::default()
                },
                secret: context.injected_secret,
                approved_native_revision: context.approved_native_revision,
                speed: context.speed,
                selections: super::Selections::default(),
            }),
            profile: context.binding.profile,
            scope: context.binding.scope,
            evidence: probed.evidence.clone(),
        };
        let plan = key.collect().map_err(|_source| invalid())?;
        let pending = key
            .translate(image.providers(plan)?)
            .map_err(|_prepare| invalid())?;
        let pairs: Vec<_> = context.choices.iter().map(Choice::pair).collect();
        // First reproduce the sealed delivery byte-for-byte. Only after that
        // proof is complete do we rotate the controller and cache namespace
        // for the new supervised process.
        let (archived, choices) = image.replay(pending, &pairs, &context.delivered_secret)?;
        let fresh_secret = uuid::Uuid::new_v4().simple().to_string();
        let audit = archived
            .rotate_controller(&fresh_secret)
            .map_err(|_issue| invalid())?;
        let effective = Effective::new(&audit, &choices, &key.input, key.scope, key.evidence);
        let checked = image.recheck_rotated(probed, &archived, &audit, active)?;
        Ok(Delivery::Clash(Box::new(ClashDelivery {
            checked,
            audited: Arc::new(audit),
            effective: Arc::new(effective),
        })))
    }
}
