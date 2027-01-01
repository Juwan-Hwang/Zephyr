//! Collect actual route and DNS references after conversion, then replace the
//! referenced remote definitions with immutable, scope-bound local files.
mod inline;
mod origins;
pub(super) mod snapshot;
pub(super) mod srs;
use self::origins::Origin;
use super::{post::Managed, FetchPolicy, ProviderRef};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

const MAX_SETS: usize = 256;
const MAX_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleIssue {
    InvalidDefinition,
    Ambiguous,
    Missing,
    InvalidContent,
    ProtectionLost,
    Limit,
    ProviderSizeLimit(ProviderRef),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Format {
    Binary,
    Source,
}

/// The URL can contain credentials. Keys and downloads stay inside the backend.
/// The caller must enforce the network policy that produced the scope digest.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RuleKey {
    pub profile_id: String,
    pub scope: [u8; 32],
    pub url: String,
    pub format: Format,
    pub detour: Option<String>,
}

impl RuleKey {
    fn filename(&self, content: &[u8]) -> String {
        let mut hash = Sha256::new();
        hash.update(b"zephyr/rule-set/v1");
        hash.update(self.scope);
        let extension = match self.format {
            Format::Binary => "srs",
            Format::Source => "json",
        };
        for field in [
            self.profile_id.as_str(),
            self.url.as_str(),
            extension,
            self.detour.as_deref().unwrap_or_default(),
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        hash.update(content);
        format!("{}.{}", hex::encode(hash.finalize()), extension)
    }
}

pub struct PendingRules {
    managed: Managed,
    targets: BTreeMap<String, RuleKey>,
    inline_ip: BTreeMap<String, bool>,
    requests: BTreeMap<RuleKey, FetchPolicy>,
}

/// Retain the exact attachments through final policy validation and self-check.
pub struct BoundRules {
    pub(super) managed: Managed,
    pub(super) destination_ip: BTreeMap<String, bool>,
    pub(super) files: BTreeMap<String, Arc<[u8]>>,
    pub(super) manifest: BTreeMap<RuleKey, (FetchPolicy, String)>,
}

impl BoundRules {
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub const fn report(&self) -> &crate::RenderReport {
        self.managed.report()
    }

    #[must_use]
    pub const fn manifest(&self) -> &BTreeMap<RuleKey, (FetchPolicy, String)> {
        &self.manifest
    }
}

fn references<'a>(rule: &'a Value, tags: &mut BTreeSet<&'a str>) -> Result<(), RuleIssue> {
    let invalid = RuleIssue::InvalidDefinition;
    if !rule.is_object() {
        return Err(invalid);
    }
    if let Some(sets) = rule.get("rule_set") {
        let entries = sets
            .as_array()
            .map_or_else(|| std::slice::from_ref(sets), Vec::as_slice);
        if entries.is_empty() {
            return Err(invalid);
        }
        for entry in entries {
            tags.insert(entry.as_str().filter(|s| !s.is_empty()).ok_or(invalid)?);
            if tags.len() > MAX_SETS {
                return Err(RuleIssue::Limit);
            }
        }
    }
    if let Some(rules) = rule.get("rules") {
        for child in rules.as_array().ok_or(invalid)? {
            references(child, tags)?;
        }
    }
    Ok(())
}

fn request(
    set: &Value,
    profile_id: &str,
    scope: [u8; 32],
) -> Result<(RuleKey, Duration), RuleIssue> {
    let invalid = RuleIssue::InvalidDefinition;
    let url = set.get("url").and_then(Value::as_str).ok_or(invalid)?;
    let parsed = url::Url::parse(url).map_err(|_error| invalid)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.has_host()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || url.len() > 8192
    {
        return Err(invalid);
    }
    let format = match set.get("format").and_then(Value::as_str) {
        Some("binary") => Format::Binary,
        Some("source") => Format::Source,
        _ => return Err(invalid),
    };
    // submorph emits whole seconds for provider intervals. Unknown options
    // must not silently discard a requirement on the download path.
    let interval = match set.get("update_interval") {
        None => 86400,
        Some(value) => value
            .as_str()
            .and_then(|s| s.strip_suffix('s'))
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| *n != 0)
            .ok_or(invalid)?,
    };
    let detour = set
        .get("download_detour")
        .map(|s| {
            s.as_str()
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .ok_or(invalid)
        })
        .transpose()?;
    if set.as_object().ok_or(invalid)?.keys().any(|key| {
        !matches!(
            key.as_str(),
            "tag" | "type" | "url" | "format" | "download_detour" | "update_interval"
        )
    }) {
        return Err(invalid);
    }
    Ok((
        RuleKey {
            profile_id: profile_id.to_owned(),
            scope,
            url: url.to_owned(),
            format,
            detour,
        },
        Duration::from_secs(u64::from(interval)),
    ))
}

impl Managed {
    pub fn collect_rules(mut self, scope: [u8; 32]) -> Result<PendingRules, RuleIssue> {
        let mut origins = Origin::collect(&self.0.source)?;
        let public = self.0.public_tags();
        if self.0.providers.keys().any(|key| {
            key.scope != scope
                || key.profile_id != self.profile_id()
                || key
                    .detour
                    .as_deref()
                    .is_some_and(|name| !public.contains(name))
        }) {
            return Err(RuleIssue::InvalidDefinition);
        }
        let mut tags = BTreeSet::new();
        for section in ["/route/rules", "/dns/rules"] {
            if let Some(list) = self.0.output.pointer(section) {
                for rule in list.as_array().ok_or(RuleIssue::InvalidDefinition)? {
                    references(rule, &mut tags)?;
                }
            }
        }
        let mut requests = BTreeMap::<RuleKey, FetchPolicy>::new();
        let mut targets = BTreeMap::new();
        let mut inline_ip = BTreeMap::new();
        let mut kept = Vec::new();
        let mut seen = BTreeSet::new();
        if let Some(list) = self.0.output.pointer("/route/rule_set") {
            for set in list.as_array().ok_or(RuleIssue::InvalidDefinition)? {
                let tag = set
                    .get("tag")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or(RuleIssue::InvalidDefinition)?;
                if !seen.insert(tag) {
                    return Err(RuleIssue::Ambiguous);
                }
                if !tags.remove(tag) {
                    continue;
                }
                let origin = origins.remove(tag).ok_or(RuleIssue::InvalidDefinition)?;
                match set.get("type").and_then(Value::as_str) {
                    Some("inline") => {
                        let Origin::Provider(node) = origin else {
                            return Err(RuleIssue::InvalidDefinition);
                        };
                        inline_ip.insert(tag.to_owned(), inline::verify(node, set)?);
                    }
                    Some("remote") => {
                        let (mut key, mut interval) = request(set, self.profile_id(), scope)?;
                        origin.verify(&mut key, &mut interval)?;
                        if key
                            .detour
                            .as_deref()
                            .is_some_and(|name| !public.contains(name))
                        {
                            return Err(RuleIssue::InvalidDefinition);
                        }
                        let (max_bytes, declaration) = if let Origin::Provider(node) = origin {
                            let index = *self.0.rule_indices.get(tag).ok_or(RuleIssue::Missing)?;
                            let declaration = ProviderRef::Rule(index);
                            let limit = super::providers::plan::size_limit(node)
                                .ok_or(RuleIssue::ProviderSizeLimit(declaration))?;
                            // A transformed upstream format has different byte boundaries.
                            if limit != u64::MAX
                                && node.get("url").and_then(serde_yaml::Value::as_str)
                                    != Some(key.url.as_str())
                            {
                                return Err(RuleIssue::ProviderSizeLimit(declaration));
                            }
                            (limit, Some(declaration))
                        } else {
                            (u64::MAX, None)
                        };
                        let policy = FetchPolicy {
                            interval,
                            max_bytes,
                            declaration,
                        };
                        targets.insert(tag.to_owned(), key.clone());
                        requests
                            .entry(key)
                            .and_modify(|current| current.combine(policy))
                            .or_insert(policy);
                    }
                    _ => return Err(RuleIssue::InvalidDefinition),
                }
                kept.push(set.clone());
            }
        }
        if !tags.is_empty() || !origins.is_empty() {
            return Err(RuleIssue::Missing);
        }
        if let Some(list) = self.0.output.pointer_mut("/route/rule_set") {
            *list = Value::Array(kept);
        }
        Ok(PendingRules {
            managed: self,
            targets,
            inline_ip,
            requests,
        })
    }
}

// Derive DNS requirements while the exact content is in memory. An absent
// entry means the matching semantics could not be proved.
fn needs_destination_ip(document: &Value) -> Option<bool> {
    let rules = document.get("rules")?.as_array()?;
    let mut result = None;
    for rule in rules {
        for (key, value) in rule.as_object()? {
            let ip = match key.as_str() {
                "ip_cidr" => true,
                "domain" | "domain_suffix" | "domain_keyword" | "domain_regex" => false,
                _ => return None,
            };
            if !value.as_array().is_some_and(|items| {
                !items.is_empty()
                    && items
                        .iter()
                        .all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
            }) {
                return None;
            }
            // Any address condition needs the destination IP.
            result = Some(result.unwrap_or(false) || ip);
        }
    }
    result
}

impl PendingRules {
    #[must_use]
    pub const fn requests(&self) -> &BTreeMap<RuleKey, FetchPolicy> {
        &self.requests
    }

    pub fn bind(mut self, contents: BTreeMap<RuleKey, Arc<[u8]>>) -> Result<BoundRules, RuleIssue> {
        if !self.requests.keys().eq(contents.keys()) {
            return Err(RuleIssue::Missing);
        }
        let mut files = BTreeMap::new();
        let mut manifest = BTreeMap::new();
        let mut requirements = BTreeMap::new();
        let mut destination_ip = self.inline_ip;
        let mut remaining = MAX_BYTES;
        let mut inflate_budget = srs::INFLATE_BUDGET;
        for (key, bytes) in contents {
            let policy = self.requests.remove(&key).ok_or(RuleIssue::Missing)?;
            if bytes.len() as u64 > policy.max_bytes {
                return Err(RuleIssue::ProviderSizeLimit(
                    policy.declaration.ok_or(RuleIssue::Missing)?,
                ));
            }
            remaining = remaining.checked_sub(bytes.len()).ok_or(RuleIssue::Limit)?;
            let mut ip = None;
            let valid = match key.format {
                Format::Binary => match srs::needs_destination_ip(&bytes, &mut inflate_budget) {
                    Ok(found) => {
                        ip = found;
                        true
                    }
                    Err(srs::SrsIssue::Limit) => return Err(RuleIssue::Limit),
                    Err(srs::SrsIssue::Invalid) => false,
                },
                Format::Source => super::document::parse(&bytes).is_some_and(|value| {
                    ip = needs_destination_ip(&value);
                    value.get("version").and_then(Value::as_u64).is_some()
                        && value
                            .get("rules")
                            .and_then(Value::as_array)
                            .is_some_and(|rules| !rules.is_empty())
                }),
            };
            if !valid {
                return Err(RuleIssue::InvalidContent);
            }
            let path = key.filename(&bytes);
            if let Some(required) = ip {
                requirements.insert(path.clone(), required);
            }
            files.insert(path.clone(), bytes);
            manifest.insert(key, (policy, path));
        }
        if let Some(sets) = self
            .managed
            .0
            .output
            .pointer_mut("/route/rule_set")
            .and_then(Value::as_array_mut)
        {
            for set in sets {
                let tag = set
                    .get("tag")
                    .and_then(Value::as_str)
                    .ok_or(RuleIssue::InvalidDefinition)?;
                if let Some(key) = self.targets.remove(tag) {
                    let (_, path) = manifest.get(&key).ok_or(RuleIssue::Missing)?;
                    let format = match key.format {
                        Format::Binary => "binary",
                        Format::Source => "source",
                    };
                    if let Some(required) = requirements.get(path) {
                        destination_ip.insert(tag.to_owned(), *required);
                    }
                    *set = json!({"type":"local","tag":tag,"format":format,"path":path});
                }
            }
        }
        if !self.targets.is_empty() {
            return Err(RuleIssue::Missing);
        }
        let mut bound = BoundRules {
            managed: self.managed,
            destination_ip,
            files,
            manifest,
        };
        bound.bind_inbound_names();
        bound.resolve_rule_sets();
        bound.restrict_networks();
        Ok(bound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::singbox::{
        post::Host,
        render::{tests::build, translate, Providers},
        NativeTrust,
    };

    const SOURCE: &str = "mixed-port: 17890\nexternal-controller: 127.0.0.1:19090\nsecret: abcdefghijklmnopqrstuvwxyz012345\nproxies: []\nproxy-groups: [{type: select, name: GLOBAL, proxies: [DIRECT]}]\nrule-providers:\n  server: {type: http, behavior: domain, format: sing-box-json, url: 'https://lists.invalid/rules?secret=1'}\n  unused: {type: http, behavior: domain, format: sing-box-json, url: 'https://unused.invalid/'}\nrules: ['RULE-SET,server,REJECT', 'MATCH,DIRECT']\n";
    const JSON: &[u8] = br#"{"version":3,"rules":[{"domain":["example.invalid"]}]}"#;

    fn managed() -> Result<Managed, RuleIssue> {
        managed_source(SOURCE)
    }

    fn managed_source(source: &str) -> Result<Managed, RuleIssue> {
        let build_info = build("1.14.10").map_err(|_error| RuleIssue::InvalidDefinition)?;
        translate(
            source,
            &build_info,
            Providers::default(),
            NativeTrust::Unconfirmed,
        )
        .map_err(|_error| RuleIssue::InvalidDefinition)?
        .apply_host(&Host {
            profile_id: "example",
            controller_port: 19090,
            secret: "abcdefghijklmnopqrstuvwxyz012345",
        })
        .map_err(|_error| RuleIssue::InvalidDefinition)
    }

    fn key(pending: &PendingRules) -> Result<RuleKey, RuleIssue> {
        assert_eq!(pending.requests().len(), 1);
        pending
            .requests()
            .keys()
            .next()
            .cloned()
            .ok_or(RuleIssue::Missing)
    }

    #[test]
    fn shared_remote_rule_keeps_original_index_after_pruning() -> Result<(), RuleIssue> {
        let text = SOURCE.replace("  server:", "  dropped: {type: http, behavior: domain, url: 'https://unused.invalid/a'}\n  server:")
            .replace("  unused:", "  strict: {size-limit: 1, type: http, behavior: domain, format: sing-box-json, url: 'https://lists.invalid/rules?secret=1'}\n  unused:")
            .replace("'MATCH,DIRECT'", "'RULE-SET,strict,REJECT', 'MATCH,DIRECT'");
        let pending = managed_source(&text)?.collect_rules([1; 32])?;
        let source = key(&pending)?;
        let policy = pending.requests().get(&source).ok_or(RuleIssue::Missing)?;
        assert_eq!(policy.declaration, Some(ProviderRef::Rule(2)));
        assert_eq!(policy.max_bytes, 1);
        let result = pending.bind(BTreeMap::from([(source, Arc::from(JSON))]));
        assert_eq!(
            result.err(),
            Some(RuleIssue::ProviderSizeLimit(ProviderRef::Rule(2)))
        );
        Ok(())
    }

    #[test]
    fn remote_rule_bytes_also_obey_declared_limits() -> Result<(), RuleIssue> {
        for (field, limit, allowed) in [
            ("size-limit", 0, true),
            ("Size-Limit", JSON.len(), true),
            ("SIZE-LIMIT", JSON.len() - 1, false),
        ] {
            let text = SOURCE.replace("type: http", &format!("type: http, {field}: {limit}"));
            let pending = managed_source(&text)?.collect_rules([1; 32])?;
            let source = key(&pending)?;
            let result = pending.bind(BTreeMap::from([(source, Arc::from(JSON))]));
            assert_eq!(
                result.err(),
                (!allowed).then_some(RuleIssue::ProviderSizeLimit(ProviderRef::Rule(0)))
            );
        }
        Ok(())
    }

    #[test]
    fn bound_ip_rules_resolve_in_source_order_except_no_resolve() -> Result<(), RuleIssue> {
        let pending = managed()?.collect_rules([1; 32])?;
        let provider = key(&pending)?;
        let body = br#"{"version":3,"rules":[{"ip_cidr":["127.0.0.0/8"]}]}"#;
        let bound = pending.bind(BTreeMap::from([(provider, Arc::from(body.as_slice()))]))?;
        assert!(bound.audit_routes().is_ok());
        assert_eq!(
            bound.managed.0.output.pointer("/route/rules/3/action"),
            Some(&json!("resolve"))
        );
        for (behavior, payload, resolve) in [
            ("ipcidr", "127.0.0.0/8", true),
            ("classical", "IP-CIDR,127.0.0.0/8", true),
            ("domain", "localhost", false),
        ] {
            let source = SOURCE.replace("type: http, behavior: domain, format: sing-box-json, url: 'https://lists.invalid/rules?secret=1'", &format!("type: inline, behavior: {behavior}, payload: ['{payload}']"));
            for no_resolve in [false, true] {
                let rule = if no_resolve {
                    "RULE-SET,server,REJECT,no-resolve"
                } else {
                    "RULE-SET,server,REJECT"
                };
                let text = source.replace(
                    "'RULE-SET,server,REJECT'",
                    &format!(
                        "'DOMAIN,first.invalid,DIRECT','{rule}','IP-CIDR,192.0.2.0/24,DIRECT'"
                    ),
                );
                let mut candidate = managed_source(&text)?
                    .collect_rules([1; 32])?
                    .bind(BTreeMap::new())?;
                assert!(candidate.audit_routes().is_ok(), "{behavior} {rule}");
                let rules = candidate
                    .managed
                    .0
                    .output
                    .pointer_mut("/route/rules")
                    .and_then(Value::as_array_mut)
                    .ok_or(RuleIssue::Missing)?;
                let at = if resolve && !no_resolve { 4 } else { 5 };
                assert_eq!(
                    rules.remove(at),
                    json!({"domain":["localhost","localhost."],"invert":true,"action":"resolve"})
                );
                assert_eq!(
                    candidate.audit_routes().err().map(|issue| issue.code),
                    Some(crate::ImpactCode::ProtectionLost)
                );
            }
        }
        Ok(())
    }

    fn classical(payload: &str) -> String {
        SOURCE.replace("type: http, behavior: domain, format: sing-box-json, url: 'https://lists.invalid/rules?secret=1'", &format!("type: inline, behavior: classical, payload: [{payload}]"))
    }

    #[test]
    fn leading_dot_is_specific_to_domain_lists() -> Result<(), RuleIssue> {
        for (target, fallback) in [("REJECT", "DIRECT"), ("DIRECT", "REJECT")] {
            let source = classical("'DOMAIN-SUFFIX,.foo.invalid'")
                .replace("server,REJECT", &format!("server,{target}"))
                .replace("MATCH,DIRECT", &format!("MATCH,{fallback}"));
            assert_eq!(
                managed_source(&source)?.collect_rules([1; 32]).err(),
                Some(RuleIssue::ProtectionLost)
            );
            let list = source
                .replace("behavior: classical", "behavior: domain")
                .replace("DOMAIN-SUFFIX,", "");
            let candidate = managed_source(&list)?
                .collect_rules([1; 32])?
                .bind(BTreeMap::new())?;
            assert!(candidate.audit_routes().is_ok());
            let top = list.replace("RULE-SET,server,", "DOMAIN-SUFFIX,.foo.invalid,");
            let candidate = managed_source(&top)?
                .collect_rules([1; 32])?
                .bind(BTreeMap::new())?;
            assert!(candidate.audit_routes().is_err());
        }
        Ok(())
    }

    #[test]
    fn inline_names_require_both_spellings_and_keep_provider_identity() -> Result<(), RuleIssue> {
        let source = classical("'DOMAIN,FoO.invalid','DOMAIN-SUFFIX,BAr.invalid','DOMAIN-KEYWORD,Baz','DOMAIN-REGEX,^FoO[.]invalid$'");
        let mut config = managed_source(&source)?;
        assert_eq!(
            config.0.output.pointer("/route/rule_set/0/rules"),
            Some(&json!([
                {"domain":["foo.invalid","foo.invalid."]},
                {"domain_suffix":["bar.invalid","bar.invalid."]},
                {"domain_keyword":["baz"]},
                {"domain_regex":["(?i)^FoO[.]invalid[.]?$"]}
            ]))
        );
        assert!(managed_source(&source)?
            .collect_rules([1; 32])?
            .bind(BTreeMap::new())?
            .finish(&[])
            .is_ok());
        *config
            .0
            .output
            .pointer_mut("/route/rule_set/0/rules/0/domain")
            .ok_or(RuleIssue::Missing)? = json!(["foo.invalid"]);
        assert_eq!(
            config.collect_rules([1; 32]).err(),
            Some(RuleIssue::ProtectionLost)
        );
        Ok(())
    }

    #[test]
    fn classical_entries_and_inner_no_resolve_survive_binding() -> Result<(), RuleIssue> {
        for suffix in ["", ",no-resolve"] {
            for (target, fallback) in [("REJECT", "DIRECT"), ("DIRECT", "REJECT")] {
                let text = classical("'IP-CIDR,127.0.0.0/8,no-resolve'")
                    .replace("server,REJECT", &format!("server,{target}{suffix}"))
                    .replace("MATCH,DIRECT", &format!("MATCH,{fallback}"));
                let bound = managed_source(&text)?
                    .collect_rules([1; 32])?
                    .bind(BTreeMap::new())?;
                assert!(bound.audit_routes().is_ok());
                assert_eq!(
                    bound.managed.0.output.pointer("/route/rules/3/rule_set/0"),
                    Some(&json!("server"))
                );
            }
        }
        for entry in ["IN-PORT,17890", "DSCP,0", "IP-SUFFIX,127.0.0.1/32"] {
            let text = classical(&format!("'DOMAIN,unrelated.invalid','{entry}'"));
            assert_eq!(
                managed_source(&text)?.collect_rules([1; 32]).err(),
                Some(RuleIssue::ProtectionLost)
            );
            let unused = text.replace("'RULE-SET,server,REJECT', ", "");
            assert!(managed_source(&unused)?
                .collect_rules([1; 32])?
                .bind(BTreeMap::new())?
                .finish(&[])
                .is_ok());
        }
        let mixed = classical("'IP-CIDR,127.0.0.0/8,no-resolve','IP-CIDR,192.0.2.0/24'");
        assert_eq!(
            managed_source(&mixed)?.collect_rules([1; 32]).err(),
            Some(RuleIssue::ProtectionLost)
        );
        let mut changed = managed_source(&classical("'DOMAIN,x.invalid','DOMAIN,y.invalid'"))?;
        *changed
            .0
            .output
            .pointer_mut("/route/rule_set/0/rules/1/domain/0")
            .ok_or(RuleIssue::Missing)? = json!("x.invalid");
        assert_eq!(
            changed.collect_rules([1; 32]).err(),
            Some(RuleIssue::ProtectionLost)
        );
        Ok(())
    }

    #[test]
    fn address_set_before_domain_and_cidr_rules_rejoins_them() -> Result<(), RuleIssue> {
        let ip = include_bytes!("rules/fixtures/ip.srs").as_slice();
        let source = SOURCE.replace("sing-box-json", "srs").replace(
            "'RULE-SET,server,REJECT'",
            "'RULE-SET,server,REJECT', 'DOMAIN,c.test,GLOBAL', 'IP-CIDR,192.0.2.0/24,GLOBAL'",
        );
        let pending = managed_source(&source)?.collect_rules([1; 32])?;
        let provider = key(&pending)?;
        let bound = pending.bind(BTreeMap::from([(provider, Arc::from(ip))]))?;
        assert!(bound.audit_routes().is_ok());
        Ok(())
    }

    #[test]
    fn address_set_before_geoip_keeps_one_lookup_and_one_rule() -> Result<(), RuleIssue> {
        let ip = include_bytes!("rules/fixtures/ip.srs").as_slice();
        // A long prefix of separate batches keeps the pair far from the start.
        let mut prefix = String::new();
        for index in 0..70 {
            let target = if index % 2 == 0 { "DIRECT" } else { "REJECT" };
            for part in ["'DOMAIN,d", &index.to_string(), ".invalid,", target, "', "] {
                prefix.push_str(part);
            }
        }
        for lead in [String::new(), prefix] {
            let source = SOURCE.replace("sing-box-json", "srs").replace(
                "'RULE-SET,server,REJECT'",
                &format!("{lead}'RULE-SET,server,REJECT', 'GEOIP,CN,REJECT'"),
            );
            let pending = managed_source(&source)?.collect_rules([1; 32])?;
            let contents = pending
                .requests()
                .keys()
                .map(|key| (key.clone(), Arc::from(ip)))
                .collect();
            let bound = pending.bind(contents)?;
            assert!(bound.audit_routes().is_ok(), "{}", lead.len());
        }
        Ok(())
    }

    #[test]
    fn adjacent_domain_and_address_sets_resolve_between_them() -> Result<(), RuleIssue> {
        let domain = include_bytes!("rules/fixtures/domain.srs").as_slice();
        let ip = include_bytes!("rules/fixtures/ip.srs").as_slice();
        for (first, second, target, flag) in [
            (domain, ip, "REJECT", ""),
            (domain, ip, "DIRECT", ""),
            (domain, ip, "REJECT", ",no-resolve"),
            (ip, domain, "REJECT", ""),
            (domain, domain, "REJECT", ""),
        ] {
            for prefix in [
                "",
                "'IP-CIDR,192.0.2.0/24,REJECT', ",
                "'RULE-SET,second,REJECT', 'DOMAIN,other.invalid,DIRECT', ",
            ] {
                let source = SOURCE
                .replace("sing-box-json", "srs")
                .replace(
                    "  unused:",
                    "  second: {type: http, behavior: domain, format: srs, url: 'https://lists.invalid/second'}\n  unused:",
                )
                .replace(
                    "'RULE-SET,server,REJECT'",
                    &format!("{prefix}'RULE-SET,server,{target}', 'RULE-SET,second,{target}{flag}'"),
                );
                let pending = managed_source(&source)?.collect_rules([1; 32])?;
                let contents = pending
                    .requests()
                    .keys()
                    .map(|key| {
                        let bytes = if key.url.ends_with("second") {
                            second
                        } else {
                            first
                        };
                        (key.clone(), Arc::from(bytes))
                    })
                    .collect();
                let bound = pending.bind(contents)?;
                assert!(bound.audit_routes().is_ok(), "{prefix}{target}{flag}");
            }
        }
        Ok(())
    }

    #[test]
    fn binary_rule_sets_are_classified_by_content() -> Result<(), RuleIssue> {
        for (bytes, ip) in [
            (
                include_bytes!("rules/fixtures/domain.srs").as_slice(),
                false,
            ),
            (include_bytes!("rules/fixtures/ip.srs").as_slice(), true),
            (include_bytes!("rules/fixtures/mixed.srs").as_slice(), true),
            (include_bytes!("rules/fixtures/port.srs").as_slice(), false),
        ] {
            let pending =
                managed_source(&SOURCE.replace("sing-box-json", "srs"))?.collect_rules([1; 32])?;
            let provider = key(&pending)?;
            let bound = pending.bind(BTreeMap::from([(provider, Arc::from(bytes))]))?;
            assert_eq!(
                bound.destination_ip.values().copied().collect::<Vec<_>>(),
                [ip]
            );
            assert!(bound.audit_routes().is_ok());
        }
        Ok(())
    }

    #[test]
    fn mixed_sets_resolve_and_unproved_sets_cannot_skip_dns() -> Result<(), RuleIssue> {
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write as _;
        let bind = |format: &str, bytes: &[u8]| -> Result<BoundRules, RuleIssue> {
            let pending =
                managed_source(&SOURCE.replace("sing-box-json", format))?.collect_rules([1; 32])?;
            let provider = key(&pending)?;
            pending.bind(BTreeMap::from([(provider, Arc::from(bytes))]))
        };
        let mixed =
            br#"{"version":3,"rules":[{"ip_cidr":["127.0.0.0/8"]},{"domain":["a.invalid"]}]}"#;
        let bound = bind("sing-box-json", mixed)?;
        assert!(bound.destination_ip.values().all(|ip| *ip));
        assert!(bound.audit_routes().is_ok());
        // A logical rule is not classified, nor is an unknown JSON field.
        let mut encoder = ZlibEncoder::new(b"SRS\x03".to_vec(), Compression::best());
        encoder
            .write_all(&[1, 1, 0, 0, 0])
            .map_err(|_error| RuleIssue::InvalidContent)?;
        let logical = encoder
            .finish()
            .map_err(|_error| RuleIssue::InvalidContent)?;
        for (format, bytes) in [
            ("srs", logical.as_slice()),
            (
                "sing-box-json",
                br#"{"version":3,"rules":[{"port":[443]}]}"#.as_slice(),
            ),
        ] {
            assert_eq!(
                bind(format, bytes)?
                    .audit_routes()
                    .err()
                    .map(|issue| issue.code),
                Some(crate::ImpactCode::ProtectionLost)
            );
        }
        assert_eq!(bind("srs", b"SRS01").err(), Some(RuleIssue::InvalidContent));
        Ok(())
    }

    #[test]
    fn real_provider_keeps_only_referenced_content_and_erases_download_fields(
    ) -> Result<(), RuleIssue> {
        let pending = managed()?.collect_rules([1; 32])?;
        let source = key(&pending)?;
        assert_eq!(source.url, "https://lists.invalid/rules?secret=1");
        let bound = pending.bind(BTreeMap::from([(source, Arc::from(JSON))]))?;
        let path = bound.files.keys().next().ok_or(RuleIssue::Missing)?;
        assert_eq!(path.len(), 69);
        assert!(path.ends_with(".json"));
        assert_eq!(
            bound.managed.0.output.pointer("/route/rule_set"),
            Some(&json!([{"tag":"server","type":"local","format":"source","path":path}]))
        );
        assert!(!bound.managed.0.output.to_string().contains("secret=1"));
        Ok(())
    }

    #[test]
    fn duplicate_and_missing_definitions_or_wrong_scope_never_bind() -> Result<(), RuleIssue> {
        let make = || managed()?.collect_rules([1; 32]);
        let source = key(&make()?)?;
        let original = source.filename(JSON);
        for change in ["url", "profile", "policy", "format", "detour"] {
            let mut other = source.clone();
            match change {
                "url" => other.url.push('2'),
                "profile" => other.profile_id.push('2'),
                "policy" => other.scope = [2; 32],
                "format" => other.format = Format::Binary,
                _ => other.detour = Some("A".to_owned()),
            }
            assert_ne!(original, other.filename(JSON));
            assert_eq!(
                make()?
                    .bind(BTreeMap::from([(other, Arc::from(JSON))]))
                    .err(),
                Some(RuleIssue::Missing)
            );
        }
        assert_ne!(original, source.filename(b"changed"));
        assert_eq!(
            make()?.bind(BTreeMap::new()).err(),
            Some(RuleIssue::Missing)
        );
        assert_eq!(
            make()?
                .bind(BTreeMap::from([(source, Arc::from(b"{}".as_slice()))]))
                .err(),
            Some(RuleIssue::InvalidContent)
        );
        let mut duplicate = managed()?;
        let sets = duplicate
            .0
            .output
            .pointer_mut("/route/rule_set")
            .and_then(Value::as_array_mut)
            .ok_or(RuleIssue::Missing)?;
        sets.push(sets.first().ok_or(RuleIssue::Missing)?.clone());
        assert_eq!(
            duplicate.collect_rules([1; 32]).err(),
            Some(RuleIssue::Ambiguous)
        );
        let mut missing = managed()?;
        *missing
            .0
            .output
            .pointer_mut("/route/rule_set")
            .ok_or(RuleIssue::Missing)? = json!([]);
        assert_eq!(
            missing.collect_rules([1; 32]).err(),
            Some(RuleIssue::Missing)
        );
        Ok(())
    }

    #[test]
    fn geo_lists_must_come_from_the_requested_category() -> Result<(), RuleIssue> {
        let geo = SOURCE.replace("RULE-SET,server", "GEOSITE,CN");
        let request = key(&managed_source(&geo)?.collect_rules([1; 32])?)?;
        assert_eq!(request.url, submorph::output::rulesets::geosite_srs("cn"));
        let collision = geo.replace("server:", "geosite-cn:");
        assert_eq!(
            managed_source(&collision)?.collect_rules([1; 32]).err(),
            Some(RuleIssue::Ambiguous)
        );
        let mut wrong = managed_source(&geo)?;
        let sets = wrong
            .0
            .output
            .pointer_mut("/route/rule_set")
            .and_then(Value::as_array_mut)
            .ok_or(RuleIssue::Missing)?;
        let entry = sets
            .iter_mut()
            .find(|v| v.get("tag").and_then(Value::as_str) == Some("geosite-cn"))
            .ok_or(RuleIssue::Missing)?;
        *entry.get_mut("url").ok_or(RuleIssue::Missing)? = json!("https://lists.invalid/other.srs");
        assert_eq!(
            wrong.collect_rules([1; 32]).err(),
            Some(RuleIssue::InvalidDefinition)
        );
        Ok(())
    }

    #[test]
    fn preserves_refresh_and_direct_and_rejects_lost_detours_or_guessed_urls(
    ) -> Result<(), RuleIssue> {
        let explicit = SOURCE.replace(
            "behavior: domain",
            "behavior: domain, interval: 720, proxy: DIRECT",
        );
        let pending = managed_source(&explicit)?.collect_rules([1; 32])?;
        let source = key(&pending)?;
        assert_eq!(source.detour.as_deref(), Some("DIRECT"));
        assert_eq!(
            pending.requests().get(&source).map(|v| &v.interval),
            Some(&Duration::from_secs(720))
        );
        let wrong = explicit.replace("proxy: DIRECT", "proxy: missing");
        assert_eq!(
            managed_source(&wrong)?.collect_rules([1; 32]).err(),
            Some(RuleIssue::InvalidDefinition)
        );
        let mapped = SOURCE.replace("format: sing-box-json, url: 'https://lists.invalid/rules?secret=1'", "format: mrs, url: 'https://raw.githubusercontent.com/MetaCubeX/meta-rules-dat/meta/geo/geosite/cn.mrs'");
        assert!(key(&managed_source(&mapped)?.collect_rules([1; 32])?)?
            .url
            .ends_with("/sing/geo/geosite/cn.srs"));
        let other = mapped.replace("raw.githubusercontent.com", "example.invalid");
        assert_eq!(
            managed_source(&other)?.collect_rules([1; 32]).err(),
            Some(RuleIssue::InvalidDefinition)
        );
        Ok(())
    }

    #[test]
    fn last_registration_wins_for_same_root_without_losing_descendants() -> Result<(), RuleIssue> {
        let base = SOURCE.replace("'RULE-SET,server,REJECT', ", "");
        let root = "'FoO.invalid': '127.0.0.1:1253'";
        let suffix = "'+.FOO.invalid': '127.0.0.1:1353'";
        let child = "'.Foo.invalid': '127.0.0.1:1453'";
        for (order, matcher, value) in [
            ([root, suffix], "domain_suffix", "foo.invalid"),
            ([suffix, root], "domain", "foo.invalid"),
            ([root, child], "domain_suffix", ".foo.invalid"),
            ([child, root], "domain", "foo.invalid"),
        ] {
            let text = format!("{base}dns:\n  enable: true\n  use-hosts: false\n  ipv6: true\n  nameserver: ['127.0.0.1:1153']\n  nameserver-policy: {{{}}}\n", order.join(", "));
            let mut candidate = managed_source(&text)?
                .collect_rules([1; 32])?
                .bind(BTreeMap::new())?;
            assert!(candidate.audit_dns().is_ok());
            let rules = candidate
                .managed
                .0
                .output
                .pointer_mut("/dns/rules")
                .and_then(Value::as_array_mut)
                .ok_or(RuleIssue::Missing)?;
            assert_eq!(rules.len(), 2);
            assert_eq!(
                rules.first(),
                Some(&json!({(matcher):[value],"server":"dns-2"}))
            );
            assert_eq!(
                rules.last().and_then(|r| r.get("server")),
                Some(&json!("dns-1"))
            );
            rules.reverse();
            assert_eq!(
                candidate.audit_dns(),
                Err(crate::ImpactCode::ProtectionLost)
            );
        }
        Ok(())
    }

    #[test]
    fn specific_domains_win_within_but_never_across_provider_boundaries() -> Result<(), RuleIssue> {
        let base = SOURCE.replace("'RULE-SET,server,REJECT', ","").replace("type: http, behavior: domain, format: sing-box-json, url: 'https://lists.invalid/rules?secret=1'", "type: inline, behavior: domain, payload: ['foo.test.invalid']");
        let broad = "'+.invalid': '127.0.0.1:1253'";
        let narrow = "'+.test.invalid': '127.0.0.1:1353'";
        let exact = "'foo.test.invalid': '127.0.0.1:1453'";
        let set = "'rule-set:server': '127.0.0.1:1553'";
        let text = |items: &[&str]| {
            format!("{base}dns:\n  enable: true\n  use-hosts: false\n  ipv6: true\n  nameserver: ['127.0.0.1:1153']\n  nameserver-policy: {{{}}}\n",items.join(", "))
        };
        for (order, expected) in [
            (
                [broad, narrow, exact, set],
                ["dns-3", "dns-2", "dns-1", "dns-4"],
            ),
            (
                [exact, narrow, broad, set],
                ["dns-1", "dns-2", "dns-3", "dns-4"],
            ),
            (
                [broad, set, narrow, exact],
                ["dns-1", "dns-2", "dns-4", "dns-3"],
            ),
            (
                [set, broad, exact, narrow],
                ["dns-1", "dns-3", "dns-4", "dns-2"],
            ),
        ] {
            let mut candidate = managed_source(&text(&order))?
                .collect_rules([1; 32])?
                .bind(BTreeMap::new())?;
            assert!(candidate.audit_dns().is_ok());
            let rules = candidate
                .managed
                .0
                .output
                .pointer_mut("/dns/rules")
                .and_then(Value::as_array_mut)
                .ok_or(RuleIssue::Missing)?;
            assert!(rules
                .iter()
                .map(|v| v.get("server").and_then(Value::as_str))
                .eq(expected.map(Some)));
            rules.reverse();
            assert_eq!(
                candidate.audit_dns(),
                Err(crate::ImpactCode::ProtectionLost)
            );
        }
        assert!(managed_source(&text(&[broad, "'*.invalid': '127.0.0.1:1353'"])).is_err());
        Ok(())
    }

    #[test]
    fn dns_policy_list_keeps_every_reference_and_its_resolver() -> Result<(), RuleIssue> {
        let base = SOURCE.replace("RULE-SET,server,REJECT", "IP-CIDR,127.0.0.0/8,REJECT");
        let source = format!("{base}dns:\n  enable: true\n  use-hosts: false\n  ipv6: true\n  nameserver: ['127.0.0.1:15353']\n  nameserver-policy: {{'rule-set:server,unused': '127.0.0.1:15354'}}\n");
        let pending = managed_source(&source)?.collect_rules([1; 32])?;
        assert_eq!(pending.requests().len(), 2);
        let files = pending
            .requests()
            .keys()
            .map(|key| (key.clone(), Arc::from(JSON)))
            .collect();
        let mut bound = pending.bind(files)?;
        assert!(bound.audit_dns().is_ok());
        assert_eq!(
            bound.managed.0.output.pointer("/dns/rules"),
            Some(&json!([
                {"rule_set":["server"],"server":"dns-1"},
                {"rule_set":["unused"],"server":"dns-1"}
            ]))
        );
        *bound
            .managed
            .0
            .output
            .pointer_mut("/dns/rules/1")
            .ok_or(RuleIssue::Missing)? = json!({"domain":["unused"],"server":"dns-1"});
        assert_eq!(bound.audit_dns(), Err(crate::ImpactCode::ProtectionLost));
        for bad in [
            "rule-set:server,missing",
            "rule-set:server,Unused",
            "rule-set:server,server",
            "rule-set:server,",
            "geosite:cn,CN",
            "RULE-SET:server,unused",
        ] {
            let text = source.replace("rule-set:server,unused", bad);
            assert!(
                managed_source(&text)
                    .and_then(|managed| managed.collect_rules([1; 32]))
                    .is_err(),
                "{bad}"
            );
        }
        let geo = source.replace("rule-set:server,unused", "geosite:CN,private");
        let pending = managed_source(&geo)?.collect_rules([1; 32])?;
        assert_eq!(pending.requests().len(), 2);
        assert!(pending.targets.contains_key("geosite-cn"));
        assert!(pending.targets.contains_key("geosite-private"));
        Ok(())
    }

    #[test]
    fn nested_dns_only_references_share_download_and_earliest_refresh() -> Result<(), RuleIssue> {
        let mut translated = managed()?;
        translated.0.source = serde_yaml::from_str("dns: {enable: true, nameserver-policy: {'rule-set:../first': 1.1.1.1, 'rule-set:second': 1.1.1.1}}\nrule-providers:\n  ../first: {format: srs, url: 'https://rules.invalid/x', interval: 120}\n  second: {format: srs, url: 'https://rules.invalid/x', interval: 60}").map_err(|_error| RuleIssue::InvalidDefinition)?;
        translated.0.rule_indices =
            BTreeMap::from([("../first".to_owned(), 0), ("second".to_owned(), 1)]);
        translated.0.output = json!({"route":{"rules":[],"rule_set":[
            {"type":"remote","tag":"../first","format":"binary","url":"https://rules.invalid/x","update_interval":"120s"},
            {"type":"remote","tag":"second","format":"binary","url":"https://rules.invalid/x","update_interval":"60s"}
        ]},"dns":{"rules":[{"type":"logical","rules":[{"rule_set":"../first"},{"rule_set":["second"]}]}]}});
        let pending = translated.collect_rules([1; 32])?;
        let source = key(&pending)?;
        assert_eq!(
            pending.requests().get(&source).map(|v| &v.interval),
            Some(&Duration::from_secs(60))
        );
        let bound = pending.bind(BTreeMap::from([(
            source,
            Arc::from(include_bytes!("rules/fixtures/domain.srs").as_slice()),
        )]))?;
        assert_eq!(bound.file_count(), 1);
        let output = &bound.managed.0.output;
        let path = output
            .pointer("/route/rule_set/0/path")
            .and_then(Value::as_str)
            .ok_or(RuleIssue::Missing)?;
        assert!(!path.contains('/'));
        assert_eq!(output.pointer("/route/rule_set/1/path"), Some(&json!(path)));
        Ok(())
    }
}
