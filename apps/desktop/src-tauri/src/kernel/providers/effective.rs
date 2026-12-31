//! Equality here authorizes skipping work only for an independently observed,
//! still-current generation. Never substitute an equivalent audit for bytes.
use super::{
    managed,
    render::{Render, Snapshot},
    Failure, Freshness, Input, Key, ProviderKey, RuleKey, Store,
};
use crate::kernel::state::RunRef;
use std::{collections::BTreeMap, ffi::OsString, sync::Arc};
use zephyr_kernel::RenderReport;
use zephyr_kernel_install::ProbeEvidence;

/// Host-prepared effective arguments, before generation-specific staging paths.
#[derive(Default, PartialEq, Eq, Clone)]
pub struct Launch {
    pub elevated: bool,
    pub arguments: Vec<OsString>,
}

/// No Debug or serialization. This is a receipt for comparison, never a
/// serialized hash supplied by a client or a permission to launch.
#[derive(PartialEq, Eq)]
pub struct Effective {
    output: [u8; 32],
    profile: String,
    scope: [u8; 32],
    evidence: ProbeEvidence,
    approval: Option<[u8; 32]>,
    launch: Launch,
    remember: bool,
    selections: Vec<managed::VerifiedSelection>,
    providers: BTreeMap<ProviderKey, [u8; 32]>,
    rules: BTreeMap<RuleKey, String>,
}

impl Effective {
    pub(super) fn new(
        audit: &managed::AuditedConfig,
        choices: &[managed::VerifiedSelection],
        input: &Input,
        scope: [u8; 32],
        evidence: ProbeEvidence,
    ) -> Self {
        Self {
            output: audit.effective_output(),
            profile: audit.profile_id().to_owned(),
            scope,
            evidence,
            approval: input.approved_native_revision,
            launch: input.launch.clone(),
            remember: audit.remember_selections(),
            selections: choices
                .iter()
                .filter(|choice| choice.pair().requires_restore())
                .cloned()
                .collect(),
            providers: audit
                .providers()
                .iter()
                .map(|(key, (_, digest))| (key.clone(), *digest))
                .collect(),
            // Filenames bind the complete scoped key and exact body digest.
            rules: audit
                .manifest()
                .iter()
                .map(|(key, (_, path))| (key.clone(), path.clone()))
                .collect(),
        }
    }
}

/// The supervisor must supply a fresh observation at preparation and admission.
pub struct Running {
    pub run: RunRef,
    pub effective: Arc<Effective>,
    pub healthy: bool,
    pub repair_pending: bool,
}

impl Running {
    pub(super) fn permits(&self, current: Option<RunRef>, effective: &Arc<Effective>) -> bool {
        current == Some(self.run)
            && self.healthy
            && !self.repair_pending
            && &self.effective == effective
    }
}

/// Keep the new report and mapping for metadata publication. This variant
/// deliberately has no launch receipt and cannot be spawned.
pub struct Retention {
    run: RunRef,
    render: Arc<Render>,
    freshness: Freshness,
}

impl Snapshot {
    pub(super) fn retain(
        &self,
        store: &Store,
        current: Option<RunRef>,
        observed: &Running,
    ) -> Option<Retention> {
        if !observed.permits(current, &self.render.effective) {
            return None;
        }
        let freshness = Freshness::capture(self.providers.0.values().chain(self.rules.0.values()));
        freshness.require(false).ok()?;
        // The observed receipt covers the exact scoped keys and contents of
        // both batches. Preserve the new fetch times, subject to the same
        // sequence checks as a newly validated delivery.
        self.providers.promote(store, Key::Provider);
        self.rules.promote(store, Key::Rule);
        store.cache.remember(&self.render);
        Some(Retention {
            freshness,
            run: observed.run,
            render: Arc::clone(&self.render),
        })
    }
}

impl Retention {
    pub(crate) fn audited(&self) -> &managed::AuditedConfig {
        &self.render.template
    }

    pub fn revalidate(&self, observed: &Running) -> Result<&RenderReport, Failure> {
        if !observed.permits(Some(self.run), &self.render.effective) {
            return Err(Failure::StaleRun);
        }
        self.freshness.require(false)?;
        Ok(self.render.template.report())
    }
}
