//! Streaming catalogues. Each check's rule (the signal it reads, how far it
//! was confirmed and the answer shapes drift replays) is in `rules.rs`.

use std::sync::LazyLock;

use regex::Regex;

use crate::rules::notes;
use crate::{Basis, Category, CheckResult, Probe, Spec, Surface, Verdict};

macro_rules! spec {
    ($id:literal, $name:literal) => {
        Spec {
            id: $id,
            name: $name,
            category: Category::Streaming,
            surface: Surface::Stream,
        }
    };
}

#[must_use]
pub fn specs() -> Vec<Spec> {
    vec![
        spec!("netflix", "Netflix"),
        spec!("disney", "Disney+"),
        spec!("youtube_premium", "YouTube Premium"),
        spec!("prime_video", "Prime Video"),
        spec!("tiktok", "TikTok"),
        spec!("bbc_iplayer", "BBC iPlayer"),
        spec!("abema", "Abema"),
        spec!("bilibili_hmt", "Bilibili HK/MO/TW"),
        spec!("bilibili_tw", "Bilibili Taiwan"),
        spec!("bahamut", "Bahamut Anime Crazy"),
        spec!("viu", "Viu"),
    ]
}

/// Run the check `spec` into `r` (a result made for it), so the evidence
/// gathered so far survives if the caller's deadline cuts the check short.
pub async fn run(p: &Probe, spec: &Spec, r: &mut CheckResult) {
    match spec.id {
        "netflix" => netflix(p, r).await,
        "disney" => disney(p, r).await,
        "youtube_premium" => youtube(p, r).await,
        "prime_video" => prime(p, r).await,
        "tiktok" => tiktok(p, r).await,
        "bbc_iplayer" => bbc(p, r).await,
        "abema" => abema(p, r).await,
        "bilibili_hmt" => bilibili(p, r, "18281381", "29892777", "183799").await,
        "bilibili_tw" => bilibili(p, r, "50762638", "100279344", "268176").await,
        "bahamut" => bahamut(p, r).await,
        "viu" => viu(p, r).await,
        _ => {
            r.undetermined("unknown check");
        }
    }
}

// ---------------------------------------------------------------- Netflix

static NF_COUNTRY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""requestCountry":\{[^}]*?"id":"([A-Z]{2})""#).ok());

#[derive(Debug, PartialEq, Eq)]
enum Title {
    Watchable,
    NotHere,
    Unknown(String),
}

/// The requested title's own `metaData.isAvailable`: the `metaData` object
/// whose `videoId` is `id`, read at that object's own level. Other titles
/// embedded on the page carry their own `isAvailable`, and a nested object
/// may sit before the flag, so neither a page-wide search nor a flat match is
/// used. Each object is decoded as JSON (plain, or escaped inside a script
/// string), so braces and quotes inside its strings are text, not structure.
/// `None` when no such object holds the flag.
pub(crate) fn own_availability(body: &str, id: &str) -> Option<bool> {
    // One pass over the page; each candidate's object is read no further
    // than `META_MAX`, and all of them together no further than the
    // response-wide budget, so overlapping objects that never close cannot
    // make the page be reread over and over.
    let mut budget = scan_budget(body);
    own_availability_within(body, id, &mut budget)
}

/// The characters [`own_availability`] may read in total for one page.
fn scan_budget(body: &str) -> usize {
    body.len().saturating_mul(2).max(META_MAX)
}

/// [`own_availability`] spending at most `budget` characters, which it
/// lowers by what it read.
fn own_availability_within(body: &str, id: &str, budget: &mut usize) -> Option<bool> {
    let re = NF_META.as_ref()?;
    re.find_iter(body).find_map(|m| {
        if *budget == 0 {
            return None;
        }
        let escaped = m.as_str().starts_with('\\');
        let rest = body.get(m.end()..)?;
        let obj = json_object(rest, escaped, budget)?;
        let v: serde_json::Value = serde_json::from_str(&obj).ok()?;
        let vid = v.get("videoId")?;
        let mine =
            vid.as_u64().map(|n| n.to_string()).as_deref() == Some(id) || vid.as_str() == Some(id);
        if mine {
            v.get("isAvailable")?.as_bool()
        } else {
            None
        }
    })
}

static NF_META: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"\\?"metaData\\?"\s*:\s*"#).ok());

/// How far one `metaData` object is read before it is given up on.
const META_MAX: usize = 256 * 1024;

/// The JSON object at the start of `s` (after optional spaces), as plain
/// JSON text: braces counted outside strings only, a JavaScript `\xHH`
/// escape rewritten as JSON's `\u00HH`. `escaped` reads it from
/// inside a script string, where every quote and backslash is escaped once.
fn json_object(s: &str, escaped: bool, budget: &mut usize) -> Option<String> {
    let mut out = String::new();
    let mut chars = s.char_indices().peekable();
    let mut depth = 0usize;
    let mut in_str = false;
    while let Some((i, raw)) = chars.next() {
        if i > META_MAX || *budget == 0 {
            return None;
        }
        *budget -= 1;
        let c = unescape_once(raw, &mut chars, escaped);
        if depth == 0 {
            if c.is_whitespace() {
                continue;
            }
            if c != '{' {
                return None;
            }
        }
        out.push(c);
        if in_str {
            match c {
                '\\' => {
                    // An escape: its next character is text. Netflix writes
                    // its page data as a JavaScript literal, whose `\xHH`
                    // (`"https:\x2F\x2Fwww.netflix.com…"`, every title page
                    // seen 2026-12-19) is not JSON: it is read as `\u00HH`.
                    let (_, raw_next) = chars.next()?;
                    let next = unescape_once(raw_next, &mut chars, escaped);
                    if next == 'x' {
                        let hi = chars.next()?.1;
                        let lo = chars.next()?.1;
                        if !(hi.is_ascii_hexdigit() && lo.is_ascii_hexdigit()) {
                            return None;
                        }
                        out.extend(['u', '0', '0', hi, lo]);
                    } else {
                        out.push(next);
                    }
                }
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(out);
                }
            }
            _ => {}
        }
    }
    None
}

/// One level of script-string escaping undone (`\\"` is `"`, `\\\\` is
/// `\\`), when the object sits inside a script string.
fn unescape_once(
    c: char,
    chars: &mut std::iter::Peekable<std::str::CharIndices<'_>>,
    escaped: bool,
) -> char {
    if !escaped || c != '\\' {
        return c;
    }
    match chars.peek().map(|&(_, n)| n) {
        Some(n @ ('"' | '\\' | '/')) => {
            chars.next();
            n
        }
        _ => c,
    }
}

/// One title page. The title's own `isAvailable:false` is Netflix saying it
/// is not in the catalogue for this request (the page then also shows "Oh
/// no!", which is not required: alone it is also the generic error page).
/// A 404 only means the ID does not exist, so it is never read as "not
/// available"; a page whose own flag cannot be read stays unknown.
/// Netflix's `requestCountry`, read the way the check reads it (a real
/// country code only). Shared with drift.
pub(crate) fn netflix_country(body: &str) -> Option<String> {
    crate::cap_country(&NF_COUNTRY, body)
}

async fn title(p: &Probe, id: &str) -> (Title, Option<String>, String) {
    let url = format!("https://www.netflix.com/title/{id}");
    let resp = match p.get_follow(&url).await {
        Ok(r) => r,
        // The failure stays in the evidence, as the other checks keep theirs.
        Err(e) => return (Title::Unknown(e.clone()), None, format!("error {e}")),
    };
    // A cut, failed or refused page is not read at all: neither its flag
    // nor its country is this request's answer, and a clean page can
    // supply both. Nor is a page that ended off netflix.com.
    let own_site = crate::on_service_site("netflix", &resp.url);
    let readable = resp.no_answer().is_none() && resp.status == 200 && own_site;
    let country = if readable {
        netflix_country(&resp.body)
    } else {
        None
    };
    let own = if readable {
        own_availability(&resp.body, id)
    } else {
        None
    };
    let seen = format!(
        "{} isAvailable={} requestCountry={} ohno={}",
        resp.status,
        own.map_or("-", |a| if a { "true" } else { "false" }),
        country.as_deref().unwrap_or("-"),
        resp.body.contains("Oh no!")
    );
    let verdict = if let Some(why) = resp.no_answer() {
        Title::Unknown(why)
    } else if !own_site {
        Title::Unknown(format!("redirected off netflix.com ({})", resp.status))
    } else if resp.status != 200 {
        Title::Unknown(format!("status {}", resp.status))
    } else {
        match own {
            Some(true) => Title::Watchable,
            Some(false) => Title::NotHere,
            // "Oh no!" alone is also Netflix's generic error page, and other
            // titles' flags are not this one's.
            None => Title::Unknown("no availability field for the title".into()),
        }
    };
    (verdict, country, seen)
}

async fn netflix(p: &Probe, r: &mut CheckResult) {
    // 80057281 Stranger Things (isOriginal:true); 70143836 Breaking Bad and
    // 81280792 LEGO Ninjago (both isOriginal:false, licensed).
    const TITLES: [(&str, &str); 3] = [
        ("80057281", "original"),
        ("70143836", "licensed"),
        ("81280792", "licensed"),
    ];
    // Concurrent; each page's evidence is kept as soon as it arrives, so a
    // deadline that cuts the check short still shows what was read.
    let mut pending: futures_util::stream::FuturesUnordered<_> = TITLES
        .iter()
        .enumerate()
        .map(|(i, (id, _))| async move { (i, title(p, id).await) })
        .collect();
    let mut got: [Option<(Title, Option<String>, String)>; 3] = [None, None, None];
    while let Some((i, (t, country, seen))) = futures_util::StreamExt::next(&mut pending).await {
        if let (Some(slot), Some((id, kind))) = (got.get_mut(i), TITLES.get(i)) {
            r.see(format!("GET netflix.com/title/{id} ({kind})"), seen);
            *slot = Some((t, country, String::new()));
        }
    }
    let [Some(orig), Some(licensed_a), Some(licensed_b)] = got else {
        r.undetermined("netflix title pages missing");
        return;
    };
    // Every page read for the verdict names the country it answered from;
    // one that does not cannot be shown to belong with the others.
    if [&orig, &licensed_a, &licensed_b]
        .iter()
        .any(|(t, c, _)| !matches!(t, Title::Unknown(_)) && c.is_none())
    {
        r.undetermined("a title page without requestCountry");
        return;
    }
    // The three pages are fetched at once; a node that rotates exits can
    // answer them from different countries, and then no one catalogue
    // verdict holds.
    let mut countries: Vec<&str> = [&orig.1, &licensed_a.1, &licensed_b.1]
        .into_iter()
        .filter_map(|c| c.as_deref())
        .collect();
    countries.sort_unstable();
    countries.dedup();
    if countries.len() > 1 {
        r.undetermined(format!(
            "title pages answered from different countries ({})",
            countries.join(", ")
        ));
        return;
    }
    r.region(countries.first().map(|c| (*c).to_owned()));
    let licensed = [&licensed_a.0, &licensed_b.0];
    if licensed.iter().any(|t| **t == Title::Watchable) {
        r.set(Verdict::Available, Basis::ServiceResponse);
    } else if licensed.iter().all(|t| **t == Title::NotHere) {
        match &orig.0 {
            Title::Watchable => {
                r.set(Verdict::Partial, Basis::ServiceResponse)
                    .reason("originals_only");
            }
            Title::NotHere => {
                r.set(Verdict::Restricted, Basis::ServiceResponse)
                    .reason("originals not available either");
            }
            Title::Unknown(e) => {
                r.undetermined(format!("originals page: {e}"));
            }
        }
    } else {
        let why = licensed
            .iter()
            .chain(std::iter::once(&&orig.0))
            .find_map(|t| {
                if let Title::Unknown(e) = t {
                    Some(e.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "mixed".into());
        r.undetermined(why);
    }
}

// ---------------------------------------------------------------- Disney+

/// The public Android client key, as the app sends it.
///
/// `registerDevice` is the anonymous first step the Disney+ app takes on a
/// new device: it creates a short-lived anonymous device session (no account,
/// nothing tied to the user) and its answer carries the location verdict.
pub(crate) const DISNEY_AUTH: &str =
    "Bearer ZGlzbmV5JmFuZHJvaWQmMS4wLjA.bkeb0m230uUhv8qrAXuNu39tbE_mD5EEhM_NAcohjyA";
pub(crate) const DISNEY_QUERY: &str = r#"{"query":"mutation registerDevice($registerDevice: RegisterDeviceInput!) { registerDevice(registerDevice: $registerDevice) { __typename } }","variables":{"registerDevice":{"applicationRuntime":"android","attributes":{"operatingSystem":"Android","operatingSystemVersion":"13"},"deviceFamily":"android","deviceLanguage":"en","deviceProfile":"phone","devicePlatformId":"android"}},"operationName":"registerDevice"}"#;

/// The session's own `inSupportedLocation`, when it is a boolean. Drift
/// replays read the answer through this too.
pub(crate) fn disney_supported(json: Option<&serde_json::Value>) -> Option<bool> {
    json?
        .pointer("/extensions/sdk/session/inSupportedLocation")?
        .as_bool()
}

async fn disney(p: &Probe, r: &mut CheckResult) {
    let req = p
        .plain
        .post("https://disney.api.edge.bamgrid.com/graph/v1/device/graphql")
        .header("authorization", DISNEY_AUTH)
        .header("content-type", "application/json")
        .body(DISNEY_QUERY);
    let resp = match p.send(req).await {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let json = resp.json();
    let session = json
        .as_ref()
        .and_then(|j| j.pointer("/extensions/sdk/session"));
    let country = session
        .and_then(|s| s.pointer("/location/countryCode"))
        .and_then(|v| v.as_str())
        .map(str::to_ascii_uppercase)
        // An unknown code is dropped; the verdict itself still stands.
        .filter(|c| crate::regions::is_country(c));
    let supported = disney_supported(json.as_ref());
    let error = json
        .as_ref()
        .and_then(|j| j.pointer("/errors/0/message"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    r.see(
        "POST bamgrid graphql registerDevice",
        format!(
            "{} countryCode={} inSupportedLocation={supported:?} error={}",
            resp.status,
            country.as_deref().unwrap_or("-"),
            error.chars().take(80).collect::<String>()
        ),
    );
    if let Some(why) = resp.no_answer() {
        r.undetermined(why);
        return;
    }
    if is_disney_forbidden(&resp.body) {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("forbidden-location");
        return;
    }
    match supported {
        Some(true) if (200..300).contains(&resp.status) => {
            r.set(Verdict::Available, Basis::ServiceResponse)
                .region(country);
        }
        Some(false) if (200..300).contains(&resp.status) => {
            r.set(Verdict::Restricted, Basis::ServiceResponse)
                .reason("inSupportedLocation:false")
                .region(country);
        }
        _ if resp.is_waf_block() => {
            r.undetermined("waf");
        }
        _ => {
            r.undetermined(format!("unrecognised {}", resp.status));
        }
    }
}

static DISNEY_FORBIDDEN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)forbidden[- ]location").ok());

/// Disney+'s location refusal (`forbidden-location`, or the error message
/// "Forbidden location"), in any letter case. Shared with drift.
pub(crate) fn is_disney_forbidden(body: &str) -> bool {
    DISNEY_FORBIDDEN
        .as_ref()
        .is_some_and(|re| re.is_match(body))
}

// ---------------------------------------------------------------- YouTube

static YT_GL: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""INNERTUBE_CONTEXT_GL":"([A-Z]{2})""#).ok());

/// The Premium page's `INNERTUBE_CONTEXT_GL`, read the way the check reads
/// it (a real country code only). Shared with drift.
pub(crate) fn youtube_gl(body: &str) -> Option<String> {
    crate::cap_country(&YT_GL, body)
}

async fn youtube(p: &Probe, r: &mut CheckResult) {
    // SOCS is the "consent choice made" cookie; without it EU requests stop
    // at consent.youtube.com before the page that carries the verdict.
    let req = p
        .follow
        .get("https://www.youtube.com/premium")
        .header("cookie", "SOCS=CAI");
    let resp = match p.send(req).await {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let gl = youtube_gl(&resp.body);
    let not_here = resp
        .body
        .contains("Premium is not available in your country");
    let buy = resp.body.contains("premiumPurchaseButtonRenderer");
    r.see(
        "GET youtube.com/premium",
        format!(
            "{} GL={} notAvailable={not_here} purchaseButton={buy}",
            resp.status,
            gl.as_deref().unwrap_or("-")
        ),
    );
    if resp.url.contains("google.com/sorry") {
        r.undetermined("google_sorry");
    } else if let Some(why) = resp.no_answer() {
        // A rate limit or a server error is not the refusal, even when the
        // page it came with carries the refusal wording.
        r.undetermined(why);
    } else if !crate::on_service_site("youtube_premium", &resp.url) {
        // A redirect that ended off youtube.com is not YouTube's answer.
        r.undetermined(format!("redirected off youtube.com ({})", resp.status));
    } else if resp.status != 200 {
        // The refusal wording, purchase button or GL of a failed page is not
        // an answer.
        r.undetermined(if resp.is_waf_block() {
            "waf".to_owned()
        } else {
            format!("unrecognised {}", resp.status)
        });
    } else if not_here {
        // GL falls back to US on this page; it is not the caller's region.
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("Premium is not available in your country");
    } else if buy {
        r.set(Verdict::Available, Basis::ServiceResponse).region(gl);
    } else if let Some(code) = gl.filter(|g| g != "US") {
        // Some markets (IN, TR, BR, ...) serve the signed-out page with no
        // offer at all. GL is YouTube's own reading of the caller's country,
        // and it is never US-by-fallback here, so the official list decides.
        let listed = crate::regions::check("youtube_premium", &code);
        match listed {
            Some(crate::regions::Listed::Supported) => {
                r.set(Verdict::Available, Basis::OfficialList);
            }
            Some(crate::regions::Listed::NotSupported) => {
                r.set(Verdict::Restricted, Basis::OfficialList)
                    .reason(format!("{code} not in the official list"));
            }
            None => {
                // GL is already a real country here (placeholders such as XX
                // never parse), so no answer means the list itself is absent.
                r.see("list youtube_premium", "no bundled list");
                r.undetermined("no youtube_premium list");
                return;
            }
        }
        r.see(
            "list youtube_premium",
            format!(
                "{code} → {listed:?} ({})",
                crate::regions::source("youtube_premium").unwrap_or("")
            ),
        );
        r.region(Some(code));
    } else {
        r.undetermined(format!("unrecognised {}", resp.status));
    }
}

// ---------------------------------------------------------------- Prime Video

static PV_TERRITORY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""currentTerritory":"([A-Z]{2})""#).ok());

/// Prime Video's `currentTerritory`, read the way the check reads it (a
/// real country code only). Shared with drift.
pub(crate) fn prime_territory(body: &str) -> Option<String> {
    crate::cap_country(&PV_TERRITORY, body)
}

/// Whether the followed Prime Video request ended on its
/// `/servicerestricted` route: a path segment of the final URL that is
/// exactly that route (not `servicerestricted2`), not the words anywhere in it (a query such as `?next=/servicerestricted` is not
/// the route). Shared with drift.
pub(crate) fn is_prime_restricted_route(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|u| {
        u.path_segments()
            .is_some_and(|mut segs| segs.any(|s| s.eq_ignore_ascii_case("servicerestricted")))
    })
}

static PV_RESTRICTED: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"\\?"isServiceRestricted\\?"\s*:\s*true\b"#).ok());

/// Prime Video's own `"isServiceRestricted": true`, whatever the spacing or
/// escaping. Shared with drift.
pub(crate) fn prime_service_restricted(body: &str) -> bool {
    PV_RESTRICTED.as_ref().is_some_and(|re| re.is_match(body))
}

async fn prime(p: &Probe, r: &mut CheckResult) {
    let resp = match p.get_follow("https://www.primevideo.com/").await {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let territory = prime_territory(&resp.body);
    // The restriction route counts only when it served a page: a generic
    // 404 there is not Prime Video's refusal.
    let restricted = prime_service_restricted(&resp.body)
        || ((200..300).contains(&resp.status) && is_prime_restricted_route(&resp.url));
    r.see(
        "GET primevideo.com (follow)",
        format!(
            "{} {} bytes={} currentTerritory={} isServiceRestricted={restricted}",
            resp.status,
            resp.url,
            resp.body.len(),
            territory.as_deref().unwrap_or("-")
        ),
    );
    if let Some(why) = resp.no_answer() {
        r.undetermined(why);
    } else if !crate::on_service_site("prime_video", &resp.url) {
        // A redirect that ended off Prime Video's and Amazon's own sites is
        // not their answer.
        r.undetermined(format!("redirected off primevideo.com ({})", resp.status));
    } else if restricted {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("isServiceRestricted")
            .region(territory);
    } else if resp.status == 200 && territory.is_some() {
        r.set(Verdict::Available, Basis::ServiceResponse)
            .region(territory);
    } else {
        r.undetermined(format!("unrecognised {}", resp.status));
    }
}

// ---------------------------------------------------------------- TikTok

/// The passport answer's `data.store_region`, upper case, read the way the check reads it
/// (a real country code only). Shared with drift.
pub(crate) fn tiktok_region(json: Option<&serde_json::Value>) -> Option<String> {
    json.and_then(|j| {
        j.pointer("/data/store_region")
            .and_then(|v| v.as_str())
            .map(str::to_ascii_uppercase)
            // A placeholder or unknown code is no country at all.
            .filter(|v| crate::regions::is_country(v))
    })
}

/// The market-exit answer: a redirect (3xx) to a regional `/about` page on
/// `tiktok.com` itself. `/about` elsewhere (a sign-in link's query, a
/// portal) is not one. Shared with drift.
pub(crate) fn is_tiktok_market_exit(resp: &crate::http::Resp) -> bool {
    (300..400).contains(&resp.status)
        && resp
            .location()
            .and_then(|l| {
                reqwest::Url::parse("https://www.tiktok.com/")
                    .ok()?
                    .join(l)
                    .ok()
            })
            .is_some_and(|u| {
                crate::on_site(u.as_str(), &["tiktok.com"])
                    && u.path_segments().is_some_and(|parts| {
                        // `/about` or `/<market>/about` (`/hk/about`): the
                        // word deeper in another page (`/help/about`) is not it.
                        let segs: Vec<&str> = parts.filter(|s| !s.is_empty()).collect();
                        match segs.as_slice() {
                            ["about"] => true,
                            [market, "about"] => {
                                market.len() == 2 && market.bytes().all(|b| b.is_ascii_alphabetic())
                            }
                            _ => false,
                        }
                    })
            })
}

async fn tiktok(p: &Probe, r: &mut CheckResult) {
    let resp = match p
        .send(
            p.plain
                .post("https://www.tiktok.com/passport/web/store_region/"),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let region = tiktok_region(resp.json().as_ref());
    r.see(
        "POST tiktok.com/passport/web/store_region/",
        format!(
            "{} store_region={}",
            resp.status,
            region.as_deref().unwrap_or("-")
        ),
    );
    if let Some(why) = resp.no_answer() {
        r.undetermined(why);
        return;
    }
    // TikTok left some markets (Hong Kong): the endpoint then redirects to
    // the regional "about" page instead of answering.
    if is_tiktok_market_exit(&resp) {
        let loc = resp.location().unwrap_or_default().to_owned();
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason(format!("redirect {loc}"));
        return;
    }
    // An error answer can carry the success schema's field: only a
    // successful answer's `store_region` is TikTok's reading.
    if resp.status != 200 {
        r.undetermined(format!("unrecognised {}", resp.status));
        return;
    }
    match region.as_deref() {
        Some("CN") => {
            r.set(Verdict::Restricted, Basis::ServiceResponse)
                .reason("store_region=cn (Douyin)")
                .region(region);
        }
        Some(_) => {
            r.set(Verdict::Available, Basis::ServiceResponse)
                .region(region);
            r.set_note(notes::TIKTOK_STORE);
        }
        _ => {
            r.undetermined(format!("unrecognised {}", resp.status));
        }
    }
}

// ---------------------------------------------------------------- BBC, Abema, Bilibili, Bahamut, Viu

/// The mediaselector answer as JSON, whether it came as plain JSON or as
/// `callback(...)` JSONP (after any leading `/* */` comments). Plain JSON first: a URL in it can hold parentheses
/// of its own; only when that fails is the body read as JSONP.
fn bbc_json(body: &str) -> Option<serde_json::Value> {
    let trimmed = body.trim();
    serde_json::from_str::<serde_json::Value>(trimmed)
        .ok()
        .or_else(|| {
            // The mediaselector puts a `/**/ ` comment before the callback
            // (`/**/ JS_callbacks0({...});`, every answer seen 2026-12-19).
            let mut call = trimmed;
            while let Some(rest) = call.strip_prefix("/*") {
                let end = rest.find("*/")?;
                call = rest.get(end + 2..)?.trim_start();
            }
            let open = call.find('(')?;
            let callback = call.get(..open)?.trim();
            if callback.is_empty()
                || !callback
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.'))
            {
                return None;
            }
            let rest = call.get(open + 1..)?.trim_end().trim_end_matches(';');
            let inner = rest.trim_end().strip_suffix(')')?;
            serde_json::from_str(inner.trim()).ok()
        })
}

/// The mediaselector's `result` (`geolocation` outside the UK), read from
/// the decoded answer however it is spaced. Shared with drift.
pub(crate) fn bbc_result(body: &str) -> Option<String> {
    bbc_json(body)?.get("result")?.as_str().map(str::to_owned)
}

/// Whether the mediaselector's answer lists at least one playable media
/// item: one with a `connection` that has a nonblank `href`, or a nonblank
/// `href` of its own. An empty `media` array, one of nulls, an item naming
/// only its `kind`, or one whose `connection` is empty, null or malformed
/// selected nothing playable.
pub(crate) fn bbc_has_media(body: &str) -> bool {
    bbc_json(body)
        .and_then(|v| v.get("media").and_then(|m| m.as_array()).cloned())
        .is_some_and(|items| {
            items.iter().any(|m| {
                // A playback URL, or a connection to fetch it from. An item
                // with only a `kind` has neither.
                let href = |v: &serde_json::Value| {
                    v.get("href")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|h| !h.trim().is_empty())
                };
                m.get("connection")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|c| c.iter().any(href))
                    || href(m)
            })
        })
}

async fn bbc(p: &Probe, r: &mut CheckResult) {
    let url = "https://open.live.bbc.co.uk/mediaselector/6/select/version/2.0/mediaset/pc/vpid/bbc_one_london/format/json/jsfunc/JS_callbacks0";
    let resp = match p.get(url).await {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let result = bbc_result(&resp.body);
    r.see(
        "GET mediaselector bbc_one_london",
        format!(
            "{} result={}",
            resp.status,
            result.as_deref().unwrap_or("-")
        ),
    );
    if let Some(why) = resp.no_answer() {
        r.undetermined(why);
    } else if resp.status == 200 && result.as_deref() == Some("geolocation") {
        // The refusal is a 200 answer; the same words on an error status
        // are not read as it.
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("geolocation");
    } else if let Some(res) = result {
        // Other mediaselector results (selectionunavailable, …) are not the
        // region refusal.
        r.undetermined(format!("result={res}"));
    } else if resp.status == 200 && bbc_has_media(&resp.body) {
        r.set(Verdict::Available, Basis::ServiceResponse)
            .region(Some("GB".into()));
    } else {
        r.undetermined(format!("unrecognised {}", resp.status));
    }
}

/// Abema's `isoCountryCode`, read the way the check reads it (a real
/// country code only; `null` or a placeholder is no reading). Shared with
/// the drift fingerprint.
pub(crate) fn abema_country(json: Option<&serde_json::Value>) -> Option<String> {
    json.and_then(|j| j.get("isoCountryCode"))
        .and_then(|v| v.as_str())
        .map(str::to_ascii_uppercase)
        .filter(|c| crate::regions::is_country(c))
}

async fn abema(p: &Probe, r: &mut CheckResult) {
    let resp = match p
        .get("https://api.abema.io/v1/ip/check?device=android")
        .await
    {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see("GET api.abema.io/v1/ip/check", resp.short());
    let json = resp.json();
    let country = abema_country(json.as_ref());
    let message = abema_message(json.as_ref());
    if let Some(why) = resp.no_answer() {
        r.undetermined(why);
        return;
    }
    match (resp.status, country.as_deref()) {
        (200, Some("JP")) => {
            r.set(Verdict::Available, Basis::ServiceResponse)
                .region(country);
        }
        (200, Some(_)) => {
            r.set(Verdict::Partial, Basis::ServiceResponse)
                .reason("overseas: overseas catalogue only")
                .region(country);
        }
        (403, _) if is_abema_refusal(&message) => {
            r.set(Verdict::Restricted, Basis::ServiceResponse)
                .reason(message);
        }
        (s, _) => {
            r.undetermined(format!("unrecognised {s}"));
        }
    }
}

/// The top-level `message` of an Abema answer. Shared with drift.
pub(crate) fn abema_message(json: Option<&serde_json::Value>) -> String {
    json.and_then(|j| j.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned()
}

/// Abema's own refusal messages: `anonymous_ip` (seen), or wording that
/// denies service where the caller is ("not available in your region",
/// "outside the country"). A message that only names a country or region
/// next to a rejection of some input ("country is required", "country code
/// not supported for this device") is an input error, not a refusal.
/// Shared with drift.
pub(crate) fn is_abema_refusal(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    if m.contains("anonymous_ip") {
        return true;
    }
    let denial = [
        "not available",
        "unavailable",
        "not supported",
        "not allowed",
        "restricted",
        "denied",
    ];
    let place = [
        "in your region",
        "in your country",
        "in this region",
        "in this country",
        "in your area",
        "from your region",
        "from your country",
        "from this region",
        "from this country",
    ];
    (denial.iter().any(|w| m.contains(w)) && place.iter().any(|w| m.contains(w)))
        || m.contains("outside the region")
        || m.contains("outside the country")
        || m.contains("outside japan")
        || m.contains("region restricted")
        || m.contains("region_restricted")
}

async fn bilibili(p: &Probe, r: &mut CheckResult, avid: &str, cid: &str, ep: &str) {
    let url = format!(
        "https://api.bilibili.com/pgc/player/web/playurl?avid={avid}&cid={cid}&qn=0&type=&otype=json&ep_id={ep}&fourk=1&fnver=0&fnval=16&module=bangumi"
    );
    let resp = match p.get(&url).await {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let code = bilibili_code(resp.json().as_ref());
    r.see(
        format!("GET bilibili playurl ep_id={ep}"),
        format!("{} code={code:?}", resp.status),
    );
    if let Some(why) = resp.no_answer() {
        r.undetermined(why);
        return;
    }
    match code {
        Some(0) if resp.status == 200 => {
            r.set(Verdict::Available, Basis::ServiceResponse);
        }
        // The refusal comes as a 200 answer, as the drift fingerprint
        // records it.
        Some(-10403) if resp.status == 200 => {
            r.set(Verdict::Restricted, Basis::ServiceResponse)
                .reason("-10403 抱歉您所在地区不可观看");
        }
        _ => {
            r.undetermined(format!("unrecognised {}", resp.status));
        }
    }
}

/// The top-level numeric `code` of a Bilibili API answer (a nested
/// `data.code` is not the answer's code). Shared with drift.
pub(crate) fn bilibili_code(json: Option<&serde_json::Value>) -> Option<i64> {
    json?.get("code")?.as_i64()
}

/// The top-level string `deviceid` of a getdeviceid answer (non-empty).
/// Shared with drift.
pub(crate) fn bahamut_device_id(json: Option<&serde_json::Value>) -> Option<String> {
    json?
        .get("deviceid")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn bahamut(p: &Probe, r: &mut CheckResult) {
    let dev = match p.get("https://ani.gamer.com.tw/ajax/getdeviceid.php").await {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    // A cut, rate-limited or challenged answer is not relayed: its device
    // id may come from a partial body.
    let device = if dev.status == 200 && dev.no_answer().is_none() {
        bahamut_device_id(dev.json().as_ref())
    } else {
        None
    };
    r.see(
        "GET ani.gamer.com.tw/ajax/getdeviceid.php",
        format!("{} deviceid={}", dev.status, device.is_some()),
    );
    let Some(id) = device else {
        // A 403 page here ("系統異常回報") carries no region wording.
        r.undetermined(if let Some(why) = dev.failure() {
            format!("deviceid {why}")
        } else if dev.is_waf_block() {
            "cf_challenge".to_owned()
        } else if let Some(why) = dev.no_answer() {
            format!("deviceid {why}")
        } else {
            format!("deviceid {}", dev.status)
        });
        return;
    };
    // token.php checks the device id against the cookie getdeviceid set.
    // That cookie is the service's own, handed to this anonymous request a
    // moment ago; it is sent back once and never stored (no browser or
    // account cookie is ever read).
    let cookies: Vec<String> = dev
        .headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next().map(str::to_owned))
        .collect();
    // The id goes in as one encoded query value, so a `+` or `&` in it
    // reaches the service unchanged.
    let url = match reqwest::Url::parse_with_params(
        "https://ani.gamer.com.tw/ajax/token.php",
        &[("adID", "89422"), ("sn", "37783"), ("device", id.as_str())],
    ) {
        Ok(u) => u,
        Err(e) => {
            r.undetermined(format!("token url {e}"));
            return;
        }
    };
    let req = p.plain.get(url).header("cookie", cookies.join("; "));
    let tok = match p.send(req).await {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    // The reply is a session for this device: only its status and the
    // verdict read from it go into the evidence, never the reply itself.
    if let Some(why) = tok.no_answer() {
        r.see(
            "GET ani.gamer.com.tw/ajax/token.php",
            format!("{} {why}", tok.status),
        );
        r.undetermined(why);
        return;
    }
    let read = bahamut_token(tok.status, tok.json().as_ref());
    r.see(
        "GET ani.gamer.com.tw/ajax/token.php",
        format!(
            "{} {}",
            tok.status,
            match &read {
                BahamutToken::Available => "token granted".to_owned(),
                BahamutToken::Refused(msg) => format!("refused: {msg}"),
                BahamutToken::Unread(why) => format!("unread: {why}"),
            }
        ),
    );
    match read {
        BahamutToken::Available => {
            r.set(Verdict::Available, Basis::ServiceResponse)
                .region(Some("TW".into()));
        }
        BahamutToken::Refused(msg) => {
            r.set(Verdict::Restricted, Basis::ServiceResponse)
                .reason(msg);
        }
        BahamutToken::Unread(why) => {
            r.undetermined(why);
        }
    }
}

/// How the token answer reads.
#[derive(Debug, PartialEq, Eq)]
enum BahamutToken {
    Available,
    Refused(String),
    Unread(String),
}

/// The region denial's wording: a region named together with a refusal to
/// serve it (`僅提供台灣地區觀賞`). A verification or settings message that
/// merely mentions a region is not one.
fn is_bahamut_region_denial(msg: &str) -> bool {
    const REGION: &[&str] = &["地區", "地区"];
    const DENIAL: &[&str] = &[
        "僅提供",
        "仅提供",
        "版權限制",
        "版权限制",
        "不提供",
        "無法觀看",
        "无法观看",
        "無法觀賞",
        "无法观赏",
        "不可觀看",
        "不可观看",
    ];
    const VERIFY: &[&str] = &["驗證", "验证", "確認", "确认", "設定", "设置"];
    let has = |list: &[&str]| list.iter().any(|w| msg.contains(w));
    has(REGION) && has(DENIAL) && !has(VERIFY)
}

/// Read `token.php`'s answer. An error is read before any success field: an
/// answer can carry both (`"animeSn":null` beside the device-verification
/// error). Only a real `animeSn` (a positive number or a non-empty string)
/// is the token granted.
fn bahamut_token(status: u16, json: Option<&serde_json::Value>) -> BahamutToken {
    let error = json.and_then(|j| j.get("error")).filter(|e| {
        // An absent, null, false, blank or empty error is no error.
        !e.is_null()
            && e.as_bool() != Some(false)
            && e.as_object().is_none_or(|o| !o.is_empty())
            && e.as_array().is_none_or(|a| !a.is_empty())
            && e.as_str().is_none_or(|s| !s.trim().is_empty())
    });
    if let Some(e) = error {
        // An error object blocks the success path whether or not it carries
        // message text (`{"animeSn":1,"error":{"code":1007}}`).
        let msg = e
            .get("message")
            .and_then(|v| v.as_str())
            // A blank message says nothing: the code is reported instead.
            .filter(|m| !m.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| e.as_str().map(str::to_owned))
            // An error with no text: only its numeric code is reported, never
            // the object itself (the reply stays out of the evidence).
            .unwrap_or_else(|| {
                e.get("code")
                    .and_then(serde_json::Value::as_i64)
                    .map_or_else(
                        || "error without message".to_owned(),
                        |c| format!("error code {c}"),
                    )
            });
        // Only the region denial is a region verdict; device or session
        // errors (1007 裝置驗證異常, even one asking to check a region
        // setting) say nothing about where the caller is.
        return if is_bahamut_region_denial(&msg) {
            BahamutToken::Refused(msg)
        } else {
            BahamutToken::Unread(msg)
        };
    }
    let anime_sn = json.and_then(|j| j.get("animeSn")).is_some_and(|v| {
        v.as_u64().is_some_and(|n| n > 0) || v.as_str().is_some_and(|s| !s.trim().is_empty())
    });
    if status == 200 && anime_sn {
        BahamutToken::Available
    } else {
        BahamutToken::Unread(format!("unrecognised {status}"))
    }
}

async fn viu(p: &Probe, r: &mut CheckResult) {
    let resp = match p.get_follow("https://www.viu.com/").await {
        Ok(r) => r,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see(
        "GET viu.com (follow)",
        format!("{} {}", resp.status, resp.url),
    );
    let seg = viu_market(&resp.url).unwrap_or_default();
    if let Some(why) = resp.no_answer() {
        r.undetermined(why);
    } else if seg == "no-service" && (200..300).contains(&resp.status) {
        // The no-service page counts only when it was served: a generic
        // 404 on that route is not Viu's refusal.
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("no-service");
    } else if seg.len() == 2
        && crate::regions::is_country(&seg.to_ascii_uppercase())
        && (200..300).contains(&resp.status)
    {
        // Only a real country is a market: another two-letter segment is
        // not Viu naming where the caller is.
        r.set(Verdict::Available, Basis::ServiceResponse)
            .region(Some(seg.to_ascii_uppercase()));
    } else {
        r.undetermined(format!("unrecognised {}", resp.status));
    }
}

/// The market segment of a Viu landing URL (`/ott/<market>/`), only on
/// Viu's own host.
pub(crate) fn viu_market(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    let host = u.host_str()?;
    if u.scheme() != "https" || (host != "viu.com" && !host.ends_with(".viu.com")) {
        return None;
    }
    let mut segs = u.path_segments()?;
    if segs.next()? != "ott" {
        return None;
    }
    segs.next().filter(|m| !m.is_empty()).map(str::to_owned)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn viu_market_only_on_viu() {
        assert_eq!(
            viu_market("https://www.viu.com/ott/hk/").as_deref(),
            Some("hk")
        );
        assert_eq!(
            viu_market("https://www.viu.com/ott/no-service/").as_deref(),
            Some("no-service")
        );
        assert!(viu_market("https://example.com/ott/hk/").is_none());
        assert!(viu_market("https://www.viu.com.evil.test/ott/hk/").is_none());
        assert!(viu_market("https://www.viu.com/").is_none());
        // The query is not part of the market.
        assert_eq!(
            viu_market("https://www.viu.com/ott/hk?source=home").as_deref(),
            Some("hk")
        );
        assert_eq!(
            viu_market("https://www.viu.com/ott/no-service?source=home").as_deref(),
            Some("no-service")
        );
        assert!(viu_market("http://www.viu.com/ott/hk/").is_none());
    }

    #[test]
    fn abema_refusals() {
        assert!(is_abema_refusal("anonymous_ip"));
        assert!(!is_abema_refusal("invalid device"));
        assert!(!is_abema_refusal("country is required for this device"));
        assert!(is_abema_refusal(
            "This service is not available in your country"
        ));
    }

    #[test]
    fn bbc_media_must_be_listed() {
        // An item naming only its kind has no playback reference.
        assert!(!bbc_has_media(
            r#"JS_callbacks0({"media":[{"kind":"video"}]});"#
        ));
        assert!(!bbc_has_media(r#"JS_callbacks0({"media":[]});"#));
        assert!(!bbc_has_media(r#"{"other":"media"}"#));
        assert!(!bbc_has_media(r#"{"media":[{"kind":"audio"}]}"#));
        assert!(!bbc_has_media(
            r#"{"media":[{"kind":"video","connection":null}]}"#
        ));
        assert!(bbc_has_media(
            r#"JS_callbacks0({"media":[{"kind":"video","connection":[{"href":"https://m.example/a.mpd"}]}]});"#
        ));
        assert!(!bbc_has_media(r#"{"media":[null]}"#));
        assert!(!bbc_has_media(r#"{"media":[{}]}"#));
        // An item whose connection list is empty offers nothing to play.
        assert!(!bbc_has_media(r#"{"media":[{"connection":[]}]}"#));
        assert!(!bbc_has_media(
            r#"{"media":[{"kind":"video","connection":[]}]}"#
        ));
        assert!(bbc_has_media(
            r#"{"media":[{"connection":[{"href":"x"}]}]}"#
        ));
        // A connection or an item without a playback reference has none.
        assert!(!bbc_has_media(r#"{"media":[{"connection":[{}]}]}"#));
        assert!(!bbc_has_media(
            r#"{"media":[{"connection":[{"href":" "}]}]}"#
        ));
        assert!(!bbc_has_media(r#"{"media":[{"href":""}]}"#));
    }

    #[test]
    fn netflix_reads_the_requested_title() {
        // The title's own metaData, a nested object before its flag, and
        // other titles embedded on the page with their own flags.
        let page = r#"{"videos":[{"metaData":{"isAvailable":true,"videoId":9}}],"metaData":{"isIndexable":true,"maturityDetails":{"value":110},"isAvailable":false,"videoId":70143836},"x":{"isAvailable":true}}"#;
        assert_eq!(own_availability(page, "70143836"), Some(false));
        assert_eq!(own_availability(page, "9"), Some(true));
        let escaped = r#"\"metaData\":{\"isAvailable\":true,\"videoId\":80057281}"#;
        assert_eq!(own_availability(escaped, "80057281"), Some(true));
        // No flag in the title's own object: unknown, whatever else says.
        let missing = r#""metaData":{"isIndexable":false,"videoId":99999999},"isAvailable":true"#;
        assert_eq!(own_availability(missing, "99999999"), None);
        // An id that only shares a prefix is another title.
        assert_eq!(own_availability(page, "7014383"), None);
        assert_eq!(own_availability(r#""isAvailable":true"#, "1"), None);
    }

    #[test]
    fn netflix_metadata_reads_javascript_escapes() {
        // As Netflix serves it (2026-12-19, a German exit): the page data
        // is a JavaScript literal with `\xHH` escapes.
        let de = r#"}},"metaData":{"isIndexable":true,"isAvailable":false,"isOriginal":false,"nextPage":"https:\x2F\x2Fwww.netflix.com\x2Fde-en\x2Ftitle\x2F81280792","maturityDetails":{"value":41},"seasonCount":true,"topLevelVideoId":81280792,"type":"Show","videoId":81280792},"persons":{"actors":[{"name":"Michael\x20Adamthwaite"}]}"#;
        assert_eq!(own_availability(de, "81280792"), Some(false));
        let us = r#""metaData":{"isIndexable":true,"isAvailable":true,"isOriginal":false,"nextPage":"https:\x2F\x2Fwww.netflix.com\x2Ftitle\x2F70143836","maturityDetails":{"value":110},"videoId":70143836}"#;
        assert_eq!(own_availability(us, "70143836"), Some(true));
        // Not a hex escape: not read.
        let bad = r#""metaData":{"nextPage":"\xZZ","isAvailable":true,"videoId":1}"#;
        assert_eq!(own_availability(bad, "1"), None);
    }

    #[test]
    fn netflix_metadata_is_read_as_json() {
        // Braces and brackets inside a string are text.
        let page = r#"{"metaData":{"videoId":80057281,"synopsis":"x}] {","isAvailable":true}}"#;
        assert_eq!(own_availability(page, "80057281"), Some(true));
        let escaped = r#"\"metaData\":{\"videoId\":80057281,\"synopsis\":\"a \\\"b}\\\"\",\"isAvailable\":false}"#;
        assert_eq!(own_availability(escaped, "80057281"), Some(false));
        // A first object for the title without the flag does not hide a
        // later one that has it.
        let two = r#""metaData":{"videoId":7},"metaData":{"videoId":7,"isAvailable":false}"#;
        assert_eq!(own_availability(two, "7"), Some(false));
        // Overlapping objects that never close: the page-wide budget stops
        // the scan instead of rereading the rest of the page per match.
        // The work is measured, not timed: the shared budget runs out, so
        // the scan stopped at a bound linear in the page.
        let open = r#""metaData":{"x":"#.repeat(20_000);
        assert_eq!(own_availability(&open, "1"), None);
        let mut budget = scan_budget(&open);
        assert_eq!(own_availability_within(&open, "1", &mut budget), None);
        assert_eq!(budget, 0);
        // Many unrelated keys: read in one pass.
        let many = r#""metaData":{"videoId":1},"#.repeat(20_000);
        assert_eq!(own_availability(&many, "2"), None);
    }

    #[test]
    fn tiktok_market_exit_is_a_redirect_to_tiktoks_about_page() {
        let exit = crate::http::Resp::fake(
            302,
            &[("location", "https://www.tiktok.com/about?lang=en")],
            "",
        );
        assert!(is_tiktok_market_exit(&exit));
        let relative = crate::http::Resp::fake(301, &[("location", "/hk/about")], "");
        assert!(is_tiktok_market_exit(&relative));
        for (status, loc) in [
            (302, "https://www.tiktok.com/login?redirect=/about"),
            (302, "https://portal.example/about"),
            (302, "https://www.tiktok.com/aboutus"),
            (302, "https://www.tiktok.com/help/about"),
            (302, "https://www.tiktok.com/legal/page/about"),
            (200, "https://www.tiktok.com/about"),
        ] {
            let r = crate::http::Resp::fake(status, &[("location", loc)], "");
            assert!(!is_tiktok_market_exit(&r), "{status} {loc}");
        }
        let cn = serde_json::json!({"data":{"store_region":"cn"}});
        assert_eq!(tiktok_region(Some(&cn)).as_deref(), Some("CN"));
        let xx = serde_json::json!({"data":{"store_region":"xx"}});
        assert_eq!(tiktok_region(Some(&xx)), None);
    }

    #[test]
    fn bbc_result_is_read_from_json_or_jsonp() {
        assert_eq!(
            bbc_result(r#"JS_callbacks0({"result":"geolocation"});"#).as_deref(),
            Some("geolocation")
        );
        assert_eq!(
            bbc_result(r#"JS_callbacks0({"result": "geolocation"});"#).as_deref(),
            Some("geolocation")
        );
        assert_eq!(
            bbc_result(r#"{ "result" : "geolocation" }"#).as_deref(),
            Some("geolocation")
        );
        assert_eq!(bbc_result(r#"{"media":[]}"#), None);
        assert_eq!(bbc_result("not json"), None);
        // As the mediaselector sends it (2026-12-19): a comment first.
        assert_eq!(
            bbc_result(r#"/**/ JS_callbacks0({"disclaimer":"x","result":"geolocation"});"#)
                .as_deref(),
            Some("geolocation")
        );
        assert!(bbc_has_media(
            r#"/**/ JS_callbacks0({"media":[{"kind":"video","connection":[{"href":"https://m.example/a.mpd"}]}]});"#
        ));
        assert_eq!(
            bbc_result(r#"/* open JS_callbacks0({"result":"geolocation"});"#),
            None
        );
    }

    #[test]
    fn prime_refusal_is_the_route_not_the_words() {
        assert!(is_prime_restricted_route(
            "https://www.primevideo.com/servicerestricted"
        ));
        assert!(is_prime_restricted_route(
            "https://www.primevideo.com/region/eu/ServiceRestricted?ref=x"
        ));
        assert!(!is_prime_restricted_route(
            "https://www.primevideo.com/help?next=/servicerestricted"
        ));
        assert!(!is_prime_restricted_route("https://www.primevideo.com/"));
        assert!(!is_prime_restricted_route(
            "https://www.primevideo.com/servicerestricted2"
        ));
        assert!(!is_prime_restricted_route(
            "https://www.primevideo.com/servicerestrictedly/x"
        ));
    }

    #[test]
    fn prime_restriction_flag_ignores_spacing() {
        assert!(prime_service_restricted(r#""isServiceRestricted":true"#));
        assert!(prime_service_restricted(r#""isServiceRestricted": true"#));
        assert!(prime_service_restricted(r#"\"isServiceRestricted\" :true"#));
        assert!(!prime_service_restricted(r#""isServiceRestricted": false"#));
        assert!(!prime_service_restricted(
            r#""isServiceRestricted":trueish"#
        ));
    }

    #[test]
    fn bilibili_code_is_the_top_level_one() {
        let top = serde_json::json!({"code": -10403});
        let nested = serde_json::json!({"code": -400, "data": {"code": -10403}});
        assert_eq!(bilibili_code(Some(&top)), Some(-10403));
        assert_eq!(bilibili_code(Some(&nested)), Some(-400));
        assert_eq!(bilibili_code(None), None);
    }

    #[test]
    fn bahamut_error_wins_over_a_null_token() {
        let null_sn = serde_json::json!({"animeSn": null, "error": {"message": "裝置驗證異常"}});
        assert_eq!(
            bahamut_token(200, Some(&null_sn)),
            BahamutToken::Unread("裝置驗證異常".to_owned())
        );
        let region = serde_json::json!({"animeSn": 37783, "error": {"message": "很抱歉！本節目因版權限制，僅提供台灣地區觀賞"}});
        assert!(matches!(
            bahamut_token(200, Some(&region)),
            BahamutToken::Refused(_)
        ));
        let null_only = serde_json::json!({"animeSn": null});
        assert!(matches!(
            bahamut_token(200, Some(&null_only)),
            BahamutToken::Unread(_)
        ));
        let granted = serde_json::json!({"animeSn": 37783, "deviceid": "x"});
        assert_eq!(bahamut_token(200, Some(&granted)), BahamutToken::Available);
        // An error without message text still blocks the token.
        // Only its code is reported, never the object.
        let coded = serde_json::json!({"animeSn": 37783, "error": {"code": 1007, "sid": "s"}});
        assert_eq!(
            bahamut_token(200, Some(&coded)),
            BahamutToken::Unread("error code 1007".into())
        );
        // A blank message falls back to the code too.
        let blank = serde_json::json!({"error": {"message": " ", "code": 1007}});
        assert_eq!(
            bahamut_token(200, Some(&blank)),
            BahamutToken::Unread("error code 1007".into())
        );
        let bare = serde_json::json!({"error": {"sid": "s"}});
        assert_eq!(
            bahamut_token(200, Some(&bare)),
            BahamutToken::Unread("error without message".into())
        );
        // An error with its text reports the text (as the Taiwan exits'
        // replies do).
        let real = serde_json::json!({"error": {"message": "裝置驗證異常！"}});
        assert_eq!(
            bahamut_token(200, Some(&real)),
            BahamutToken::Unread("裝置驗證異常！".into())
        );
        let empty = serde_json::json!({"animeSn": 37783, "error": {}});
        assert_eq!(bahamut_token(200, Some(&empty)), BahamutToken::Available);
        let no_list = serde_json::json!({"animeSn": 37783, "error": []});
        assert_eq!(bahamut_token(200, Some(&no_list)), BahamutToken::Available);
        // A verification error that mentions a region setting is not a denial.
        let setting = serde_json::json!({"error": {"message": "裝置驗證異常，請確認地區設定"}});
        assert!(matches!(
            bahamut_token(200, Some(&setting)),
            BahamutToken::Unread(_)
        ));
        let blank = serde_json::json!({"animeSn": 37783, "error": ""});
        assert_eq!(bahamut_token(200, Some(&blank)), BahamutToken::Available);
        assert!(matches!(
            bahamut_token(403, Some(&granted)),
            BahamutToken::Unread(_)
        ));
    }

    #[test]
    fn bbc_plain_json_is_read_whole() {
        // A URL with parentheses inside plain JSON is not a JSONP wrapper.
        assert!(bbc_has_media(
            r#"{"media":[{"connection":[{"href":"https://media.example/video(1).mpd"}]}]}"#
        ));
        assert!(bbc_has_media(
            "JS_callbacks0({\"media\":[{\"href\":\"https://m.example/a(1).mpd\"}]})"
        ));
        assert!(!bbc_has_media("not json (at all)"));
    }

    #[test]
    fn netflix_country() {
        let b = r#""requestCountry":{"supportedLocales":["en"],"id":"TW","countryName":"Taiwan"}"#;
        assert_eq!(crate::cap_country(&NF_COUNTRY, b).unwrap(), "TW");
    }

    #[test]
    fn disney_refusal_any_case() {
        assert!(is_disney_forbidden(
            r#"{"errors":[{"message":"Forbidden location"}]}"#
        ));
        assert!(is_disney_forbidden(r#"{"code":"forbidden-location"}"#));
        assert!(is_disney_forbidden("FORBIDDEN LOCATION"));
        assert!(!is_disney_forbidden(
            r#"{"errors":[{"message":"forbidden"}]}"#
        ));
    }

    #[test]
    fn bahamut_device_id_is_a_top_level_string() {
        let v = |s: &str| serde_json::from_str::<serde_json::Value>(s).ok();
        assert_eq!(
            bahamut_device_id(v(r#"{"deviceid":"abc"}"#).as_ref()).as_deref(),
            Some("abc")
        );
        assert_eq!(bahamut_device_id(v(r#"{"deviceid":null}"#).as_ref()), None);
        assert_eq!(bahamut_device_id(v(r#"{"deviceid":""}"#).as_ref()), None);
        assert_eq!(bahamut_device_id(v(r#"{"deviceid":5}"#).as_ref()), None);
        assert_eq!(
            bahamut_device_id(v(r#"{"data":{"deviceid":"abc"}}"#).as_ref()),
            None
        );
    }

    #[test]
    fn abema_input_errors_are_not_refusals() {
        assert!(is_abema_refusal("anonymous_ip"));
        assert!(is_abema_refusal(
            "This content is not available in your region"
        ));
        assert!(is_abema_refusal("Access from outside Japan is restricted"));
        assert!(!is_abema_refusal(
            "country code not supported for this device"
        ));
        assert!(!is_abema_refusal("country is required"));
        assert!(!is_abema_refusal("region parameter is not allowed"));
    }

    #[test]
    fn abema_message_is_top_level() {
        let v = |s: &str| serde_json::from_str::<serde_json::Value>(s).ok();
        assert_eq!(
            abema_message(v(r#"{"message":"anonymous_ip"}"#).as_ref()),
            "anonymous_ip"
        );
        assert_eq!(
            abema_message(v(r#"{"detail":{"message":"anonymous_ip"}}"#).as_ref()),
            ""
        );
    }
}
