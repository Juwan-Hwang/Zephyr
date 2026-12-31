//! Static choices change a disposable copy of the authenticated source.
//! The IPC caller can name a slot in the current run, never a profile or tag.
use super::{install, native, providers::recovery::Binding, AppHandle, Base, CoreState, Issue};
use crate::{
    core_manager::core::{crypto, session::Mode},
    kernel::supervisor::{foreground, routed::Candidate},
};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tauri::Manager as _;
use zephyr_kernel::{
    recovery::{Resume, Snapshot},
    xray::{groups::Selection, render::Audited},
};
use zephyr_kernel_install::recovery::{ManagedImage, Store};

pub struct Plan {
    pub(super) snapshot: Snapshot,
    pub(super) binding: Binding,
    pub(super) candidate: Box<Candidate>,
    pub(super) original: Vec<u8>,
    pub(super) group: usize,
    pub(super) member: usize,
}

fn edited(
    document: &Audited,
    group: usize,
    member: usize,
) -> Result<BTreeMap<usize, usize>, Issue> {
    let mut choices = document.choices();
    let Some(Selection::Static { selected }) = document.projection().groups.get(group) else {
        return Err(Issue::Selection);
    };
    if *selected == member || !document.menu().allows_static(group, member) {
        return Err(Issue::Selection);
    }
    choices.insert(group, member);
    Ok(choices)
}

impl Plan {
    pub(super) fn prepare(
        app: &AppHandle,
        base: Base,
        group: usize,
        member: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Self, Issue> {
        native::eligible(app)?;
        let slot = app.state::<CoreState>();
        let (snapshot, mut binding, document, access, prior) = {
            let core = slot.0.lock().map_err(|_lock| Issue::Unavailable)?;
            base.require(Base::capture(&core)?)?;
            let session = core.extension_session().ok_or(Issue::Stale)?;
            let Mode::Routed {
                binding,
                document,
                access,
                ..
            } = &session.mode
            else {
                return Err(Issue::Selection);
            };
            let prior = foreground::Capture::read(&core, base.network).ok_or(Issue::Stale)?;
            let captured = (
                session.snapshot,
                binding.clone(),
                Arc::clone(document),
                access.clone(),
                prior,
            );
            drop(core);
            captured
        };
        let choices = edited(&document, group, member)?;
        if !active() {
            return Err(Issue::Cancelled);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        prior.delivered(deadline).ok_or(Issue::Unconfirmed)?;
        let home = install::root(app).map_err(|_root| Issue::Unavailable)?;
        let key = crypto::kernel_snapshot_key().ok_or(Issue::Recovery)?;
        let image = {
            let store = Store::acquire(&home).map_err(|_disk| Issue::Busy)?;
            let journal = store.read().map_err(|_disk| Issue::Recovery)?;
            if journal.resume() != Resume::Normal
                || journal
                    .active()
                    .and_then(zephyr_kernel::recovery::Transition::current)
                    != Some(snapshot)
            {
                return Err(Issue::Busy);
            }
            ManagedImage::open(&store, &key, snapshot.id).map_err(|_disk| Issue::Recovery)?
        };
        if image.profile() != binding.profile
            || <[u8; 32]>::from(Sha256::digest(image.original())) != binding.source_revision
            || <[u8; 32]>::from(Sha256::digest(image.effective().as_bytes()))
                != document.source_revision()
            || binding.scope != document.source_revision()
        {
            return Err(Issue::Stale);
        }
        let build = (access.resolve)(&binding).map_err(|_io| Issue::Build)?;
        if build.identity() != binding.build.as_ref() {
            return Err(Issue::Build);
        }
        let candidate =
            Candidate::prepare(build, image.effective(), document.mixed(), &choices, active)
                .map_err(|_failed| {
                    if active() {
                        Issue::Check
                    } else {
                        Issue::Cancelled
                    }
                })?;
        if candidate.document().choices() != choices {
            return Err(Issue::Selection);
        }
        (access.authorize)(&binding).map_err(|_denied| Issue::Stale)?;
        base.require(Base::read(app)?)?;
        // The previous switch already committed its preference. A selection
        // is a new operation and must never undo or repeat that older write.
        binding.activation = None;
        if let Some(commit) = binding.preference.take() {
            binding.host_revision = Some(commit.after);
        }
        binding.intent_revision = binding.intent_revision.checked_add(1).ok_or(Issue::Stale)?;
        Ok(Self {
            snapshot,
            binding,
            candidate: Box::new(candidate),
            original: image.original().to_vec(),
            group,
            member,
        })
    }
}
