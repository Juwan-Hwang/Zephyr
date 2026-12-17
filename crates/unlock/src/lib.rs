//! Availability checks for AI services and streaming catalogues.
//!
//! Every check reads the service's own answer for the request it receives
//! (an error code, a redirect to the service's "unavailable" page, a field the
//! service fills from the caller's address). Third-party `GeoIP` is never used to
//! reach a verdict. When the only region signal a service exposes is the
//! country its CDN edge reports, the verdict is compared against the service's
//! published list and marked [`Basis::OfficialList`], which is weaker than
//! [`Basis::ServiceResponse`].
//!
//! A request answered by a WAF block, a rate limit, a server error or a
//! network failure gives no verdict of its own: it says nothing about region,
//! and a check with nothing else to go on is [`Verdict::Undetermined`] (a
//! check that also asked another endpoint may still answer from that one). A bot challenge
//! does too; the edge country is kept as the region it was seen from, but the
//! official list does not stand in for the page's own answer.
//!
//! The caller supplies the [`reqwest::Client`] builder, so in Zephyr the
//! requests go through the speed-test listener bound to the node under test.

pub mod ai;
pub mod drift;
mod http;
pub mod regions;
pub mod rules;
pub mod streaming;

use futures_util::StreamExt as _;
use std::time::{Duration, Instant};

use serde::Serialize;

pub use http::{Probe, PublicDns};
pub use rules::{Note, Verification};

/// First capture group of `re` in `s`.
pub(crate) fn cap1(re: &Option<regex::Regex>, s: &str) -> Option<String> {
    re.as_ref()?
        .captures(s)?
        .get(1)
        .map(|m| m.as_str().to_owned())
}

/// First capture group of `re` in `s`, when it is a real country code: a
/// placeholder (XX, ZZ) or an unknown code is no reading at all.
pub(crate) fn cap_country(re: &Option<regex::Regex>, s: &str) -> Option<String> {
    cap1(re, s).filter(|c| regions::is_country(c))
}

/// Whether `url` is HTTPS on one of `domains` or a subdomain of one. A
/// redirect that ended anywhere else (a portal, an interceptor) is not the
/// service's own answer, whatever the page says.
pub(crate) fn on_site(url: &str, domains: &[&str]) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|u| {
        u.scheme() == "https"
            && u.host_str().is_some_and(|raw| {
                let h = raw.trim_end_matches('.').to_ascii_lowercase();
                domains
                    .iter()
                    .any(|d| h == *d || h.strip_suffix(d).is_some_and(|rest| rest.ends_with('.')))
            })
    })
}

/// Amazon's own storefront domains, the ones Prime Video can hand a region
/// over to. A host only shaped like one (`amazon.bad.io`) is someone else's.
const AMAZON_STOREFRONTS: &[&str] = &[
    "amazon.com",
    "amazon.ca",
    "amazon.com.mx",
    "amazon.com.br",
    "amazon.co.uk",
    "amazon.de",
    "amazon.fr",
    "amazon.it",
    "amazon.es",
    "amazon.nl",
    "amazon.se",
    "amazon.pl",
    "amazon.com.be",
    "amazon.com.tr",
    "amazon.ae",
    "amazon.sa",
    "amazon.eg",
    "amazon.in",
    "amazon.co.jp",
    "amazon.sg",
    "amazon.com.au",
    "amazon.cn",
    "amazon.co.za",
    "amazon.ie",
];

/// An Amazon storefront host (`www.amazon.com`, `amazon.co.jp`, ...): Prime
/// Video can hand a region over to its Amazon store.
fn is_amazon_host(url: &str) -> bool {
    on_site(url, AMAZON_STOREFRONTS)
}

/// Whether the final URL of a followed request is still the service's own
/// site, for the checks that follow redirects (shared with drift replay).
pub(crate) fn on_service_site(service: &str, url: &str) -> bool {
    match service {
        "netflix" => on_site(url, &["netflix.com"]),
        "youtube_premium" => on_site(url, &["youtube.com"]),
        "prime_video" => on_site(url, &["primevideo.com"]) || is_amazon_host(url),
        // windsurf.com hands the site to devin.ai (`308` to
        // https://devin.ai/desktop, every exit seen 2026-12-19); its
        // `/restricted` page is still on windsurf.com.
        "windsurf" => on_site(url, &["windsurf.com", "devin.ai"]),
        "viu" => on_site(url, &["viu.com"]),
        _ => false,
    }
}

/// What the service decided for this network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The service lets this network in.
    Available,
    /// The service refuses this network (region, proxy or IP-type ban).
    Restricted,
    /// Partly usable, such as Netflix originals only, or a service whose
    /// account-level check cannot be seen from the network.
    Partial,
    /// No region verdict could be read: challenge, WAF, rate limit, network
    /// error, or a response this version does not recognise.
    Undetermined,
}

/// What a verdict rests on, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// The service's own response to this request (error code, redirect to
    /// its unavailable page, availability field).
    ServiceResponse,
    /// The country the service's edge reports, checked against the service's
    /// published list.
    OfficialList,
    /// Derived from another product's signal (same provider, same list).
    Inferred,
    /// Nothing to rest on.
    None,
}

/// Where the product runs, since one provider often treats them differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Web,
    App,
    Api,
    Cli,
    Ide,
    Stream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Ai,
    Streaming,
}

/// One observation a verdict was built from, kept so the UI can show why.
#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    /// Request, e.g. `GET api.openai.com/v1/models`.
    pub request: String,
    /// What came back, trimmed: status and the matching field or text.
    pub observed: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub id: &'static str,
    pub name: &'static str,
    pub category: Category,
    pub surface: Surface,
    pub verdict: Verdict,
    pub basis: Basis,
    /// ISO 3166-1 alpha-2 region the verdict was read for: the region the
    /// service itself reported, or, for a verdict inferred from a published
    /// list (`basis` is `inferred` or `official_list`), the region that list
    /// was checked against. Where that region came from (the service's own
    /// field, its edge's trace, or a neutral trace such as
    /// `www.cloudflare.com` for GitHub Copilot and Cursor) is in `evidence`;
    /// the desktop does not count a region copied from a trace as the
    /// service's own reading.
    pub region: Option<String>,
    /// The service's reason as it gave it (`unsupported_country_region_territory`,
    /// `forbidden-location`, `anonymous_ip`), or why no verdict was read.
    pub reason: Option<String>,
    /// Short note for the user, such as what the network check cannot see
    /// (English; the app translates `note_key` instead).
    pub note: Option<&'static str>,
    /// Stable key of `note` (`rules::notes`), for translation.
    pub note_key: Option<&'static str>,
    pub evidence: Vec<Evidence>,
    pub elapsed_ms: u64,
    /// How much of this check's rule was confirmed from real exits.
    pub verification: Verification,
    /// `YYYY-MM-DD` the rule was last confirmed.
    pub verified_at: &'static str,
    /// The rule was not confirmed within `rules::STALE_AFTER_DAYS`: the
    /// service may have changed its answer since.
    pub rule_stale: bool,
}

impl CheckResult {
    pub(crate) fn new(spec: &Spec) -> Self {
        let rule = rules::rule(spec.id);
        Self {
            id: spec.id,
            name: spec.name,
            category: spec.category,
            surface: spec.surface,
            verdict: Verdict::Undetermined,
            basis: Basis::None,
            region: None,
            reason: None,
            note: None,
            note_key: None,
            evidence: Vec::new(),
            elapsed_ms: 0,
            verification: rule.map_or(Verification::Unverified, |r| r.verification),
            verified_at: rule.map_or("", |r| r.verified_at),
            rule_stale: rule.is_none_or(|r| rules::is_stale(r, rules::today())),
        }
    }

    pub(crate) const fn set_note(&mut self, note: Note) {
        self.note = Some(note.en);
        self.note_key = Some(note.key);
    }

    pub(crate) const fn clear_note(&mut self) {
        self.note = None;
        self.note_key = None;
    }

    pub(crate) const fn set(&mut self, verdict: Verdict, basis: Basis) -> &mut Self {
        self.verdict = verdict;
        self.basis = basis;
        self
    }

    pub(crate) fn reason(&mut self, reason: impl Into<String>) -> &mut Self {
        self.reason = Some(reason.into());
        self
    }

    pub(crate) fn region(&mut self, region: Option<String>) -> &mut Self {
        if region.is_some() {
            self.region = region;
        }
        self
    }

    pub(crate) fn see(&mut self, request: impl Into<String>, observed: impl Into<String>) {
        self.evidence.push(Evidence {
            request: request.into(),
            observed: observed.into(),
        });
    }

    pub(crate) fn undetermined(&mut self, why: impl Into<String>) -> &mut Self {
        self.set(Verdict::Undetermined, Basis::None).reason(why)
    }
}

/// Static description of a check.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Spec {
    pub id: &'static str,
    pub name: &'static str,
    pub category: Category,
    pub surface: Surface,
}

/// Every check this crate knows, in display order.
#[must_use]
pub fn catalog() -> Vec<Spec> {
    let mut all = ai::specs();
    all.extend(streaming::specs());
    all
}

/// Run the checks whose id is in `only` (all when empty), concurrently,
/// through `probe`. Each check has its own deadline, which bounds how long a
/// slow service can hold one of the slots; a check that runs out keeps the
/// evidence it gathered. At most `MAX_IN_FLIGHT` run at once: 26 checks
/// opening connections together through one proxy hop made the later ones
/// miss the 8 s connect timeout on slow links (seen 2026-12-15 from a
/// mainland line), which read as "timeout" rather than an answer.
pub async fn run(probe: &Probe, only: &[String], per_check: Duration) -> Vec<CheckResult> {
    let specs = catalog()
        .into_iter()
        .filter(|s| only.is_empty() || only.iter().any(|o| o == s.id));
    // Owned `Spec`s (it is `Copy`): a closure over `&Spec` makes the future
    // generic over that borrow's lifetime, which a Tauri command's `Send`
    // bound cannot prove ("FnOnce is not general enough").
    let jobs = specs.enumerate().map(|(index, spec)| async move {
        let started = Instant::now();
        let mut result = CheckResult::new(&spec);
        if tokio::time::timeout(per_check, dispatch(probe, &spec, &mut result))
            .await
            .is_err()
        {
            // Whatever the check read before the deadline stays as evidence;
            // a verdict it had not finished is not kept.
            result.undetermined("timeout");
            result.region = None;
            result.clear_note();
        }
        result.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        (index, result)
    });
    // A slot frees as soon as its check ends, whatever the order: a slow
    // first check does not hold back the rest. Catalogue order is restored
    // afterwards.
    let mut done: Vec<(usize, CheckResult)> = futures_util::stream::iter(jobs)
        .buffer_unordered(MAX_IN_FLIGHT)
        .collect()
        .await;
    done.sort_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, result)| result).collect()
}

const MAX_IN_FLIGHT: usize = 6;

async fn dispatch(probe: &Probe, spec: &Spec, r: &mut CheckResult) {
    match spec.category {
        Category::Ai => ai::run(probe, spec, r).await,
        Category::Streaming => streaming::run(probe, spec, r).await,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn spec(id: &str) -> Spec {
        catalog().into_iter().find(|s| s.id == id).unwrap()
    }

    #[test]
    fn service_sites_are_their_own_hosts() {
        assert!(on_service_site(
            "netflix",
            "https://www.netflix.com/title/1"
        ));
        assert!(!on_service_site(
            "netflix",
            "https://notnetflix.com/title/1"
        ));
        assert!(!on_service_site(
            "netflix",
            "http://www.netflix.com/title/1"
        ));
        assert!(on_service_site(
            "youtube_premium",
            "https://www.youtube.com/premium"
        ));
        assert!(!on_service_site(
            "youtube_premium",
            "https://consent.google.com/"
        ));
        assert!(on_service_site(
            "prime_video",
            "https://www.primevideo.com/"
        ));
        assert!(on_service_site(
            "prime_video",
            "https://www.amazon.co.jp/gp/video"
        ));
        assert!(on_service_site(
            "prime_video",
            "https://www.amazon.com/Amazon-Video"
        ));
        assert!(!on_service_site(
            "prime_video",
            "https://amazon.example.org/"
        ));
        assert!(!on_service_site("prime_video", "https://amazon.bad.io/"));
        assert!(!on_service_site(
            "prime_video",
            "https://www.amazon.co.bad/"
        ));
        assert!(!on_service_site("prime_video", "https://notamazon.com/"));
        assert!(!on_service_site("prime_video", "https://portal.example/"));
        assert!(!on_service_site("unknown", "https://www.netflix.com/"));
    }

    /// The JSON the desktop app receives from `unlock_check`. The same file
    /// is the fixture of the frontend's contract test
    /// (`apps/desktop/src/ui/unlock/contract.test.js`), so a field renamed
    /// here fails both sides.
    #[test]
    fn serialized_shape_matches_the_contract_fixture() {
        let mut ok = CheckResult::new(&spec("openai_api"));
        ok.set(Verdict::Available, Basis::ServiceResponse)
            .region(Some("JP".into()));
        ok.see(
            "GET api.openai.com/cdn-cgi/trace",
            "ip=2001:db8:1::1 loc=JP warp=off",
        );
        ok.see(
            "GET api.openai.com/v1/models",
            r#"401 {"error":{"type":"invalid_request_error"}}"#,
        );
        ok.elapsed_ms = 812;

        let mut denied = CheckResult::new(&spec("claude"));
        denied
            .set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("app-unavailable-in-region")
            .region(Some("HK".into()));
        denied.see(
            "GET claude.ai/",
            "302 location=https://claude.ai/app-unavailable-in-region cf-mitigated=-",
        );
        denied.elapsed_ms = 640;

        let mut originals = CheckResult::new(&spec("netflix"));
        originals
            .set(Verdict::Partial, Basis::ServiceResponse)
            .reason("originals_only")
            .region(Some("US".into()));
        originals.elapsed_ms = 2310;

        let mut inferred = CheckResult::new(&spec("codex"));
        inferred
            .set(Verdict::Available, Basis::Inferred)
            .region(Some("JP".into()));
        inferred.set_note(rules::notes::CODEX_INHERITS_API);
        inferred.elapsed_ms = 790;

        let mut pending = CheckResult::new(&spec("gemini"));
        pending.undetermined("google_sorry");
        pending.see("GET gemini.google.com/app", "302 → google.com/sorry");
        pending.elapsed_ms = 1500;

        let mut all = vec![ok, denied, originals, inferred, pending];
        // `rule_stale` follows today's date; pin it so the shape is compared.
        for (i, r) in all.iter_mut().enumerate() {
            r.rule_stale = i == 3;
        }
        let got = serde_json::to_value(&all).unwrap();
        let want: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/contract/check-results.json"
        ))
        .unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn rule_metadata_is_attached() {
        let r = CheckResult::new(&spec("bahamut"));
        assert_eq!(r.verification, Verification::Unverified);
        assert_eq!(r.verified_at, "2026-12-15");
        let fresh = rules::parse_date(r.verified_at).unwrap();
        assert!(!rules::is_stale(rules::rule("bahamut").unwrap(), fresh + 1));
    }
}
