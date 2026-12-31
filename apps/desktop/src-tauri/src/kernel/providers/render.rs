//! Process-local, one-entry render cache. A hit may reuse an audit only.
//! It grants neither permission to start nor evidence about a running process.
use super::{
    managed, work, Active, Batch, Effective, Failure, Input, Issue, Key, Policy, ProviderKey,
    ProviderPlan, RuleKey, Store, PROVIDER_BYTES, RULE_BYTES,
};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use zephyr_kernel_install::ProbeEvidence;

// The immutable injected YAML covers effective preferences, platform-specific
// injections and ports. The translator and policy are fixed by this executable.
// Keep structural boundaries (including optional approvals and proof fields),
// not a concatenation of user-controlled strings. Payloads are checked below.
#[derive(PartialEq, Eq)]
pub(super) struct KeyInputs {
    pub(super) input: Arc<Input>,
    pub(super) profile: String,
    pub(super) scope: [u8; 32],
    pub(super) evidence: ProbeEvidence,
}

pub(super) struct Render {
    pub(super) choices: Arc<[managed::VerifiedSelection]>,
    key: KeyInputs,
    pub(super) template: managed::AuditedConfig,
    pub(super) effective: Arc<Effective>,
}

#[derive(Default)]
pub(super) struct Cache(Mutex<Option<Arc<Render>>>);

impl Cache {
    fn last(&self) -> Option<Arc<Render>> {
        self.0.lock().ok()?.clone()
    }

    pub(super) fn remember(&self, rendered: &Arc<Render>) {
        if let Ok(mut slot) = self.0.lock() {
            let displaced = slot.replace(Arc::clone(rendered));
            drop(slot);
            drop(displaced);
        }
    }
}

pub(super) struct Snapshot {
    pub(super) render: Arc<Render>,
    pub(super) providers: Batch<ProviderKey>,
    pub(super) rules: Batch<RuleKey>,
}

fn requests<K: Ord + Clone, V>(
    manifest: &BTreeMap<K, (managed::FetchPolicy, V)>,
) -> BTreeMap<K, managed::FetchPolicy> {
    manifest
        .iter()
        .map(|(k, (policy, _))| (k.clone(), *policy))
        .collect()
}

impl Render {
    fn same_providers(&self, batch: &Batch<ProviderKey>) -> bool {
        let manifest = self.template.providers();
        manifest.len() == batch.0.len()
            && manifest.iter().all(|(key, (_, digest))| {
                batch.0.get(key).is_some_and(|item| {
                    <[u8; 32]>::from(Sha256::digest(&item.sample.bytes)) == *digest
                })
            })
    }

    fn same_rules(&self, batch: &Batch<RuleKey>) -> bool {
        batch.matches(&self.template)
    }
}

impl Batch<RuleKey> {
    fn matches(&self, template: &managed::AuditedConfig) -> bool {
        let manifest = template.manifest();
        manifest.len() == self.0.len()
            && manifest.iter().all(|(key, (_, path))| {
                let Some(previous) = template.files().get(path) else {
                    return false;
                };
                self.0.get(key).is_some_and(|item| {
                    Arc::ptr_eq(&item.sample.bytes, previous) || item.sample.bytes == *previous
                })
            })
    }
}

impl KeyInputs {
    fn speed(&self) -> Option<managed::SpeedTest<'_>> {
        self.input.speed.as_ref().map(super::Speed::proof)
    }

    pub(super) fn collect(&self) -> Result<ProviderPlan, Issue> {
        ProviderPlan::collect_with_speed(
            &self.input.source,
            &self.profile,
            self.scope,
            self.speed().as_ref(),
        )
        .map_err(Issue::Source)
    }

    pub(super) fn translate(
        &self,
        providers: managed::Providers,
    ) -> Result<managed::PendingRules, Issue> {
        let input = &self.input;
        let host = managed::Host {
            controller_port: input.controller_port,
            secret: &input.secret,
            profile_id: &self.profile,
        };
        let speed = self.speed();
        let trust = if input.approved_native_revision.is_some_and(|revision| {
            revision == <[u8; 32]>::from(Sha256::digest(input.source.as_bytes()))
        }) {
            managed::NativeTrust::ApprovedSnapshot
        } else {
            managed::NativeTrust::Unconfirmed
        };
        managed::prepare(
            &input.source,
            self.evidence.features(),
            providers,
            trust,
            &host,
            speed.as_ref(),
            self.scope,
        )
        .map_err(Issue::Prepare)
    }

    fn finish(
        self,
        pending: managed::PendingRules,
        rules: &Batch<RuleKey>,
    ) -> Result<Render, Issue> {
        let bound = pending.bind(rules.contents()).map_err(Issue::Rule)?;
        let (template, choices) = match &self.input.selections {
            #[cfg(target_os = "linux")]
            super::Selections::Routed(_) => return Err(Issue::Check),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            super::Selections::Profile(saved) => {
                let pair = saved
                    .as_ref()
                    .map(|(group, member)| (group.as_deref(), member.as_str()));
                let (audit, verified) = bound.finish_profile(pair).map_err(Issue::Audit)?;
                (audit, verified.into())
            }
            super::Selections::Managed(existing) => (
                bound.finish(existing).map_err(Issue::Audit)?,
                Arc::clone(existing),
            ),
            super::Selections::Bundled(live) => {
                let (audit, verified) = bound.finish_bundled(live).map_err(Issue::Audit)?;
                (audit, verified.into())
            }
        };
        if self.input.launch.elevated && super::hosted_tun(&template).is_none() {
            return Err(Issue::Audit(managed::AuditIssue::Listener(
                zephyr_kernel::ImpactCode::ProtectionLost,
            )));
        }
        let effective = Arc::new(Effective::new(
            &template,
            &choices,
            &self.input,
            self.scope,
            self.evidence.clone(),
        ));
        Ok(Render {
            choices,
            effective,
            key: self,
            template,
        })
    }
}

impl Store {
    /// Only unchanged, already audited attachments may renew their cache
    /// entries. Changed bytes need fresh compilation and native self-check.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(crate) async fn rules_changed(
        &self,
        policy: Arc<Policy>,
        run: crate::kernel::state::RunRef,
        audit: Arc<managed::AuditedConfig>,
    ) -> Result<bool, Issue> {
        if policy.run() != Some(run) || audit.profile_id() != policy.profile {
            return Err(Failure::StaleRun.into());
        }
        policy.current()?;
        let wanted = requests(audit.manifest());
        let batch = self.batch(&policy, &wanted, Key::Rule, RULE_BYTES).await?;
        let (identical, checked) =
            tokio::task::spawn_blocking(move || (batch.matches(&audit), batch))
                .await
                .map_err(|_join| Failure::Cancelled)?;
        policy.current()?;
        super::Freshness::capture(checked.0.values()).require(false)?;
        if identical {
            checked.promote(self, Key::Rule);
        }
        Ok(!identical)
    }

    /// The installer checks all files and permissions before accepting this
    /// process-local receipt for another operation.
    pub(crate) fn probe_evidence(&self) -> Option<ProbeEvidence> {
        self.cache.last().map(|prior| prior.key.evidence.clone())
    }

    pub(super) async fn render(
        &self,
        policy: &Arc<Policy>,
        input: &Arc<Input>,
        evidence: &ProbeEvidence,
        active: &Active,
    ) -> Result<Snapshot, Issue> {
        let inputs = KeyInputs {
            input: Arc::clone(input),
            profile: policy.profile.clone(),
            scope: policy.scope,
            evidence: evidence.clone(),
        };
        let last = self.cache.last();
        let (key, prior, plan, sources) = work(active, move || {
            if let Some(prior) = last.filter(|render| render.key == inputs) {
                let sources = requests(prior.template.providers());
                Ok((inputs, Some(prior), None, sources))
            } else {
                let plan = inputs.collect()?;
                let sources = plan.requests().clone();
                Ok((inputs, None, Some(plan), sources))
            }
        })
        .await?;
        let downloaded = self
            .batch(policy, &sources, Key::Provider, PROVIDER_BYTES)
            .await?;
        // A changed provider can change the set of rule references. Do not
        // contact the previous rule origins until all providers match.
        let (providers, reusable) = work(active, move || {
            let reusable = prior.filter(|old| old.same_providers(&downloaded));
            Ok((downloaded, reusable))
        })
        .await?;
        let prefetched = if let Some(old) = reusable {
            let wanted = requests(old.template.manifest());
            let batch = self.batch(policy, &wanted, Key::Rule, RULE_BYTES).await?;
            let (render, rules, identical) = work(active, move || {
                let identical = old.same_rules(&batch);
                Ok((old, batch, identical))
            })
            .await?;
            if identical {
                return Ok(Snapshot {
                    render,
                    providers,
                    rules,
                });
            }
            Some((wanted, rules))
        } else {
            None
        };
        let (checked_key, pending, bound) = work(active, move || {
            let collected = match plan {
                Some(value) => value,
                None => key.collect()?,
            };
            if collected.requests() != &sources {
                return Err(Failure::Policy.into());
            }
            let bound = collected
                .bind(providers.contents())
                .map_err(Issue::Source)?;
            let pending = key.translate(bound)?;
            Ok((key, pending, providers))
        })
        .await?;
        let rules = match prefetched {
            Some((wanted, rules)) if &wanted == pending.requests() => rules,
            _ => {
                self.batch(policy, pending.requests(), Key::Rule, RULE_BYTES)
                    .await?
            }
        };
        work(active, move || {
            let render = Arc::new(checked_key.finish(pending, &rules)?);
            Ok(Snapshot {
                render,
                providers: bound,
                rules,
            })
        })
        .await
    }
}
