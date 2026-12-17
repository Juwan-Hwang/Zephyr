//! Supported-region lists (official where the source says so; the Microsoft
//! Copilot exclusions are inferred, see its note), as fetched on the date in
//! `data/regions.json`. Refresh them from the sources recorded there; never
//! edit a list by hand.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use serde::Deserialize;

#[derive(Deserialize, Default)]
struct File {
    fetched_at: String,
    lists: HashMap<String, Entry>,
    excluded: HashMap<String, Entry>,
}

#[derive(Deserialize)]
struct Entry {
    source: String,
    iso2: Vec<String>,
}

pub struct Lists {
    pub fetched_at: String,
    allow: HashMap<String, (String, HashSet<String>)>,
    deny: HashMap<String, (String, HashSet<String>)>,
}

static LISTS: LazyLock<Lists> = LazyLock::new(|| {
    // Validity is pinned by the tests below; a broken file yields empty lists.
    let f: File = serde_json::from_str(include_str!("../data/regions.json")).unwrap_or_default();
    let conv = |m: HashMap<String, Entry>| {
        m.into_iter()
            .map(|(k, e)| (k, (e.source, e.iso2.into_iter().collect())))
            .collect()
    };
    Lists {
        fetched_at: f.fetched_at,
        allow: conv(f.lists),
        deny: conv(f.excluded),
    }
});

static ISO3: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../data/iso3.json")).unwrap_or_default());
static NAMES: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../data/names.json")).unwrap_or_default());

#[must_use]
pub fn lists() -> &'static Lists {
    &LISTS
}

/// Outcome of looking a region up in one list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listed {
    Supported,
    NotSupported,
}

/// `region` against the allow-list `name` (`openai`, `anthropic`, `gemini_web`,
/// `gemini_api`, `antigravity`) or deny-list (`copilot_microsoft`, `github_copilot`).
#[must_use]
pub fn check(name: &str, region: &str) -> Option<Listed> {
    let code = region.to_ascii_uppercase();
    if let Some((_, set)) = LISTS.allow.get(name) {
        return Some(if set.contains(&code) {
            Listed::Supported
        } else {
            Listed::NotSupported
        });
    }
    let (_, set) = LISTS.deny.get(name)?;
    Some(if set.contains(&code) {
        Listed::NotSupported
    } else {
        Listed::Supported
    })
}

#[must_use]
pub fn source(name: &str) -> Option<&'static str> {
    LISTS
        .allow
        .get(name)
        .or_else(|| LISTS.deny.get(name))
        .map(|(s, _)| s.as_str())
}

#[must_use]
pub fn alpha3_to_2(code: &str) -> Option<String> {
    ISO3.get(&code.to_ascii_uppercase()).cloned()
}

/// English country name (as Google writes it) to alpha-2.
#[must_use]
pub fn name_to_2(name: &str) -> Option<String> {
    NAMES.get(&name.trim().to_lowercase()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_match_official_reading_of_2026_12_15() {
        use Listed::*;
        for (list, cn, hk, mo, tw) in [
            (
                "openai",
                NotSupported,
                NotSupported,
                NotSupported,
                Supported,
            ),
            (
                "anthropic",
                NotSupported,
                NotSupported,
                NotSupported,
                Supported,
            ),
            (
                "gemini_api",
                NotSupported,
                NotSupported,
                NotSupported,
                Supported,
            ),
            ("gemini_web", NotSupported, Supported, Supported, Supported),
            ("antigravity", NotSupported, Supported, Supported, Supported),
        ] {
            assert_eq!(check(list, "CN"), Some(cn), "{list} CN");
            assert_eq!(check(list, "HK"), Some(hk), "{list} HK");
            assert_eq!(check(list, "MO"), Some(mo), "{list} MO");
            assert_eq!(check(list, "TW"), Some(tw), "{list} TW");
            assert_eq!(check(list, "US"), Some(Supported), "{list} US");
            assert_eq!(check(list, "RU"), Some(NotSupported), "{list} RU");
        }
        assert_eq!(check("copilot_microsoft", "HK"), Some(Supported));
        assert_eq!(check("copilot_microsoft", "CN"), Some(NotSupported));
        assert_eq!(check("github_copilot", "CN"), Some(Supported));
        assert_eq!(check("github_copilot", "RU"), Some(NotSupported));
    }

    #[test]
    fn codes() {
        assert_eq!(alpha3_to_2("USA").as_deref(), Some("US"));
        assert_eq!(alpha3_to_2("TWN").as_deref(), Some("TW"));
        assert_eq!(name_to_2("USA").as_deref(), Some("US"));
        assert_eq!(name_to_2("Taiwan").as_deref(), Some("TW"));
        assert_eq!(name_to_2("Japan").as_deref(), Some("JP"));
    }
}
