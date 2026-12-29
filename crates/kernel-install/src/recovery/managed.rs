//! Sealed inputs for offline re-audit. A replay must derive its own requests
//! from the saved YAML, reproduce the exact JSON and pass a new self-check.
//! Never deserialize a build receipt, permission or verified selection.
use super::{
    codec::{launch, put, take, CONTEXT, DOCUMENT},
    SealedSnapshot, Store,
};
use crate::{invalid, CheckedConfig, ProbedBuild};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, io, sync::Arc};
use zephyr_kernel::managed::{
    AuditedConfig, BoundRules, PendingRules, ProviderFormat, ProviderKey, ProviderPlan,
    ProviderSource, Providers, RuleBehavior, RuleFormat, RuleKey, Selection, VerifiedSelection,
};

const MAGIC: &[u8] = b"zephyr/managed/v1";
const PROVIDERS: usize = 32 * 1024 * 1024;
const RULES: usize = 128 * 1024 * 1024;
type Digest = [u8; 32];
type Assets = BTreeMap<Digest, Arc<[u8]>>;

fn scoped(scope: Digest, fields: &[&str], detour: Option<&str>) -> Digest {
    let mut hash = Sha256::new();
    hash.update(MAGIC);
    hash.update(scope);
    hash.update([u8::from(detour.is_some())]);
    for field in fields.iter().copied().chain(detour) {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    hash.finalize().into()
}

const fn behavior(value: RuleBehavior) -> &'static str {
    match value {
        RuleBehavior::Domain => "domain",
        RuleBehavior::IpCidr => "ip-cidr",
        RuleBehavior::Classical => "classical",
    }
}

fn provider_id(key: &ProviderKey) -> Digest {
    let (kind, origin) = match &key.source {
        ProviderSource::File(path) => ("file", path),
        ProviderSource::Http(url) => ("http", url),
    };
    let (format, mode) = match key.format {
        ProviderFormat::Proxies => ("proxies", ""),
        ProviderFormat::Yaml(value) => ("yaml", behavior(value)),
        ProviderFormat::Text(value) => ("text", behavior(value)),
    };
    scoped(
        key.scope,
        &["provider", &key.profile_id, kind, origin, format, mode],
        key.detour.as_deref(),
    )
}

fn rule_id(key: &RuleKey) -> Digest {
    let format = match key.format {
        RuleFormat::Source => "json",
        RuleFormat::Binary => "srs",
    };
    scoped(
        key.scope,
        &["rule", &key.profile_id, &key.url, format],
        key.detour.as_deref(),
    )
}

fn write_assets(out: &mut Vec<u8>, assets: &Assets, mut budget: usize) -> io::Result<()> {
    let count = u32::try_from(assets.len()).map_err(|_size| invalid())?;
    out.extend_from_slice(&count.to_be_bytes());
    for (id, body) in assets {
        budget = budget.checked_sub(body.len()).ok_or_else(invalid)?;
        if body.is_empty() {
            return Err(invalid());
        }
        out.extend_from_slice(id);
        put(out, body)?;
    }
    Ok(())
}

fn read_assets(input: &mut &[u8], mut budget: usize, limit: u32) -> io::Result<Assets> {
    let (count, rest) = input.split_first_chunk::<4>().ok_or_else(invalid)?;
    let entries = u32::from_be_bytes(*count);
    if entries > limit {
        return Err(invalid());
    }
    *input = rest;
    let mut assets = Assets::new();
    for _ in 0..entries {
        let (id, next) = input.split_first_chunk::<32>().ok_or_else(invalid)?;
        *input = next;
        let body = take(input, budget)?;
        budget -= body.len();
        if assets.insert(*id, Arc::from(body)).is_some() {
            return Err(invalid());
        }
    }
    Ok(assets)
}

fn bind<K: Clone + Ord, V>(
    keys: &BTreeMap<K, V>,
    assets: &Assets,
    identify: fn(&K) -> Digest,
) -> io::Result<BTreeMap<K, Arc<[u8]>>> {
    if keys.len() != assets.len() {
        return Err(invalid());
    }
    keys.keys()
        .map(|key| {
            let data = assets.get(&identify(key)).ok_or_else(invalid)?;
            Ok((key.clone(), Arc::clone(data)))
        })
        .collect()
}

fn rule_files(audit: &AuditedConfig) -> io::Result<Assets> {
    if audit.manifest().len() != audit.files().len() {
        return Err(invalid());
    }
    audit
        .manifest()
        .iter()
        .map(|(key, (_, name))| {
            let file = audit.files().get(name).ok_or_else(invalid)?;
            Ok((rule_id(key), Arc::clone(file)))
        })
        .collect()
}

/// Host context holds conditional settings, approvals, selection intent and
/// injection parameters. The original document is never a rendered export.
pub struct ManagedSource<'a> {
    pub original: &'a [u8],
    pub effective: &'a str,
    pub context: &'a [u8],
    pub providers: &'a BTreeMap<ProviderKey, Arc<[u8]>>,
}

impl ManagedSource<'_> {
    pub fn seal(
        &self,
        checked: &CheckedConfig,
        audit: &AuditedConfig,
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<SealedSnapshot> {
        let build = checked.managed_build(audit)?;
        if self.providers.len() != audit.providers().len()
            || Digest::from(Sha256::digest(self.effective.as_bytes())) != audit.source_revision()
        {
            return Err(invalid());
        }
        let mut providers = Assets::new();
        for (request, (_, digest)) in audit.providers() {
            let body = self.providers.get(request).ok_or_else(invalid)?;
            if &Digest::from(Sha256::digest(body)) != digest {
                return Err(invalid());
            }
            providers.insert(provider_id(request), Arc::clone(body));
        }
        self.encode(
            build,
            audit.profile_id(),
            audit.bytes(),
            (&providers, &rule_files(audit)?),
            key,
            id,
        )
    }

    /// A routed delivery has no side files or fetchable sources. Keep the
    /// original YAML, the projection input and the exact checked JSON.
    #[cfg(feature = "xray")]
    pub fn seal_routed(
        &self,
        checked: &CheckedConfig,
        audit: &zephyr_kernel::xray::render::Audited,
        profile: &str,
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<SealedSnapshot> {
        if !self.providers.is_empty()
            || Digest::from(Sha256::digest(self.effective.as_bytes())) != audit.source_revision()
        {
            return Err(invalid());
        }
        let empty = Assets::new();
        self.encode(
            checked.routed_build(audit)?,
            profile,
            audit.bytes(),
            (&empty, &empty),
            key,
            id,
        )
    }

    fn encode(
        &self,
        build: &ProbedBuild,
        profile: &str,
        delivered: &[u8],
        (providers, rules): (&Assets, &Assets),
        key: &[u8; 32],
        id: [u8; 16],
    ) -> io::Result<SealedSnapshot> {
        let mut bytes = MAGIC.to_vec();
        for (field, limit) in [
            (launch(&build.build)?.as_slice(), CONTEXT),
            (build.evidence.recovery_evidence()?.as_slice(), CONTEXT),
            (profile.as_bytes(), CONTEXT),
            (self.context, CONTEXT),
            (self.original, DOCUMENT),
            (self.effective.as_bytes(), DOCUMENT),
            (delivered, DOCUMENT),
        ] {
            if field.is_empty() || field.len() > limit {
                return Err(invalid());
            }
            put(&mut bytes, field)?;
        }
        write_assets(&mut bytes, providers, PROVIDERS)?;
        write_assets(&mut bytes, rules, RULES)?;
        SealedSnapshot::seal(key, id, bytes)?.pin(&build.build)
    }
}

/// Only the encrypted snapshot can construct this value. Saved commands and
/// files are comparison data and are never used as paths or executed.
pub struct ManagedImage {
    build: Vec<u8>,
    evidence: Vec<u8>,
    profile: String,
    context: Vec<u8>,
    original: Vec<u8>,
    effective: String,
    delivered: Vec<u8>,
    providers: Assets,
    rules: Assets,
}

/// The authenticated image determines the recovery protocol. Never use the
/// new profile's format to guess how to restore the displaced process.
pub enum ExtensionImage {
    Native(crate::NativeImage),
    Managed(ManagedImage),
}

impl ExtensionImage {
    pub fn open(store: &Store, key: &[u8; 32], id: [u8; 16]) -> io::Result<Self> {
        crate::check_native_privileges()?;
        Self::decode(&store.read_snapshot(key, id)?)
    }

    pub(crate) fn decode(bytes: &[u8]) -> io::Result<Self> {
        if bytes.starts_with(MAGIC) {
            ManagedImage::decode(bytes).map(Self::Managed)
        } else {
            // The native decoder requires its own complete version header.
            crate::NativeImage::decode(bytes).map(Self::Native)
        }
    }
}

impl ManagedImage {
    pub fn open(store: &Store, key: &[u8; 32], id: [u8; 16]) -> io::Result<Self> {
        Self::decode(&store.read_snapshot(key, id)?)
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut input = bytes.strip_prefix(MAGIC).ok_or_else(invalid)?;
        let text = |field: &[u8]| {
            std::str::from_utf8(field)
                .map(str::to_owned)
                .map_err(|_utf8| invalid())
        };
        let image = Self {
            build: take(&mut input, CONTEXT)?.to_vec(),
            evidence: take(&mut input, CONTEXT)?.to_vec(),
            profile: text(take(&mut input, CONTEXT)?)?,
            context: take(&mut input, CONTEXT)?.to_vec(),
            original: take(&mut input, DOCUMENT)?.to_vec(),
            effective: text(take(&mut input, DOCUMENT)?)?,
            delivered: take(&mut input, DOCUMENT)?.to_vec(),
            providers: read_assets(&mut input, PROVIDERS, 512)?,
            rules: read_assets(&mut input, RULES, 256)?,
        };
        if !input.is_empty() {
            return Err(invalid());
        }
        Ok(image)
    }

    #[must_use]
    pub fn profile(&self) -> &str {
        &self.profile
    }
    #[must_use]
    pub fn context(&self) -> &[u8] {
        &self.context
    }
    #[must_use]
    pub fn original(&self) -> &[u8] {
        &self.original
    }
    #[must_use]
    pub fn effective(&self) -> &str {
        &self.effective
    }

    /// Reject changed launch material, platform or grants before executing
    /// even the version probe. Compare fresh capabilities before rendering.
    pub fn probe(
        &self,
        build: crate::VerifiedBuild,
        active: &dyn Fn() -> bool,
    ) -> io::Result<ProbedBuild> {
        crate::probe::check_active(active)?;
        self.probe_opened(build.open_verified()?, active)
    }

    /// The live installation receipt supplies the pins. Inspect the executable
    /// from that same complete verification before running the fresh probe.
    pub fn probe_receipt(
        &self,
        root: &std::path::Path,
        expected: &zephyr_kernel::BuildIdentity,
        receipt: &crate::BuildReceipt,
        active: &dyn Fn() -> bool,
    ) -> io::Result<ProbedBuild> {
        crate::probe::check_active(active)?;
        let opened = crate::VerifiedBuild::reopen_files(root, expected, Some(receipt))?;
        self.probe_opened(opened, active)
    }

    fn probe_opened(
        &self,
        opened: crate::OpenedBuild,
        active: &dyn Fn() -> bool,
    ) -> io::Result<ProbedBuild> {
        if self.build != launch(&opened.build)? {
            return Err(invalid());
        }
        let probed = opened.probe_recovery_if(&self.evidence, active)?;
        if self.evidence != probed.evidence.recovery_evidence()? {
            return Err(invalid());
        }
        Ok(probed)
    }

    /// Use the archived socket name only as comparison data. The caller
    /// supplies a new private endpoint. Reproduce every other byte before
    /// passing the new delivery to the native checker.
    #[cfg(feature = "xray")]
    pub fn recheck_routed(
        &self,
        build: ProbedBuild,
        audit: &zephyr_kernel::xray::render::Audited,
        active: &dyn Fn() -> bool,
    ) -> io::Result<CheckedConfig> {
        if self.build != launch(&build.build)?
            || self.evidence != build.evidence.recovery_evidence()?
            || !self.rules.is_empty()
            || !self.providers.is_empty()
            || Digest::from(Sha256::digest(self.effective.as_bytes())) != audit.source_revision()
            || !rotated_socket(&self.delivered, audit.bytes())
        {
            return Err(invalid());
        }
        build.check_xray(audit, active)
    }

    pub fn providers(&self, plan: ProviderPlan) -> io::Result<Providers> {
        let contents = bind(plan.requests(), &self.providers, provider_id)?;
        plan.bind(contents).map_err(|_source| invalid())
    }

    pub fn rules(&self, pending: PendingRules) -> io::Result<BoundRules> {
        let contents = bind(pending.requests(), &self.rules, rule_id)?;
        pending.bind(contents).map_err(|_rule| invalid())
    }

    pub fn replay(
        &self,
        pending: PendingRules,
        pairs: &[Selection<'_>],
        secret: &str,
    ) -> io::Result<(AuditedConfig, Vec<VerifiedSelection>)> {
        self.rules(pending)?
            .replay(pairs, secret, &self.delivered)
            .map_err(|_audit| invalid())
    }

    pub fn recheck(
        self,
        build: ProbedBuild,
        audit: &AuditedConfig,
        active: &dyn Fn() -> bool,
    ) -> io::Result<CheckedConfig> {
        self.verify_audit(audit, true)?;
        if self.build != launch(&build.build)?
            || self.evidence != build.evidence.recovery_evidence()?
        {
            return Err(invalid());
        }
        build.check_managed(audit, active)
    }

    /// Verify the archived delivery first, then accept only a host-credential
    /// rotation that keeps the audited source, build and attachments identical.
    pub fn recheck_rotated(
        self,
        build: ProbedBuild,
        archived: &AuditedConfig,
        current: &AuditedConfig,
        active: &dyn Fn() -> bool,
    ) -> io::Result<CheckedConfig> {
        self.verify_audit(archived, true)?;
        self.verify_audit(current, false)?;
        if archived.effective_output() != current.effective_output()
            || archived.source_revision() != current.source_revision()
            || archived.profile_id() != current.profile_id()
            || archived.build() != current.build()
            || archived.files() != current.files()
        {
            return Err(invalid());
        }
        if self.build != launch(&build.build)?
            || self.evidence != build.evidence.recovery_evidence()?
        {
            return Err(invalid());
        }
        build.check_managed(current, active)
    }

    fn verify_audit(&self, audit: &AuditedConfig, delivered: bool) -> io::Result<()> {
        if self.profile != audit.profile_id()
            || Digest::from(Sha256::digest(self.effective.as_bytes())) != audit.source_revision()
            || (delivered && self.delivered != audit.bytes())
            || self.rules != rule_files(audit)?
            || self.providers.len() != audit.providers().len()
            || audit.providers().iter().any(|(key, (_, digest))| {
                self.providers
                    .get(&provider_id(key))
                    .is_none_or(|data| Digest::from(Sha256::digest(data)) != *digest)
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(feature = "xray")]
fn rotated_socket(archived: &[u8], fresh: &[u8]) -> bool {
    use serde_json::Value;
    let (Ok(mut old), Ok(new)) = (
        serde_json::from_slice::<Value>(archived),
        serde_json::from_slice::<Value>(fresh),
    ) else {
        return false;
    };
    match (old.pointer_mut("/api/listen"), new.pointer("/api/listen")) {
        (Some(Value::String(previous)), Some(Value::String(next))) if previous != next => {
            previous.clone_from(next);
            serde_json::to_vec(&old).is_ok_and(|bytes| bytes == fresh)
        }
        (None, None) => archived == fresh,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "xray")]
    #[test]
    fn replay_can_only_rotate_the_private_address() {
        let old = br#"{"api":{"listen":"/old"},"target":1}"#;
        assert!(rotated_socket(
            old,
            br#"{"api":{"listen":"/new"},"target":1}"#
        ));
        assert!(!rotated_socket(old, old));
        assert!(!rotated_socket(
            old,
            br#"{"api":{"listen":"/new"},"target":2}"#
        ));
        assert!(!rotated_socket(old, br#"{"target":1}"#));
        assert!(rotated_socket(br#"{"target":1}"#, br#"{"target":1}"#));
    }

    #[test]
    fn offline_keys_reject_different_scopes_formats_and_missing_bodies() -> io::Result<()> {
        let key = ProviderKey {
            profile_id: "A".to_owned(),
            scope: [3; 32],
            source: ProviderSource::Http("https://example.invalid/a".to_owned()),
            format: ProviderFormat::Proxies,
            detour: None,
        };
        let contents = Assets::from([(provider_id(&key), Arc::from(b"snapshot".as_slice()))]);
        let resolve = |k| bind(&BTreeMap::from([(k, ())]), &contents, provider_id);
        assert_eq!(
            resolve(key.clone())?
                .get(&key)
                .ok_or_else(invalid)?
                .as_ref(),
            b"snapshot"
        );
        for changed in [
            ProviderKey {
                scope: [2; 32],
                ..key.clone()
            },
            ProviderKey {
                profile_id: "B".to_owned(),
                ..key.clone()
            },
            ProviderKey {
                source: ProviderSource::File("https://example.invalid/a".to_owned()),
                ..key.clone()
            },
            ProviderKey {
                format: ProviderFormat::Text(RuleBehavior::Domain),
                ..key.clone()
            },
            ProviderKey {
                detour: Some(String::new()),
                ..key
            },
        ] {
            assert!(resolve(changed).is_err());
        }
        assert!(bind(&BTreeMap::<RuleKey, ()>::new(), &contents, rule_id).is_err());
        Ok(())
    }

    #[test]
    fn reject_partial_duplicate_excess_and_trailing_image_data() -> io::Result<()> {
        let mut data = MAGIC.to_vec();
        for _ in 0..7 {
            put(&mut data, b"item")?;
        }
        let files = Assets::from([([1; 32], Arc::from(b"asset".as_slice()))]);
        let mut encoded = Vec::new();
        write_assets(&mut encoded, &files, 5)?;
        assert!(read_assets(&mut encoded.as_slice(), 4, 1).is_err());
        assert!(read_assets(&mut encoded.as_slice(), 5, 0).is_err());
        data.extend_from_slice(&encoded);
        data.extend_from_slice(&encoded);
        assert!(matches!(
            ExtensionImage::decode(&data)?,
            ExtensionImage::Managed(_)
        ));
        let mut unknown = data.clone();
        *unknown.first_mut().ok_or_else(invalid)? = 0;
        assert!(ExtensionImage::decode(&unknown).is_err());
        for end in 0..data.len() {
            assert!(ExtensionImage::decode(data.get(..end).ok_or_else(invalid)?).is_err());
        }
        data.push(0);
        assert!(ManagedImage::decode(&data).is_err());
        encoded.extend_from_within(4..);
        encoded
            .get_mut(..4)
            .ok_or_else(invalid)?
            .copy_from_slice(&2_u32.to_be_bytes());
        assert!(read_assets(&mut encoded.as_slice(), 10, 2).is_err());
        Ok(())
    }
}
