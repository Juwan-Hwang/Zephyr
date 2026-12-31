//! Plan the inputs before conversion. An HTTP cache path in a subscription
//! never grants file access. The desktop checks file containment and network
//! policy again while reading each scoped request.
use super::{INVALID, MAX_BYTES};
use crate::singbox::{
    render::{Providers, TranslationIssue},
    rules::snapshot,
};
use serde_yaml::Value;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuleBehavior {
    Domain,
    IpCidr,
    Classical,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProviderFormat {
    Proxies,
    Yaml(RuleBehavior),
    Text(RuleBehavior),
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProviderSource {
    Http(String),
    File(String),
}

/// May contain credentials. Not serializable or printable.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProviderKey {
    pub profile_id: String,
    pub scope: [u8; 32],
    pub source: ProviderSource,
    pub format: ProviderFormat,
    pub detour: Option<String>,
}

/// Zero-based declaration in the original mapping. Neither the name nor the
/// URL can appear in this diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderRef {
    Proxy(usize),
    Rule(usize),
}

/// A single batch needs every alias. Use the earliest refresh and the
/// strictest HTTP budget, including when repeating a cached render.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchPolicy {
    pub interval: Duration,
    pub max_bytes: u64,
    /// None for generated geo lists without a provider declaration.
    pub declaration: Option<ProviderRef>,
}

impl FetchPolicy {
    pub(in crate::singbox) fn combine(&mut self, other: Self) {
        self.interval = self.interval.min(other.interval);
        if (other.max_bytes, other.declaration) < (self.max_bytes, self.declaration) {
            self.max_bytes = other.max_bytes;
            self.declaration = other.declaration;
        }
    }
}

pub type ProviderManifest = BTreeMap<ProviderKey, (FetchPolicy, [u8; 32])>;

pub struct ProviderPlan {
    source: Value,
    revision: [u8; 32],
    requests: BTreeMap<ProviderKey, FetchPolicy>,
    names: Vec<(String, ProviderKey)>,
}

pub(in crate::singbox) struct Snapshot {
    pub source: Value,
    pub revision: [u8; 32],
    pub manifest: ProviderManifest,
}

/// Zero and absence mean no additional per-source limit. Never truncate
/// input to fit, as that could split a rule or silently drop a rejection.
pub(in crate::singbox) fn size_limit(node: &Value) -> Option<u64> {
    match node.get("size-limit").map_or(Some(0), Value::as_u64) {
        Some(0) => Some(u64::MAX),
        Some(limit) if i64::try_from(limit).is_ok() => Some(limit),
        _ => None,
    }
}

fn file_path(raw: &str) -> Result<String, TranslationIssue> {
    let path = raw.strip_prefix("./").unwrap_or(raw);
    if path.len() > 4096
        || path.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || part.ends_with([' ', '.'])
                || part.contains([':', '\\'])
                || part.chars().any(char::is_control)
        })
    {
        return Err(INVALID);
    }
    Ok(path.to_owned())
}

fn input(node: &Value) -> Result<ProviderSource, TranslationIssue> {
    if node.get("payload").is_some()
        || node.get("header").is_some()
        || node.get("headers").is_some()
    {
        return Err(INVALID);
    }
    match node.get("type").and_then(Value::as_str) {
        Some("file") if node.get("url").is_none() && node.get("proxy").is_none() => {
            Ok(ProviderSource::File(file_path(
                node.get("path").and_then(Value::as_str).ok_or(INVALID)?,
            )?))
        }
        Some("http") => {
            let raw = node
                .get("url")
                .and_then(Value::as_str)
                .filter(|v| {
                    v.len() <= 8192
                        && !v
                            .chars()
                            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
                })
                .ok_or(INVALID)?;
            let url = url::Url::parse(raw).map_err(|_error| INVALID)?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.has_host()
                || url.fragment().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(INVALID);
            }
            Ok(ProviderSource::Http(raw.to_owned()))
        }
        _ => Err(INVALID),
    }
}

fn format(node: &Value, proxies: bool) -> Result<Option<ProviderFormat>, TranslationIssue> {
    if node.get("type").and_then(Value::as_str) == Some("inline") {
        return Ok(None);
    }
    if proxies {
        return Ok(Some(ProviderFormat::Proxies));
    }
    let syntax = node
        .get("format")
        .map_or(Some("yaml"), Value::as_str)
        .ok_or(INVALID)?;
    if matches!(syntax, "srs" | "sing-box-json" | "mrs") {
        // The final rule-set pass checks the generated URLs and formats.
        return Ok(None);
    }
    let behavior = match node
        .get("behavior")
        .map_or(Some("classical"), Value::as_str)
    {
        Some("domain") => RuleBehavior::Domain,
        Some("ipcidr") => RuleBehavior::IpCidr,
        Some("classical") => RuleBehavior::Classical,
        _ => return Err(INVALID),
    };
    match syntax {
        "yaml" => Ok(Some(ProviderFormat::Yaml(behavior))),
        "text" => Ok(Some(ProviderFormat::Text(behavior))),
        _ => Err(INVALID),
    }
}

impl ProviderPlan {
    pub fn collect(
        text: &str,
        profile_id: &str,
        scope: [u8; 32],
    ) -> Result<Self, TranslationIssue> {
        Self::collect_with_speed(text, profile_id, scope, None)
    }

    pub fn collect_with_speed(
        text: &str,
        profile_id: &str,
        scope: [u8; 32],
        speed: Option<&crate::singbox::speed::SpeedTest<'_>>,
    ) -> Result<Self, TranslationIssue> {
        if profile_id.trim().is_empty()
            || profile_id.len() > 256
            || profile_id.chars().any(char::is_control)
        {
            return Err(INVALID);
        }
        let source = crate::singbox::render::document(text)?;
        // A subscription marker cannot authorize even the first request.
        if let Some(proof) = speed {
            crate::singbox::speed::owned(&source, proof).map_err(|_issue| INVALID)?;
        } else if let Some(groups) = source.get("proxy-groups") {
            for group in groups.as_sequence().ok_or(INVALID)? {
                if super::host_group(group)? {
                    return Err(INVALID);
                }
            }
        }
        let used = super::consumers(&source)?;
        let referenced = snapshot::referenced(&source)?;
        let mut public = BTreeSet::from(["DIRECT", "GLOBAL"]);
        for kind in ["proxies", "proxy-groups"] {
            public.extend(
                source
                    .get(kind)
                    .and_then(Value::as_sequence)
                    .into_iter()
                    .flatten()
                    .filter_map(|node| node.get("name")?.as_str()),
            );
        }
        let mut requests = BTreeMap::<ProviderKey, FetchPolicy>::new();
        let mut names = Vec::new();
        for (key, proxies) in [("proxy-providers", true), ("rule-providers", false)] {
            let Some(value) = source.get(key) else {
                continue;
            };
            for (index, (id, node)) in value
                .as_mapping()
                .filter(|m| m.len() <= 256)
                .ok_or(INVALID)?
                .iter()
                .enumerate()
            {
                let tag = id.as_str().filter(|v| !v.is_empty()).ok_or(INVALID)?;
                if (proxies && !used.contains(&index)) || (!proxies && !referenced.contains(tag)) {
                    continue;
                }
                let Some(format) = format(node, proxies)? else {
                    continue;
                };
                let detour = node
                    .get("proxy")
                    .map(|v| {
                        v.as_str()
                            .filter(|s| public.contains(s))
                            .map(str::to_owned)
                            .ok_or(INVALID)
                    })
                    .transpose()?;
                let request = ProviderKey {
                    profile_id: profile_id.to_owned(),
                    scope,
                    source: input(node)?,
                    format,
                    detour,
                };
                let seconds = node
                    .get("interval")
                    .map_or(Some(86400), Value::as_u64)
                    .filter(|n| *n > 0 && u32::try_from(*n).is_ok())
                    .ok_or(INVALID)?;
                let declaration = if proxies {
                    ProviderRef::Proxy(index)
                } else {
                    ProviderRef::Rule(index)
                };
                let max_bytes = match &request.source {
                    ProviderSource::Http(_) => {
                        size_limit(node).ok_or(TranslationIssue::ProviderSizeLimit(declaration))?
                    }
                    ProviderSource::File(_) => u64::MAX,
                };
                let policy = FetchPolicy {
                    interval: Duration::from_secs(seconds),
                    max_bytes,
                    declaration: Some(declaration),
                };
                requests
                    .entry(request.clone())
                    .and_modify(|prior| prior.combine(policy))
                    .or_insert(policy);
                names.push((tag.to_owned(), request));
            }
        }
        Ok(Self {
            source,
            revision: Sha256::digest(text.as_bytes()).into(),
            requests,
            names,
        })
    }

    #[must_use]
    pub const fn requests(&self) -> &BTreeMap<ProviderKey, FetchPolicy> {
        &self.requests
    }

    pub fn bind(
        self,
        contents: BTreeMap<ProviderKey, Arc<[u8]>>,
    ) -> Result<Providers, TranslationIssue> {
        if !self.requests.keys().eq(contents.keys()) {
            return Err(INVALID);
        }
        let mut manifest = ProviderManifest::new();
        let mut remaining = MAX_BYTES;
        let mut providers = Providers::default();
        for (name, key) in self.names {
            let bytes = contents
                .get(&key)
                .filter(|v| !v.is_empty())
                .ok_or(INVALID)?;
            // Use the strictest declaration even if an earlier alias also overflowed.
            let policy = *self.requests.get(&key).ok_or(INVALID)?;
            if bytes.len() as u64 > policy.max_bytes {
                return Err(TranslationIssue::ProviderSizeLimit(
                    policy.declaration.ok_or(INVALID)?,
                ));
            }
            // Count expanded aliases against the budget before allocating.
            remaining = remaining.checked_sub(bytes.len()).ok_or(INVALID)?;
            let format = key.format;
            manifest
                .entry(key)
                .or_insert_with(|| (policy, Sha256::digest(bytes).into()));
            match format {
                ProviderFormat::Proxies => providers.proxies.push((name, bytes.to_vec())),
                ProviderFormat::Yaml(_) | ProviderFormat::Text(_) => providers.rules.push((
                    name,
                    std::str::from_utf8(bytes).map_err(|_e| INVALID)?.to_owned(),
                )),
            }
        }
        providers.snapshot = Some(Box::new(Snapshot {
            source: self.source,
            revision: self.revision,
            manifest,
        }));
        Ok(providers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::{prepare, Host, NativeTrust};
    const SOURCE: &str = "mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nproxy-providers:\n  pool: {type: file, path: ./local/nodes.yaml}\nproxy-groups: [{name: G, type: select, use: [pool]}]\nrule-providers:\n  one: {type: http, behavior: domain, url: 'https://lists.invalid/?hidden', interval: 60}\n  two: {type: http, behavior: domain, url: 'https://lists.invalid/?hidden', interval: 30}\n  unused: {type: http, url: 'https://unused.invalid/'}\nrules: ['RULE-SET,one,REJECT', 'RULE-SET,two,REJECT', 'NETWORK,UDP,REJECT', 'MATCH,G']\n";
    const NODES: &[u8] = b"proxies: [{name: A, type: http, server: 127.0.0.1, port: 11080}]";
    const RULES: &[u8] = b"payload: [foo.invalid]";

    fn bodies(plan: &ProviderPlan) -> BTreeMap<ProviderKey, Arc<[u8]>> {
        plan.requests()
            .keys()
            .map(|key| {
                (
                    key.clone(),
                    Arc::from(if key.format == ProviderFormat::Proxies {
                        NODES
                    } else {
                        RULES
                    }),
                )
            })
            .collect()
    }

    #[test]
    fn unused_sources_never_schedule_io_or_renumber_referenced_members() -> Result<(), &'static str>
    {
        let build = crate::singbox::render::tests::build("1.14.10").map_err(|_e| "build")?;
        let host = Host {
            profile_id: "p",
            controller_port: 19090,
            secret: "abcdefghijklmnopqrstuvwxyz012345",
        };
        let prefix = SOURCE.split_once("proxy-providers:").ok_or("prefix")?.0;
        let definitions = "proxy-providers:\n  unused: {type: http, url: 'https://unused.invalid/'}\n  pool: {type: file, path: ./local/nodes.yaml}\n";
        let cases = [
            ("", 0),
            ("proxy-groups: [{name: G, type: select, proxies: [DIRECT], include-all-proxies: true}]\n", 0),
            ("proxy-groups: [{name: G, type: select, use: [pool]}]\n", 1),
        ];
        for (group, count) in cases {
            let text = format!("{prefix}{definitions}{group}rules: ['MATCH,DIRECT']\n");
            let plan = ProviderPlan::collect(&text, "p", [1; 32]).map_err(|_e| "plan")?;
            assert_eq!(plan.requests().len(), count);
            if count == 1 {
                let missing = ProviderPlan::collect(&text, "p", [1; 32]).map_err(|_e| "plan")?;
                assert!(missing.bind(BTreeMap::new()).is_err());
            }
            let data = bodies(&plan);
            let providers = plan.bind(data).map_err(|_e| "bind")?;
            let audit = prepare(
                &text,
                &build,
                providers,
                NativeTrust::Unconfirmed,
                &host,
                None,
                [1; 32],
            )
            .map_err(|_e| "prepare")?
            .bind(BTreeMap::new())
            .map_err(|_e| "rules")?
            .finish(&[])
            .map_err(|_e| "audit")?;
            assert_eq!(audit.providers().len(), count);
            assert_eq!(
                audit.paths().unused_providers,
                if count == 0 { vec![0, 1] } else { vec![0] }
            );
            assert_eq!(
                audit.paths().providers.get(&0).map(|v| v.provider),
                (count == 1).then_some(1)
            );
            assert!(!format!("{:?}", audit.report()).contains("unused.invalid"));
        }
        for key in ["include-all", "include-all-providers"] {
            let text = format!(
                "{prefix}{definitions}proxy-groups: [{{name: G, type: select, {key}: true}}]\n"
            );
            assert_eq!(
                ProviderPlan::collect(&text, "p", [1; 32])
                    .map_err(|_e| "all")?
                    .requests()
                    .len(),
                2
            );
        }
        assert!(ProviderPlan::collect(
            &SOURCE.replace("use: [pool]", "use: [missing]"),
            "p",
            [1; 32]
        )
        .is_err());
        Ok(())
    }

    #[test]
    fn decode_fields_before_planning_without_folding_names_or_values(
    ) -> Result<(), TranslationIssue> {
        let collect = |text: &str| ProviderPlan::collect(text, "p", [1; 32]);
        let source = SOURCE
            .replace("pool", "PoOl")
            .replace("use:", "Use:")
            .replace("path:", "Path:");
        let plan = collect(&source)?;
        assert_eq!(plan.requests().len(), 2);
        assert!(collect(&source.replace("[PoOl]", "[pool]")).is_err());
        for field in [
            "Filter: '^E$'",
            "Exclude-Filter: '^Q$'",
            "EXCLUDE-TYPE: direct",
            "Override: {}",
        ] {
            for anchor in ["type: file", "type: select"] {
                assert!(collect(&source.replace(anchor, &format!("{anchor}, {field}"))).is_err());
            }
        }
        for (anchor, extra) in [
            ("type: select", "use: [PoOl]"),
            ("type: file", "PATH: local/nodes.yaml"),
            ("interval: 30", "Proxy: missing"),
            ("interval: 60", "Header: {}"),
            ("interval: 60", "Size-Limit: 12, size-limit: 0"),
            ("interval: 30", "<<: {Size-Limit: 12}, SIZE-LIMIT: 0"),
        ] {
            assert!(collect(&source.replace(anchor, &format!("{anchor}, {extra}"))).is_err());
        }
        for field in ["Size-Limit", "SIZE-LIMIT"] {
            let text = source.replace("interval: 60", &format!("<<: {{{field}: 12}}"));
            let pending = collect(&text)?;
            let data = bodies(&pending);
            assert_eq!(
                pending.bind(data).err(),
                Some(TranslationIssue::ProviderSizeLimit(ProviderRef::Rule(0)))
            );
        }
        Ok(())
    }

    #[test]
    fn proxy_budget_uses_declaration_index_including_unused_entries() -> Result<(), TranslationIssue>
    {
        let text = SOURCE.replace("  pool: {type: file, path: ./local/nodes.yaml}",
            "  skipped: {type: file, path: unused}\n  pool: {type: http, url: 'https://private.invalid/a', size-limit: 1}");
        let plan = ProviderPlan::collect(&text, "p", [1; 32])?;
        let data = bodies(&plan);
        assert_eq!(
            plan.bind(data).err(),
            Some(TranslationIssue::ProviderSizeLimit(ProviderRef::Proxy(1)))
        );
        Ok(())
    }

    #[test]
    fn check_every_alias_before_expansion_even_for_shared_or_cached_bytes(
    ) -> Result<(), TranslationIssue> {
        for (field, bytes) in [
            ("interval: 60", RULES),
            ("interval: 30", RULES),
            ("type: file", NODES),
        ] {
            for (limit, allowed) in [(0, true), (bytes.len(), true), (bytes.len() - 1, false)] {
                let text = SOURCE.replace(field, &format!("{field}, size-limit: {limit}"));
                let plan = ProviderPlan::collect(&text, "p", [1; 32])?;
                assert_eq!(plan.requests().len(), 2);
                let file = field == "type: file";
                for (key, policy) in plan.requests() {
                    let expected =
                        if !file && limit != 0 && matches!(key.source, ProviderSource::Http(_)) {
                            limit as u64
                        } else {
                            u64::MAX
                        };
                    assert_eq!(policy.max_bytes, expected);
                }
                let data = bodies(&plan);
                assert_eq!(
                    plan.bind(data).err(),
                    (!file && !allowed).then_some(TranslationIssue::ProviderSizeLimit(
                        ProviderRef::Rule(usize::from(field == "interval: 30"))
                    ))
                );
            }
        }
        for value in ["-1", "null", "false", "1.5", "'10'"] {
            let text = SOURCE.replace("interval: 30", &format!("size-limit: {value}"));
            assert_eq!(
                ProviderPlan::collect(&text, "p", [1; 32]).err(),
                Some(TranslationIssue::ProviderSizeLimit(ProviderRef::Rule(1)))
            );
        }
        Ok(())
    }

    #[test]
    fn coalesced_aliases_keep_both_bindings_and_the_shorter_refresh() -> Result<(), &'static str> {
        let build = crate::singbox::render::tests::build("1.14.10").map_err(|_e| "build")?;
        for (profile, scope, suffix, expected) in [
            ("p", 1, "", true),
            ("p", 1, "\n", false),
            ("q", 1, "", false),
            ("p", 2, "", false),
        ] {
            let plan = ProviderPlan::collect(SOURCE, "p", [1; 32]).map_err(|_e| "plan")?;
            assert_eq!(plan.requests().len(), 2);
            let data = bodies(&plan);
            let providers = plan.bind(data).map_err(|_e| "bind")?;
            let host = Host {
                profile_id: profile,
                controller_port: 19090,
                secret: "abcdefghijklmnopqrstuvwxyz012345",
            };
            let prepared = prepare(
                &format!("{SOURCE}{suffix}"),
                &build,
                providers,
                NativeTrust::Unconfirmed,
                &host,
                None,
                [scope; 32],
            );
            assert_eq!(prepared.is_ok(), expected);
            if let Ok(pending) = prepared {
                let audited = pending
                    .bind(BTreeMap::new())
                    .map_err(|_e| "rules")?
                    .finish(&[])
                    .map_err(|_e| "finish")?;
                assert_eq!(audited.providers().len(), 2);
                for (key, (refresh, hash)) in audited.providers() {
                    let content = match &key.source {
                        ProviderSource::File(path) => {
                            assert_eq!(path, "local/nodes.yaml");
                            NODES
                        }
                        ProviderSource::Http(_) => {
                            assert_eq!(refresh.interval.as_secs(), 30);
                            RULES
                        }
                    };
                    assert_eq!(*hash, <[u8; 32]>::from(Sha256::digest(content)));
                }
                assert!(!String::from_utf8_lossy(audited.bytes()).contains("hidden"));
            }
        }
        Ok(())
    }

    #[test]
    fn cache_identity_separates_policy_format_and_private_files() -> Result<(), TranslationIssue> {
        let collect = |text: &str| ProviderPlan::collect(text, "p", [1; 32]);
        for path in [
            "../a",
            "/etc",
            "C:/path",
            "a\\b",
            "a/../b",
            "file:stream",
            "dir/",
            "a//b",
        ] {
            assert!(collect(&SOURCE.replace("./local/nodes.yaml", path)).is_err());
        }
        for invalid in ["header: {}", "proxy: unknown", "payload: []", "interval: 0"] {
            assert!(collect(&SOURCE.replace("interval: 60", invalid)).is_err());
        }
        for field in [
            "behavior: domain, format: text",
            "behavior: domain, proxy: DIRECT",
            "behavior: classical",
        ] {
            let source = SOURCE.replace(
                "behavior: domain, url: 'https://lists.invalid/?hidden', interval: 60",
                &format!("{field}, url: 'https://lists.invalid/?hidden', interval: 60"),
            );
            let plan = collect(&source)?;
            assert_eq!(plan.requests().len(), 3);
        }
        let plan = collect(SOURCE)?;
        let mut wrong = bodies(&plan);
        let (mut key, body) = wrong.pop_first().ok_or(INVALID)?;
        key.scope = [2; 32];
        wrong.insert(key, body);
        assert!(plan.bind(wrong).is_err());
        Ok(())
    }
}
