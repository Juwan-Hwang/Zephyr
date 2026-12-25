//! A tag by itself is not evidence of which list will actually be used.
//! submorph deduplicates generated geo tags and named providers together.
use super::{Format, RuleIssue, RuleKey};
use serde_yaml::Value as Yaml;
use std::{collections::BTreeMap, time::Duration};
use submorph::output::rulesets;

pub(super) enum Origin<'a> {
    Geo(String),
    Provider(&'a Yaml),
}

impl<'a> Origin<'a> {
    pub(super) fn collect(source: &'a Yaml) -> Result<BTreeMap<String, Self>, RuleIssue> {
        let providers = source.get("rule-providers");
        let mut origins = BTreeMap::new();
        let mut record = |kind: &str, term: &str| {
            let (tag, origin) = match kind {
                "RULE-SET" => {
                    let provider = providers
                        .and_then(|p| p.get(term))
                        .ok_or(RuleIssue::Missing)?;
                    (term.to_owned(), Self::Provider(provider))
                }
                "GEOIP" if matches!(term.to_ascii_lowercase().as_str(), "lan" | "private") => {
                    return Ok(())
                }
                "GEOIP" | "GEOSITE" => {
                    if term.is_empty()
                        || !term
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_-@.!".contains(&c))
                    {
                        return Err(RuleIssue::InvalidDefinition);
                    }
                    let tag = format!("{kind}-{term}").to_ascii_lowercase();
                    if providers.is_some_and(|p| p.get(&tag).is_some()) {
                        return Err(RuleIssue::Ambiguous);
                    }
                    let url = if kind == "GEOIP" {
                        rulesets::geoip_srs(term)
                    } else {
                        rulesets::geosite_srs(term)
                    };
                    (tag, Self::Geo(url))
                }
                _ => return Ok(()),
            };
            origins.insert(tag, origin);
            if origins.len() > super::MAX_SETS {
                return Err(RuleIssue::Limit);
            }
            Ok(())
        };
        for rule in source
            .get("rules")
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(Yaml::as_str)
        {
            let mut items = rule.split(',').map(str::trim);
            if let (Some(kind), Some(term)) = (items.next(), items.next()) {
                record(&kind.to_ascii_uppercase(), term)?;
            }
        }
        if let Some(dns) = source
            .get("dns")
            .filter(|v| v.get("enable").and_then(Yaml::as_bool) == Some(true))
        {
            let policies = dns
                .get("nameserver-policy")
                .and_then(Yaml::as_mapping)
                .into_iter()
                .flat_map(serde_yaml::Mapping::keys);
            let filters = dns
                .get("fake-ip-filter")
                .filter(|_| dns.get("enhanced-mode").and_then(Yaml::as_str) == Some("fake-ip"))
                .and_then(Yaml::as_sequence)
                .into_iter()
                .flatten();
            let mut reference = |pattern: &str| {
                if let Some(name) = pattern.strip_prefix("geosite:") {
                    record("GEOSITE", name)?;
                }
                if let Some(name) = pattern.strip_prefix("rule-set:") {
                    record("RULE-SET", name)?;
                }
                Ok(())
            };
            for key in policies {
                let pattern = key.as_str().ok_or(RuleIssue::InvalidDefinition)?;
                for member in super::super::dns::policy_members(pattern)
                    .map_err(|_lost| RuleIssue::InvalidDefinition)?
                {
                    reference(&member)?;
                }
            }
            for filter in filters.filter_map(Yaml::as_str) {
                reference(filter)?;
            }
        }
        Ok(origins)
    }

    pub(super) fn verify(
        &self,
        key: &mut RuleKey,
        interval: &mut Duration,
    ) -> Result<(), RuleIssue> {
        let invalid = RuleIssue::InvalidDefinition;
        let provider = match self {
            Self::Geo(url) => {
                return if key.url == *url && key.format == Format::Binary && key.detour.is_none() {
                    Ok(())
                } else {
                    Err(invalid)
                };
            }
            Self::Provider(node) => *node,
        };
        if provider
            .get("type")
            .is_some_and(|v| v.as_str() != Some("http"))
            || provider.get("header").is_some()
        {
            return Err(invalid);
        }
        let url = provider.get("url").and_then(Yaml::as_str).ok_or(invalid)?;
        let valid = match provider.get("format").and_then(Yaml::as_str) {
            Some("srs") => key.url == url && key.format == Format::Binary,
            Some("sing-box-json") => key.url == url && key.format == Format::Source,
            _ => key.format == Format::Binary && known_mapping(url).as_ref() == Some(&key.url),
        };
        let proxy = provider
            .get("proxy")
            .map(|v| v.as_str().ok_or(invalid))
            .transpose()?;
        if !valid || key.detour.as_deref() != proxy.filter(|v| *v != "DIRECT") {
            return Err(invalid);
        }
        // The translator omits explicit DIRECT and JSON refresh intervals.
        // Keep these instructions for the backend downloader.
        key.detour = proxy.map(str::to_owned);
        if let Some(seconds) = provider.get("interval") {
            *interval = Duration::from_secs(
                seconds
                    .as_u64()
                    .filter(|n| *n > 0 && u32::try_from(*n).is_ok())
                    .ok_or(invalid)?,
            );
        }
        Ok(())
    }
}

// The translator's heuristic also matches arbitrary hosts and path fragments.
// Only accept a format substitution in the actual public repository.
fn known_mapping(url: &str) -> Option<String> {
    let path = url
        .strip_prefix("https://raw.githubusercontent.com/MetaCubeX/meta-rules-dat/")
        .or_else(|| url.strip_prefix("https://cdn.jsdelivr.net/gh/MetaCubeX/meta-rules-dat@"))?;
    let mut parts = path.strip_prefix("refs/heads/").unwrap_or(path).split('/');
    if !matches!(parts.next()?, "meta" | "release")
        || !matches!(parts.next()?, "geo" | "geo-lite")
        || !matches!(parts.next()?, "geosite" | "geoip")
        || !parts
            .next()?
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-@.!".contains(&c))
        || parts.next().is_some()
    {
        return None;
    }
    rulesets::mihomo_to_srs(url)
}
