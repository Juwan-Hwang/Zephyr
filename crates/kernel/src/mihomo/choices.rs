//! Selection evidence for a bundled rollback. The exact accepted configuration
//! and local dependencies are verified separately. Names never go into logs.
use crate::ClashRequest;
use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{collections::BTreeMap, fmt};
use zephyr_core::config::sanitizer::merged_mapping_get;

#[derive(Deserialize)]
struct Sample {
    #[serde(deserialize_with = "unique")]
    proxies: BTreeMap<String, Entry>,
}

#[derive(Deserialize)]
struct Providers {
    #[serde(deserialize_with = "unique")]
    providers: BTreeMap<String, Provider>,
}

#[derive(Deserialize)]
struct Provider {
    name: String,
    #[serde(rename = "vehicleType")]
    vehicle: String,
    proxies: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "provider-name")]
    provider: String,
    #[serde(rename = "dialer-proxy")]
    dialer: String,
    all: Option<Vec<String>>,
    now: Option<String>,
    fixed: Option<String>,
}

fn unique<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<BTreeMap<String, T>, D::Error> {
    struct Entries<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Entries<T> {
        type Value = BTreeMap<String, T>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("unique proxy entries")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut items = BTreeMap::new();
            while let Some((name, entry)) = map.next_entry::<String, T>()? {
                if name.is_empty() || items.insert(name, entry).is_some() {
                    return Err(de::Error::custom("ambiguous proxy entry"));
                }
            }
            Ok(items)
        }
    }
    d.deserialize_map(Entries(std::marker::PhantomData))
}

#[derive(PartialEq, Eq, Serialize)]
struct Node {
    kind: String,
    provider: String,
    dialer: String,
    members: Option<Vec<String>>,
    selected: Option<String>,
}

/// Compare complete samples, including implicit GLOBAL and manual pins on
/// automatic groups. Health, history and unpinned test winners are volatile.
#[derive(PartialEq, Eq, Serialize)]
pub struct Choices(BTreeMap<String, Node>);

impl Entry {
    fn checked(self, expected: Option<&str>) -> Option<Node> {
        if self.kind.is_empty() || expected.is_some_and(|kind| kind != self.kind) {
            return None;
        }
        let selected = match self.kind.as_str() {
            "Selector" if self.fixed.is_none() => Some(self.now?),
            "URLTest" | "Fallback" => {
                if !self.all.as_ref()?.contains(self.now.as_ref()?) {
                    return None;
                }
                let pin = Some(self.fixed?).filter(|v| !v.is_empty());
                if pin.is_some() && pin != self.now {
                    return None;
                }
                pin
            }
            "LoadBalance" if self.fixed.is_none() => None,
            "Selector" | "LoadBalance" => return None,
            _ if self.all.is_none() && self.fixed.is_none() && expected.is_none() => None,
            _ => return None,
        };
        if let Some(members) = &self.all {
            if expected.is_none()
                || members.is_empty()
                || members
                    .iter()
                    .any(|name| name.is_empty() || name == &self.name)
                || selected
                    .as_ref()
                    .is_some_and(|name| !members.contains(name))
            {
                return None;
            }
        } else if expected.is_some()
            || selected.is_some()
            || matches!(self.kind.as_str(), "URLTest" | "Fallback" | "LoadBalance")
        {
            return None;
        }
        Some(Node {
            kind: self.kind,
            provider: self.provider,
            dialer: self.dialer,
            members: self.all,
            selected,
        })
    }
}

fn add_providers(
    nodes: &mut BTreeMap<String, Node>,
    root: &serde_yaml::Mapping,
    body: &[u8],
) -> Option<()> {
    let sample: Providers = serde_json::from_slice(body).ok()?;
    let declared = match merged_mapping_get(root, "proxy-providers", 0) {
        Some(v) => Some(v.as_mapping()?),
        None => None,
    };
    let mut count = 0;
    for (name, provider) in sample.providers {
        if name != provider.name {
            return None;
        }
        // Compatible providers expose the ordinary top-level nodes again.
        if provider.vehicle == "Compatible" {
            continue;
        }
        let definition = declared?.get(name.as_str())?.as_mapping()?;
        let source = merged_mapping_get(definition, "type", 0)?.as_str()?;
        if !source.eq_ignore_ascii_case(&provider.vehicle) {
            return None;
        }
        count += 1;
        for entry in provider.proxies {
            if entry.name.is_empty()
                || entry.provider != name
                || nodes
                    .insert(entry.name.clone(), entry.checked(None)?)
                    .is_some()
            {
                return None;
            }
        }
    }
    (count == declared.map_or(0, serde_yaml::Mapping::len)).then_some(())
}

impl Choices {
    /// Bind controller names and kinds to the delivered group declarations,
    /// including merged YAML keys. Never infer a missing selector's default.
    #[must_use]
    pub fn read(delivered: &str, body: &[u8], providers: &[u8]) -> Option<Self> {
        let sample: Sample = serde_json::from_slice(body).ok()?;
        let document: serde_yaml::Value = serde_yaml::from_str(delivered).ok()?;
        let mut expected = BTreeMap::new();
        if let Some(groups) = merged_mapping_get(document.as_mapping()?, "proxy-groups", 0) {
            for group in groups.as_sequence()? {
                let map = group.as_mapping()?;
                let name = merged_mapping_get(map, "name", 0)?.as_str()?;
                let kind = match merged_mapping_get(map, "type", 0)?.as_str()? {
                    "select" => "Selector",
                    "url-test" => "URLTest",
                    "fallback" => "Fallback",
                    "load-balance" => "LoadBalance",
                    _ => return None,
                };
                if expected.insert(name, kind).is_some() {
                    return None;
                }
            }
        }
        expected.entry("GLOBAL").or_insert("Selector");
        let mut nodes = BTreeMap::new();
        for (name, entry) in sample.proxies {
            if name != entry.name || !entry.provider.is_empty() {
                return None;
            }
            let node = entry.checked(expected.remove(name.as_str()))?;
            nodes.insert(name, node);
        }
        add_providers(&mut nodes, document.as_mapping()?, providers)?;
        if nodes.values().any(|node| {
            (!node.dialer.is_empty() && !nodes.contains_key(&node.dialer))
                || node
                    .members
                    .iter()
                    .flatten()
                    .any(|name| name == "COMPATIBLE" || !nodes.contains_key(name))
        }) {
            return None;
        }
        expected.is_empty().then_some(Self(nodes))
    }

    /// Stable serialization for the host's topology digest. Preserve group member
    /// order, provider and dialer identity but exclude the mutable pins.
    #[must_use]
    pub fn topology(&self) -> impl Serialize + '_ {
        self.0
            .iter()
            .map(|(name, node)| {
                (
                    name,
                    &node.kind,
                    &node.provider,
                    &node.dialer,
                    &node.members,
                )
            })
            .collect::<Vec<_>>()
    }

    #[must_use]
    pub fn selections(&self) -> BTreeMap<String, String> {
        self.0
            .iter()
            .filter_map(|(name, node)| Some((name.clone(), node.selected.clone()?)))
            .collect()
    }

    /// Use only for a private replacement after checking the same topology
    /// and delivery. Validate every change before returning the first write.
    /// The caller must re-read all groups even after a successful response.
    #[must_use]
    pub fn restore(&self, selections: &BTreeMap<String, String>) -> Option<Vec<ClashRequest>> {
        let mut writes = Vec::new();
        let mut found = 0;
        for (name, node) in &self.0 {
            let wanted = selections.get(name);
            let automatic = matches!(node.kind.as_str(), "URLTest" | "Fallback");
            if let Some(member) = wanted {
                if (!automatic && node.kind != "Selector")
                    || !node.members.as_ref()?.contains(member)
                {
                    return None;
                }
                found += 1;
            } else if node.kind == "Selector" {
                return None;
            }
            if node.selected.as_ref() == wanted {
                continue;
            }
            // URL path segments must not collapse or normalize to another group.
            if matches!(name.as_str(), "." | "..") || name.chars().any(char::is_control) {
                return None;
            }
            let request = match wanted {
                Some(member) => ClashRequest::select(name, member),
                None if automatic => ClashRequest::release_pin(name),
                None => return None,
            };
            writes.push(request);
        }
        (found == selections.len()).then_some(writes)
    }

    #[must_use]
    pub fn selected(&self, group: &str) -> Option<&str> {
        self.0.get(group)?.selected.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = "base: &defaults {type: fallback}\nproxy-groups: [{name: G, <<: *defaults, use: [P]}]\nproxy-providers: {P: {type: inline}}";
    const PROXIES: &str = r#"{"proxies":{
      "GLOBAL":{"name":"GLOBAL","type":"Selector","provider-name":"","dialer-proxy":"","all":["G","DIRECT"],"now":"G"},
      "DIRECT":{"name":"DIRECT","type":"Direct","provider-name":"","dialer-proxy":""},
      "G":{"name":"G","type":"Fallback","provider-name":"","dialer-proxy":"","all":["ONE","TWO"],"fixed":"","now":"ONE"}}}"#;
    const PROVIDERS: &str = r#"{"providers":{"P":{"name":"P","vehicleType":"Inline","proxies":[
      {"name":"ONE","provider-name":"P","dialer-proxy":"TWO","type":"Http"},
      {"name":"TWO","provider-name":"P","dialer-proxy":"","type":"Socks5"}]}}}"#;

    fn read(proxies: &str, providers: &str) -> Option<Choices> {
        Choices::read(YAML, proxies.as_bytes(), providers.as_bytes())
    }

    #[test]
    fn ignore_only_automatic_winners_and_volatile_probe_data() -> Result<(), &'static str> {
        let expected = read(PROXIES, PROVIDERS).ok_or("sample")?;
        assert_eq!(expected.selected("GLOBAL"), Some("G"));
        assert_eq!(expected.selected("G"), None);
        let auto = PROXIES.replace(r#""now":"ONE""#, r#""now":"TWO","alive":false"#);
        assert!(read(&auto, PROVIDERS).as_ref() == Some(&expected));
        let pin = PROXIES.replace(r#""fixed":"""#, r#""fixed":"ONE""#);
        let pinned = read(&pin, PROVIDERS).ok_or("pin")?;
        assert!(pinned != expected);
        assert_eq!(pinned.selected("G"), Some("ONE"));
        let rerouted = PROVIDERS.replace(r#""dialer-proxy":"TWO""#, r#""dialer-proxy":"DIRECT""#);
        assert!(read(PROXIES, &rerouted).ok_or("changed chain")? != expected);
        Ok(())
    }

    #[test]
    fn replay_validates_the_entire_selection_before_any_write() -> Result<(), &'static str> {
        let base = read(PROXIES, PROVIDERS).ok_or("base")?;
        let pinned = read(
            &PROXIES.replace(r#""fixed":"""#, r#""fixed":"ONE""#),
            PROVIDERS,
        )
        .ok_or("pin")?;
        let topology = |choices: &Choices| serde_json::to_vec(&choices.topology()).ok();
        assert_eq!(topology(&base), topology(&pinned));
        let rerouted = PROVIDERS.replace(r#""dialer-proxy":"TWO""#, r#""dialer-proxy":"DIRECT""#);
        assert_ne!(
            topology(&base),
            topology(&read(PROXIES, &rerouted).ok_or("dialer")?)
        );
        let mut wanted = base.selections();
        assert_eq!(base.restore(&wanted), Some(vec![]));
        assert_eq!(
            pinned.restore(&wanted),
            Some(vec![ClashRequest::release_pin("G")])
        );
        assert_eq!(
            base.restore(&pinned.selections()),
            Some(vec![ClashRequest::select("G", "ONE")])
        );
        wanted.insert("GLOBAL".to_owned(), "DIRECT".to_owned());
        assert_eq!(
            base.restore(&wanted),
            Some(vec![ClashRequest::select("GLOBAL", "DIRECT")])
        );
        for name in ["G", "ONE", "missing"] {
            wanted.insert(name.to_owned(), "DIRECT".to_owned());
            assert!(base.restore(&wanted).is_none());
            wanted.remove(name);
        }
        assert!(base.restore(&BTreeMap::new()).is_none());
        Ok(())
    }

    #[test]
    fn reject_lost_choices_ambiguous_members_and_incomplete_samples() {
        for sample in [
            PROXIES.replace("GLOBAL", "renamed"),
            PROXIES.replace("Fallback", "Selector"),
            PROXIES.replace(r#""now":"G""#, r#""now":"lost""#),
            PROXIES.replace(r#""now":"ONE""#, r#""now":"lost""#),
            PROXIES.replace(r#""fixed":"""#, r#""fixed":"TWO""#),
            PROXIES.replace(r#""name":"G""#, r#""name":"renamed""#),
            PROXIES.replace(r#""all":["ONE","TWO"]"#, r#""all":[]"#),
        ] {
            assert!(read(&sample, PROVIDERS).is_none());
        }
        for providers in [
            PROVIDERS.replace("Inline", "HTTP"),
            PROVIDERS.replace("ONE", "TWO"),
            PROVIDERS.replace("ONE", "DIRECT"),
            PROVIDERS.replace("ONE", "other"),
            PROVIDERS.replace(r#""provider-name":"P""#, r#""provider-name":"other""#),
            r#"{"providers":{}}"#.to_owned(),
        ] {
            assert!(read(PROXIES, &providers).is_none());
        }
    }
}
