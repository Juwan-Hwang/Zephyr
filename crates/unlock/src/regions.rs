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

/// Every bundled list as `(name, source, codes)`, allow-lists then
/// exclusions, each by name: the one reading of `data/regions.json` that
/// drift compares pages with.
#[must_use]
pub fn bundled() -> Vec<(String, String, std::collections::BTreeSet<String>)> {
    let sorted = |m: &HashMap<String, (String, HashSet<String>)>| {
        let mut v: Vec<_> = m
            .iter()
            .map(|(k, (src, set))| (k.clone(), src.clone(), set.iter().cloned().collect()))
            .collect();
        v.sort_by(|a: &(String, String, std::collections::BTreeSet<String>), b| a.0.cmp(&b.0));
        v
    };
    let mut all = sorted(&LISTS.allow);
    all.extend(sorted(&LISTS.deny));
    all
}

/// Outcome of looking a region up in one list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listed {
    Supported,
    NotSupported,
}

/// `region` against the allow-list `name` (`openai`, `anthropic`, `gemini_web`,
/// `gemini_api`, `antigravity`, `youtube_premium`) or deny-list
/// (`copilot_microsoft`, `github_copilot`).
#[must_use]
pub fn check(name: &str, region: &str) -> Option<Listed> {
    let code = region.to_ascii_uppercase();
    // Only a country can be on a list or off it: an empty, malformed or
    // placeholder code (XX, T1) has no answer in either kind of list.
    if !is_country(&code) {
        return None;
    }
    if let Some((_, set)) = LISTS.allow.get(name) {
        let parent = territory_parent(name, &code);
        return Some(
            if set.contains(&code) || parent.is_some_and(|p| set.contains(p)) {
                Listed::Supported
            } else {
                Listed::NotSupported
            },
        );
    }
    let (_, set) = LISTS.deny.get(name)?;
    Some(if set.contains(&code) {
        Listed::NotSupported
    } else {
        Listed::Supported
    })
}

/// Lists whose policy also covers the territories and dependencies of a
/// listed country, with the sentence that says so (`drift` checks it is
/// still on the page). Anthropic's: "Territories and dependencies of a
/// listed country are also supported (for example, Puerto Rico as a
/// territory of the United States)" (read 2026-12-20).
pub const TERRITORY_CLAUSES: &[(&str, &str)] = &[(
    "anthropic",
    "Territories and dependencies of a listed country are also supported",
)];

/// Territories and dependencies with their own ISO code, by the country
/// they belong to. Self-governing states in free association (the Cook
/// Islands, Niue) are left out: they are not a listed country's territory.
const TERRITORIES: &[(&str, &str)] = &[
    ("PR", "US"),
    ("GU", "US"),
    ("VI", "US"),
    ("AS", "US"),
    ("MP", "US"),
    ("UM", "US"),
    ("GI", "GB"),
    ("KY", "GB"),
    ("BM", "GB"),
    ("VG", "GB"),
    ("AI", "GB"),
    ("MS", "GB"),
    ("TC", "GB"),
    ("FK", "GB"),
    ("SH", "GB"),
    ("IO", "GB"),
    ("PN", "GB"),
    ("GS", "GB"),
    ("GG", "GB"),
    ("JE", "GB"),
    ("IM", "GB"),
    ("GF", "FR"),
    ("GP", "FR"),
    ("MQ", "FR"),
    ("RE", "FR"),
    ("YT", "FR"),
    ("NC", "FR"),
    ("PF", "FR"),
    ("PM", "FR"),
    ("WF", "FR"),
    ("BL", "FR"),
    ("MF", "FR"),
    ("TF", "FR"),
    ("AW", "NL"),
    ("CW", "NL"),
    ("SX", "NL"),
    ("BQ", "NL"),
    ("GL", "DK"),
    ("FO", "DK"),
    ("CX", "AU"),
    ("CC", "AU"),
    ("NF", "AU"),
    ("HM", "AU"),
    ("TK", "NZ"),
    ("SJ", "NO"),
    ("BV", "NO"),
    ("AX", "FI"),
];

/// The country `code` is a territory of, when the list `name` covers
/// territories (`TERRITORY_CLAUSES`).
fn territory_parent(name: &str, code: &str) -> Option<&'static str> {
    if !TERRITORY_CLAUSES.iter().any(|(list, _)| *list == name) {
        return None;
    }
    TERRITORIES
        .iter()
        .find(|(territory, _)| *territory == code)
        .map(|(_, parent)| *parent)
}

/// An ISO 3166-1 alpha-2 country code (upper case), Kosovo's XK included.
#[must_use]
pub fn is_country(code: &str) -> bool {
    static CODES: LazyLock<HashSet<&'static str>> =
        LazyLock::new(|| ISO3.values().map(String::as_str).collect());
    code.len() == 2 && CODES.contains(code)
}

/// Whether `name` is a deny-list (countries excluded) rather than an
/// allow-list.
#[must_use]
pub fn is_exclusion_list(name: &str) -> bool {
    LISTS.deny.contains_key(name)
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
    fn every_listed_country_has_a_name() {
        // Gemini's location fallback reads a country name: each listed code
        // must be reachable from one (Kosovo was not).
        let named: HashSet<&str> = NAMES.values().map(String::as_str).collect();
        for (list, _, codes) in bundled() {
            for c in codes {
                assert!(named.contains(c.as_str()), "{list}: {c}");
            }
        }
        assert_eq!(name_to_2("Kosovo").as_deref(), Some("XK"));
    }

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
        assert_eq!(check("copilot_microsoft", "IR"), Some(NotSupported));
        // US comprehensive sanctions on Syria ended (the check leaves SY
        // undetermined rather than reading this list).
        assert_eq!(check("copilot_microsoft", "SY"), Some(Supported));
        assert_eq!(check("github_copilot", "CN"), Some(Supported));
        assert_eq!(check("github_copilot", "RU"), Some(NotSupported));
    }

    #[test]
    fn anthropic_covers_territories_of_listed_countries() {
        assert_eq!(check("anthropic", "PR"), Some(Listed::Supported));
        assert_eq!(check("anthropic", "gu"), Some(Listed::Supported));
        assert_eq!(check("anthropic", "RE"), Some(Listed::Supported));
        // Hong Kong and Macau belong to a country the policy does not list.
        assert_eq!(check("anthropic", "HK"), Some(Listed::NotSupported));
        assert_eq!(check("anthropic", "CK"), Some(Listed::NotSupported));
        // Only Anthropic's policy says so.
        assert_eq!(check("openai", "PR"), Some(Listed::NotSupported));
        for (territory, parent) in TERRITORIES {
            assert!(is_country(territory) && is_country(parent), "{territory}");
        }
    }

    #[test]
    fn only_countries_are_looked_up() {
        for code in ["", "XX", "T1", "U", "USA", "12"] {
            assert_eq!(check("copilot_microsoft", code), None, "{code:?}");
            assert_eq!(check("openai", code), None, "{code:?}");
        }
        assert!(is_country("XK") && is_country("TW") && !is_country("XX"));
        assert_eq!(check("copilot_microsoft", "hk"), Some(Listed::Supported));
        assert!(is_exclusion_list("copilot_microsoft") && !is_exclusion_list("openai"));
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
