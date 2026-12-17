//! AI services. Each check's rule (the signal it reads, how far it was
//! confirmed and the answer shapes drift replays) is in `rules.rs`.

use std::sync::LazyLock;

use regex::Regex;

use crate::http::Resp;
use crate::regions::{self, Listed};
use crate::rules::{notes, Note};
use crate::{Basis, Category, CheckResult, Probe, Spec, Surface, Verdict};

macro_rules! spec {
    ($id:literal, $name:literal, $surface:ident) => {
        Spec {
            id: $id,
            name: $name,
            category: Category::Ai,
            surface: Surface::$surface,
        }
    };
}

#[must_use]
pub fn specs() -> Vec<Spec> {
    vec![
        spec!("chatgpt", "ChatGPT", Web),
        spec!("chatgpt_ios", "ChatGPT iOS", App),
        spec!("openai_api", "OpenAI API", Api),
        spec!("codex", "Codex CLI", Cli),
        spec!("claude", "Claude", Web),
        spec!("anthropic_api", "Claude API", Api),
        spec!("claude_code", "Claude Code", Cli),
        spec!("gemini", "Gemini", Web),
        spec!("gemini_api", "Gemini API / AI Studio", Api),
        spec!("antigravity", "Google Antigravity", Ide),
        spec!("copilot", "Microsoft Copilot", Web),
        spec!("github_copilot", "GitHub Copilot", Ide),
        spec!("grok", "Grok", Web),
        spec!("windsurf", "Windsurf", Ide),
        spec!("cursor", "Cursor", Ide),
    ]
}

/// Run the check `spec` into `r` (a result made for it), so the evidence
/// gathered so far survives if the caller's deadline cuts the check short.
pub async fn run(p: &Probe, spec: &Spec, r: &mut CheckResult) {
    match spec.id {
        "chatgpt" => chatgpt(p, r).await,
        "chatgpt_ios" => chatgpt_ios(p, r).await,
        "openai_api" | "codex" => openai_api(p, r).await,
        "claude" => claude(p, r).await,
        "anthropic_api" => anthropic_api(p, r).await,
        "claude_code" => claude_code(p, r).await,
        "gemini" => gemini(p, r).await,
        "gemini_api" => gemini_api(p, r).await,
        "antigravity" => antigravity(p, r).await,
        "copilot" => copilot(p, r).await,
        "github_copilot" => github_copilot(p, r).await,
        "grok" => grok(p, r).await,
        "windsurf" => windsurf(p, r).await,
        "cursor" => cursor(p, r).await,
        _ => {
            r.undetermined("unknown check");
        }
    }
    if spec.id == "codex" {
        // With an API key Codex calls the OpenAI API, which this reads; signed
        // in with ChatGPT it goes through chatgpt.com, which the ChatGPT row
        // reads. Only the API route is checked here, so the verdict is
        // inferred and the note points at the other route.
        if r.basis == Basis::ServiceResponse {
            r.basis = Basis::Inferred;
        }
        // The API's own warning (outside the list; accounts can be
        // suspended) says more than the generic note, so it stays.
        if r.note_key != Some(notes::API_OUTSIDE_LIST_BAN.key) {
            r.set_note(notes::CODEX_INHERITS_API);
        }
    }
}

/// Verdict from a published list for a region the service's edge reported.
fn by_list(r: &mut CheckResult, list: &str, region: &str, basis: Basis) {
    let source = regions::source(list).unwrap_or("");
    match regions::check(list, region) {
        Some(Listed::Supported) => {
            r.set(Verdict::Available, basis);
        }
        Some(Listed::NotSupported) => {
            let why = if regions::is_exclusion_list(list) {
                format!("{region} on the exclusion list")
            } else {
                format!("{region} not in the official list")
            };
            r.set(Verdict::Restricted, basis).reason(why);
        }
        None => {
            r.undetermined(format!("no list entry for region {region:?}"));
            return;
        }
    }
    r.region(Some(region.to_owned()));
    r.see(
        format!("list {list}"),
        format!("{region} → {:?} ({source})", regions::check(list, region)),
    );
}

/// A 401 authentication error: proof the request passed every network gate
/// in front of the API.
fn passed_gate(resp: &Resp, auth_marker: &str) -> bool {
    resp.status == 401 && usable(resp) && resp.body.contains(auth_marker)
}

/// Why an answer carries no verdict at all: a WAF or challenge page, a rate
/// limit or a server error. A region list is never consulted for these.
fn no_answer(resp: &Resp) -> Option<String> {
    resp.no_answer()
}

/// A usable answer: not a challenge, WAF page, rate limit or server error.
/// Only such an answer's body is searched for a service's verdict wording.
fn usable(resp: &Resp) -> bool {
    no_answer(resp).is_none()
}

/// Why a block page with no wording of its own was most likely shown, from
/// the official list (or that the region could not be read).
fn refusal_cause(list: &str, edge: Option<&str>, what: &str, kind: &str) -> String {
    match edge.map(|l| regions::check(list, l)) {
        Some(Some(Listed::NotSupported)) => format!("{what} (region not in the official list)"),
        Some(Some(Listed::Supported)) => {
            format!("{what} (region listed; the {kind} was likely refused)")
        }
        _ => format!("{what} (region unknown; the cause is not confirmed)"),
    }
}

/// The node's general exit, for services with no trace of their own (GitHub
/// Copilot, Cursor). A node that routes some domains elsewhere usually sends
/// AI providers (api.openai.com) down the special route and everything else
/// down the general one, so another AI provider's edge would be the wrong
/// stand-in; the verdict stays `Inferred` either way.
const NEUTRAL_TRACE_HOST: &str = "www.cloudflare.com";

async fn trace_into(p: &Probe, r: &mut CheckResult, host: &str) -> Option<String> {
    let t = p.trace(host).await?;
    r.see(
        format!("GET {host}/cdn-cgi/trace"),
        format!("ip={} loc={} warp={}", t.ip, t.loc, t.warp),
    );
    Some(t.loc)
}

// ---------------------------------------------------------------- OpenAI

static STATSIG_COUNTRY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"statsigContext\\?"\s*:\s*\{[^}]*?\\?"country\\?"\s*:\s*\\?"([A-Z]{2})\\?""#).ok()
});

/// The Statsig user object chatgpt.com embeds (seen 2026-12-15): the edge
/// fills `ip`, then `userAgent`, then `country` from the caller's address.
/// `customIDs` sits before it, so `[^}]` cannot reach `country`.
static STATSIG_USER_COUNTRY: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"\\?"ip\\?"\s*:\s*\\?"[0-9A-Fa-f:.]+\\?"\s*,\s*\\?"userAgent\\?"\s*:\s*\\?"[^"\\]*\\?"\s*,\s*\\?"country\\?"\s*:\s*\\?"([A-Z]{2})\\?""#,
    )
    .ok()
});

/// The country a chatgpt.com page embeds, read the way the check reads it
/// (Statsig user or statsigContext, a real country code only). Shared with
/// the drift fingerprint, so a match there means the check can read it.
pub(crate) fn chatgpt_country(body: &str) -> Option<String> {
    crate::cap_country(&STATSIG_USER_COUNTRY, body)
        .or_else(|| crate::cap_country(&STATSIG_COUNTRY, body))
}

/// What one chatgpt.com answer says about the region, when it says anything.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChatgptRefusal {
    /// `unsupported_country` (body or redirect): the region is refused.
    Unsupported,
    /// The service's own block page ("Unable to load site").
    BlockPage,
}

/// The refusal routes seen in captured redirects (`chatgpt.com/unsupported_country`,
/// `auth.openai.com/unsupported`).
const CHATGPT_REFUSAL_PATHS: [&str; 2] = ["/unsupported_country", "/unsupported"];

/// A redirect to the unsupported-country page on `chatgpt.com` or
/// `openai.com` (the word in its path or query). The word anywhere else (a
/// portal's sign-in link, another site) is not a refusal. Shared with the
/// drift fingerprint.
pub(crate) fn is_chatgpt_unsupported_redirect(location: Option<&str>) -> bool {
    location
        .and_then(|l| {
            reqwest::Url::parse("https://chatgpt.com/")
                .ok()?
                .join(l)
                .ok()
        })
        .is_some_and(|u| {
            crate::on_site(u.as_str(), &["chatgpt.com", "openai.com"])
                && (CHATGPT_REFUSAL_PATHS
                    .iter()
                    .any(|p| u.path().trim_end_matches('/') == *p)
                    || u.query_pairs()
                        .any(|(k, v)| k == "unsupported_country" || v == "unsupported_country"))
        })
}

/// The refusal in one chatgpt.com answer. A challenge, WAF page, rate limit
/// or server error is never read as one, whatever its body holds.
fn chatgpt_refusal(resp: &Resp) -> Option<ChatgptRefusal> {
    if !usable(resp) {
        return None;
    }
    // A redirect is read from its validated `Location` alone: the body of a
    // 3xx (a link to another site's page) is not the service's refusal.
    let refused = if (300..400).contains(&resp.status) {
        is_chatgpt_unsupported_redirect(resp.redirect_location())
    } else {
        resp.body.contains("unsupported_country")
    };
    if refused {
        Some(ChatgptRefusal::Unsupported)
    } else if resp.status == 403 && resp.body.contains("Unable to load site") {
        Some(ChatgptRefusal::BlockPage)
    } else {
        None
    }
}

/// The evidence marker of a recognised `ChatGPT` refusal.
const fn refusal_marker(how: Option<&ChatgptRefusal>) -> &'static str {
    match how {
        Some(ChatgptRefusal::Unsupported) => " unsupported_country",
        Some(ChatgptRefusal::BlockPage) => " Unable to load site",
        None => "",
    }
}

fn chatgpt_refused(
    r: &mut CheckResult,
    how: &ChatgptRefusal,
    served: Option<String>,
    edge: Option<String>,
) {
    match how {
        ChatgptRefusal::Unsupported => {
            r.set(Verdict::Restricted, Basis::ServiceResponse)
                .reason("unsupported_country");
            r.region(served.or(edge));
        }
        ChatgptRefusal::BlockPage => {
            // OpenAI's own block page ("If you are using a VPN, try turning
            // it off"). Seen from Hong Kong on 2026-12-15; it does not say
            // whether the region or the address type was refused, so the
            // list tells.
            let why = refusal_cause(
                "openai",
                edge.as_deref(),
                "403 Unable to load site",
                "address type",
            );
            r.set(Verdict::Restricted, Basis::ServiceResponse)
                .reason(why)
                .region(edge);
        }
    }
}

/// A page behind a challenge gave no answer: the verdict stays open, with
/// the edge country shown as where the request left.
fn chatgpt_challenged(r: &mut CheckResult, edge: Option<String>) {
    r.undetermined("cf_challenge").region(edge);
}

async fn chatgpt(p: &Probe, r: &mut CheckResult) {
    let edge = trace_into(p, r, "chatgpt.com").await;
    let resp = match p.get("https://chatgpt.com/").await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let mut served = chatgpt_country(&resp.body);
    let refusal = chatgpt_refusal(&resp);
    // The signal a refusal rests on is shown with it (the redirect's query
    // is not).
    r.see(
        "GET chatgpt.com/",
        format!(
            "{} statsig country={}{}",
            resp.status,
            served.as_deref().unwrap_or("-"),
            refusal_marker(refusal.as_ref())
        ),
    );
    if let Some(how) = refusal {
        chatgpt_refused(r, &how, served, edge);
        return;
    }
    if let Some(why) = resp.failure() {
        r.undetermined(why).region(edge);
        return;
    }
    if resp.is_challenge() {
        chatgpt_challenged(r, edge);
        return;
    }
    if let Some(why) = no_answer(&resp) {
        // A WAF page, a rate limit or a server error says nothing about the
        // region.
        r.undetermined(why).region(edge);
        return;
    }
    if served.is_none() && resp.status == 200 {
        // An Accept that prefers text/html gets the signed-out marketing
        // page, which carries no Statsig user; `*/*` gets the app shell,
        // whose Statsig user holds the country OpenAI's edge assigned
        // (seen 2026-12-15). The app shell is judged on its own answer: it
        // can be the one that refuses, or the one that failed.
        match p
            .send(p.plain.get("https://chatgpt.com/").header("accept", "*/*"))
            .await
        {
            Ok(app) => {
                let refusal = chatgpt_refusal(&app);
                if app.status == 200 && refusal.is_none() {
                    served = chatgpt_country(&app.body);
                }
                r.see(
                    "GET chatgpt.com/ (app shell)",
                    format!(
                        "{} country={}{}",
                        app.status,
                        served.as_deref().unwrap_or("-"),
                        refusal_marker(refusal.as_ref())
                    ),
                );
                if let Some(how) = refusal {
                    chatgpt_refused(r, &how, served, edge);
                    return;
                }
                if let Some(why) = app.failure() {
                    r.undetermined(format!("app shell {why}")).region(edge);
                    return;
                }
                if app.is_challenge() {
                    chatgpt_challenged(r, edge);
                    return;
                }
                if let Some(why) = no_answer(&app) {
                    r.undetermined(format!("app shell {why}")).region(edge);
                    return;
                }
                // Only a clean 200 app shell stands for chatgpt.com here: a
                // redirect (to a portal or anywhere else) or an error page
                // is no reading, and the marketing page's 200 cannot stand
                // in for it.
                if app.status != 200 {
                    r.undetermined(format!("app shell unrecognised {}", app.status));
                    return;
                }
            }
            Err(e) => {
                // The marketing page carries no country: without the app
                // shell's answer there is nothing to compare with the list.
                r.see("GET chatgpt.com/ (app shell)", format!("error {e}"));
                r.undetermined(format!("app shell {e}")).region(edge);
                return;
            }
        }
    }
    // Only a clean 200 page is chatgpt.com answering: a redirect that is not
    // its refusal (a portal, a sign-in elsewhere) never reached the service,
    // so the edge country cannot stand in for its answer.
    match served.or(edge) {
        Some(c) if resp.status == 200 => by_list(r, "openai", &c, Basis::OfficialList),
        _ => {
            r.undetermined(format!("unrecognised {}", resp.status));
        }
    }
}

/// The iOS endpoint's 403 that classes the address as a data centre: the
/// top-level JSON `type` is `dc`. Shared with drift.
pub(crate) fn is_chatgpt_ios_datacenter(resp: &Resp) -> bool {
    resp.status == 403
        && resp
            .json()
            .and_then(|j| j.get("type").and_then(|t| t.as_str()).map(str::to_owned))
            .is_some_and(|kind| kind == "dc")
}

/// An ordinary answer from the iOS endpoint itself: a 2xx, a 404, or a
/// redirect that stays on `OpenAI`'s own sites. A redirect to a portal or an
/// interceptor means the endpoint never answered.
fn chatgpt_ios_ordinary(resp: &Resp) -> bool {
    match resp.status {
        200..=299 | 404 => true,
        300..=399 => resp
            .redirect_location()
            .and_then(|l| {
                reqwest::Url::parse(&resp.url)
                    .ok()
                    .and_then(|base| base.join(l).ok())
                    .or_else(|| reqwest::Url::parse(l).ok())
            })
            .is_some_and(|u| crate::on_site(u.as_str(), &["openai.com", "chatgpt.com"])),
        _ => false,
    }
}

async fn chatgpt_ios(p: &Probe, r: &mut CheckResult) {
    let edge = trace_into(p, r, "chatgpt.com").await;
    let resp = match p.get("https://ios.chat.openai.com/").await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see("GET ios.chat.openai.com/", resp.short());
    if let Some(why) = no_answer(&resp) {
        r.undetermined(why).region(edge);
        return;
    }
    if resp.body.contains("unsupported_country_region_territory") {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("unsupported_country_region_territory")
            .region(edge);
        return;
    }
    if is_chatgpt_ios_datacenter(&resp) {
        // `type:"dc"` is the edge classing the address as a data centre. The
        // legacy "VPN" wording is gone; whether the app refuses on it is
        // unverified, so this is not called a region ban.
        r.set(Verdict::Partial, Basis::ServiceResponse)
            .reason("ip_type:dc");
        r.region(edge.clone());
        r.set_note(notes::IOS_DATACENTER);
        return;
    }
    // Only the endpoint's ordinary answers (seen: 200, redirects, 404) fall
    // back to the list; any other refusal-shaped status stays unread.
    match edge {
        Some(loc) if chatgpt_ios_ordinary(&resp) => {
            by_list(r, "openai", &loc, Basis::OfficialList);
        }
        _ => {
            r.undetermined(format!("unrecognised {}", resp.status));
        }
    }
}

async fn openai_api(p: &Probe, r: &mut CheckResult) {
    let edge = trace_into(p, r, "api.openai.com").await;
    let resp = match p.get("https://api.openai.com/v1/models").await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see("GET api.openai.com/v1/models", resp.short());
    if resp.status == 403
        && usable(&resp)
        && resp.body.contains("unsupported_country_region_territory")
    {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("unsupported_country_region_territory");
        r.region(edge);
        return;
    }
    if passed_gate(&resp, "invalid_request_error") {
        r.set(Verdict::Available, Basis::ServiceResponse)
            .region(edge.clone());
        if let Some(loc) = edge {
            if regions::check("openai", &loc) == Some(Listed::NotSupported) {
                r.set_note(notes::API_OUTSIDE_LIST_BAN);
            }
        }
        return;
    }
    if let Some(why) = resp.failure() {
        r.undetermined(why);
        return;
    }
    if resp.is_waf_block() {
        r.undetermined("cf_challenge");
        return;
    }
    // A timeout, a rate limit, a server error or a cut body keeps its own
    // reason; "unrecognised" is only for answers with none.
    r.undetermined(no_answer(&resp).unwrap_or_else(|| format!("unrecognised {}", resp.status)));
}

// ---------------------------------------------------------------- Anthropic

async fn anthropic_api(p: &Probe, r: &mut CheckResult) {
    let edge = trace_into(p, r, "api.anthropic.com").await;
    let resp = match p.get("https://api.anthropic.com/v1/models").await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see("GET api.anthropic.com/v1/models", resp.short());
    if passed_gate(&resp, "authentication_error") {
        r.set(Verdict::Available, Basis::ServiceResponse)
            .region(edge.clone());
        if let Some(loc) = edge {
            if regions::check("anthropic", &loc) == Some(Listed::NotSupported) {
                r.set_note(notes::API_OUTSIDE_LIST);
            }
        }
        return;
    }
    if let Some(why) = resp.failure() {
        r.undetermined(why);
        return;
    }
    if resp.is_waf_block() {
        // A challenge or CDN block page is not Anthropic's refusal.
        r.undetermined("waf");
        return;
    }
    if is_anthropic_refusal(&resp) {
        // Anthropic's own 403 names no region, so the list says whether it
        // is the region or the network type.
        let why = refusal_cause("anthropic", edge.as_deref(), "forbidden", "network type");
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason(why)
            .region(edge);
        return;
    }
    r.undetermined(no_answer(&resp).unwrap_or_else(|| format!("unrecognised {}", resp.status)));
}

/// Anthropic's refusal: a 403 in its own error shape (`"type":"forbidden"`,
/// "Request not allowed"). Any other 403 is not read as a refusal.
pub(crate) fn is_anthropic_refusal(resp: &Resp) -> bool {
    resp.status == 403
        && usable(resp)
        && resp.json().is_some_and(|j| {
            j.pointer("/error/type").and_then(serde_json::Value::as_str) == Some("forbidden")
        })
}

/// Claude's refusal on a usable answer: the redirect to its unavailable page,
/// or that page served directly.
fn is_claude_refusal(resp: &Resp) -> bool {
    if !usable(resp) {
        return false;
    }
    // A redirect is read by where it goes, never by its body: a 302 to a
    // sign-in page may still carry the wording.
    if (300..400).contains(&resp.status) {
        return is_claude_unavailable_redirect(resp.redirect_location());
    }
    resp.body.contains("App unavailable in region")
}

/// A redirect to the unavailable page on Claude's own site; the wording in
/// a redirect elsewhere (a portal, a query string) is not Claude refusing.
pub(crate) fn is_claude_unavailable_redirect(location: Option<&str>) -> bool {
    is_claude_own_redirect(location)
        && location
            .and_then(|l| reqwest::Url::parse("https://claude.ai/").ok()?.join(l).ok())
            .is_some_and(|u| u.path().trim_end_matches('/') == "/app-unavailable-in-region")
}

/// The install script's redirect to Claude Code's download host itself
/// (HTTPS, exactly downloads.claude.ai): the host named anywhere else in the
/// URL is not the download.
pub(crate) fn is_claude_code_download(location: Option<&str>) -> bool {
    location
        .and_then(|l| reqwest::Url::parse("https://claude.ai/").ok()?.join(l).ok())
        .is_some_and(|u| u.scheme() == "https" && u.host_str() == Some("downloads.claude.ai"))
}

async fn claude(p: &Probe, r: &mut CheckResult) {
    let edge = trace_into(p, r, "claude.ai").await;
    let resp = match p.get("https://claude.ai/").await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let loc = resp.location().unwrap_or("").to_owned();
    r.see(
        "GET claude.ai/",
        format!(
            "{} location={loc} cf-mitigated={}",
            resp.status,
            resp.header("cf-mitigated").unwrap_or("-")
        ),
    );
    if let Some(why) = resp.failure() {
        // A rate limit, server error or cut body is not a challenge to read
        // the list behind, nor the refusal, even when it points at the
        // unavailable page.
        r.undetermined(why).region(edge);
        return;
    }
    if resp.is_challenge() {
        // A challenge (common for data-centre addresses) is no answer about
        // the region: the verdict stays open.
        r.undetermined("cf_challenge").region(edge);
        return;
    }
    if let Some(why) = no_answer(&resp) {
        // A rate limit or server error is not the refusal, even when it
        // points at the unavailable page.
        r.undetermined(why).region(edge);
        return;
    }
    if is_claude_refusal(&resp) {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("app-unavailable-in-region")
            .region(edge);
        return;
    }
    if (200..300).contains(&resp.status)
        || ((300..400).contains(&resp.status) && is_claude_own_redirect(resp.location()))
    {
        r.set(Verdict::Available, Basis::ServiceResponse)
            .region(edge);
        return;
    }
    r.undetermined(format!("unrecognised {} location={loc}", resp.status));
}

/// A redirect that stays on Claude's own site (its sign-in page, a locale):
/// the app was served. A redirect anywhere else (a challenge host, a block
/// page elsewhere) proves nothing. Claude's sites are claude.ai, claude.com
/// (its unavailable page lives there: `302 Location:
/// https://claude.com/app-unavailable-in-region#_`, seen 2026-12-19 from
/// Hong Kong and mainland China) and anthropic.com.
pub(crate) fn is_claude_own_redirect(location: Option<&str>) -> bool {
    let Some(loc) = location else {
        return false;
    };
    let Ok(base) = reqwest::Url::parse("https://claude.ai/") else {
        return false;
    };
    base.join(loc).ok().is_some_and(|url| {
        url.scheme() == "https"
            && url.host_str().is_some_and(|h| {
                h == "claude.ai"
                    || h.ends_with(".claude.ai")
                    || h == "claude.com"
                    || h.ends_with(".claude.com")
                    || h == "anthropic.com"
                    || h.ends_with(".anthropic.com")
            })
    })
}

async fn claude_code(p: &Probe, r: &mut CheckResult) {
    let resp = match p.get("https://claude.ai/install.sh").await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let loc = resp.location().unwrap_or("").to_owned();
    r.see(
        "GET claude.ai/install.sh",
        format!("{} location={loc}", resp.status),
    );
    if let Some(why) = no_answer(&resp) {
        r.undetermined(why);
        return;
    }
    if is_claude_refusal(&resp) {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("app-unavailable-in-region");
        return;
    }
    if !(resp.status / 100 == 3 && is_claude_code_download(resp.location())) {
        r.undetermined(format!("unrecognised {}", resp.status));
        return;
    }
    // Install is reachable; using it needs the API. The API's warning
    // (outside the list) says more than the install note, so it stays.
    anthropic_api(p, r).await;
    // The API answered, not Claude Code itself: the CLI's own use is
    // inferred from it (as Codex's is from the OpenAI API).
    if r.basis == Basis::ServiceResponse {
        r.basis = Basis::Inferred;
    }
    if r.note_key != Some(notes::API_OUTSIDE_LIST.key) {
        r.set_note(notes::CLAUDE_CODE_INSTALL);
    }
}

// ---------------------------------------------------------------- Google

static GEMINI_COUNTRY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#",2,1,200,\\?"([A-Z]{3})\\?""#).ok());
static K4_PLACE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"K4WWud","\[\[\\"([^\\"]+)\\""#).ok());

/// The country the Gemini page embeds, read the way the check reads it
/// (an ISO alpha-3 code that maps to a country). Shared with drift.
pub(crate) fn gemini_country(body: &str) -> Option<String> {
    crate::cap1(&GEMINI_COUNTRY, body)
        .and_then(|c| regions::alpha3_to_2(&c))
        .filter(|c| regions::is_country(c))
}

/// Google's own view of where this network is, from Gemini. `Err` carries why
/// none could be read (Google's abuse "sorry" page is common on shared IPs).
async fn google_country(p: &Probe, r: &mut CheckResult) -> Result<String, String> {
    let resp = p.get("https://gemini.google.com/app?hl=en").await?;
    if resp.is_google_sorry() {
        r.see(
            "GET gemini.google.com/app",
            format!("{} → google.com/sorry", resp.status),
        );
        return Err("google_sorry".to_owned());
    }
    if let Some(why) = no_answer(&resp) {
        r.see("GET gemini.google.com/app", resp.short());
        return Err(why);
    }
    if resp.status != 200 {
        r.see(
            "GET gemini.google.com/app",
            format!(
                "{} location={}",
                resp.status,
                resp.location().unwrap_or_default()
            ),
        );
        return Err(format!("unrecognised {}", resp.status));
    }
    let a3 = crate::cap1(&GEMINI_COUNTRY, &resp.body);
    r.see(
        "GET gemini.google.com/app",
        format!("200 country={}", a3.as_deref().unwrap_or("-")),
    );
    if let Some(c) = gemini_country(&resp.body) {
        return Ok(c);
    }
    // Fallback: the location string Gemini shows under the prompt box.
    let req = p
        .plain
        .post("https://gemini.google.com/_/BardChatUi/data/batchexecute?rpcids=K4WWud&hl=en")
        .header("content-type", "application/x-www-form-urlencoded;charset=UTF-8")
        .body("f.req=%5B%5B%5B%22K4WWud%22%2C%22%5B%5B0%5D%2C%5B%5C%22en-US%5C%22%5D%5D%22%2Cnull%2C%22generic%22%5D%5D%5D");
    let k = p.send(req).await?;
    // Only a successful answer carries Google's reading of the location.
    let place = if k.status == 200 && usable(&k) {
        crate::cap1(&K4_PLACE, &k.body)
    } else {
        None
    };
    r.see(
        "POST gemini batchexecute K4WWud",
        format!("{} {}", k.status, place.as_deref().unwrap_or("-")),
    );
    if let Some(why) = no_answer(&k) {
        return Err(format!("location lookup: {why}"));
    }
    if k.status != 200 {
        return Err(format!("location lookup: unrecognised {}", k.status));
    }
    place
        .as_deref()
        .and_then(place_country)
        .ok_or_else(|| "no google country".to_owned())
}

/// The country at the end of a Google place ("Kinshasa, Democratic Republic
/// of the Congo"): the last comma-separated part, or, for names that carry a
/// comma themselves ("Virgin Islands, U.S."), the longer tails in turn.
fn place_country(place: &str) -> Option<String> {
    // No country name is longer than this; longer tails are never looked up,
    // so a field full of commas costs linear work, not quadratic.
    // The longest tail is tried first, so a name that carries a comma
    // ("Hong Kong, China") wins over the country at its end.
    const LONGEST_NAME: usize = 64;
    let cuts = place.match_indices(',').map(|(i, _)| i + 1);
    std::iter::once(0)
        .chain(cuts)
        .skip_while(|&i| place.len() - i > LONGEST_NAME)
        .find_map(|i| place.get(i..).and_then(regions::name_to_2))
}

async fn gemini(p: &Probe, r: &mut CheckResult) {
    match google_country(p, r).await {
        Ok(c) if c == "CN" => {
            r.set(Verdict::Partial, Basis::OfficialList)
                .reason("Mainland China (Workspace only)")
                .region(Some(c));
        }
        Ok(c) => by_list(r, "gemini_web", &c, Basis::OfficialList),
        Err(e) => {
            r.undetermined(e);
        }
    }
    if r.verdict != Verdict::Undetermined {
        r.set_note(notes::GEMINI_GOOGLE_COUNTRY);
    }
}

async fn gemini_api(p: &Probe, r: &mut CheckResult) {
    // A fake key gets as far as key validation; a refused location answers
    // "User location is not supported" before that (community reports).
    let resp = match p
        .get("https://generativelanguage.googleapis.com/v1beta/models?key=AIzaSyA-zephyr-region-probe-000000000000")
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see(
        "GET generativelanguage.googleapis.com/v1beta/models",
        resp.short(),
    );
    if usable(&resp) && resp.body.contains("User location is not supported") {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("FAILED_PRECONDITION: User location is not supported");
        return;
    }
    if let Some(why) = no_answer(&resp) {
        r.undetermined(why);
        return;
    }
    if !(resp.status == 400 && resp.body.contains("API_KEY_INVALID")) {
        r.undetermined(format!("unrecognised {}", resp.status));
        return;
    }
    match google_country(p, r).await {
        Ok(c) => by_list(r, "gemini_api", &c, Basis::Inferred),
        Err(e) => {
            r.undetermined(format!("API reachable; {e}"));
            return;
        }
    }
    r.set_note(notes::GEMINI_API_NO_KEY);
}

async fn antigravity(p: &Probe, r: &mut CheckResult) {
    match google_country(p, r).await {
        Ok(c) => by_list(r, "antigravity", &c, Basis::Inferred),
        Err(e) => {
            r.undetermined(e);
            return;
        }
    }
    r.set_note(notes::ANTIGRAVITY_ACCOUNT);
}

// ---------------------------------------------------------------- Microsoft, xAI, others

/// Copilot's `regionCode`, read the way the check reads it. Only a country
/// code is a region: an empty, placeholder or malformed `regionCode` is no
/// reading at all, never a country missing from the exclusions. Shared with
/// the drift fingerprint.
pub(crate) fn copilot_region(resp: &Resp) -> Option<String> {
    resp.json().and_then(|j| {
        j.get("regionCode")
            .and_then(|v| v.as_str())
            .map(str::to_ascii_uppercase)
            .filter(|c| regions::is_country(c))
    })
}

async fn copilot(p: &Probe, r: &mut CheckResult) {
    let resp = match p
        .get("https://copilot.microsoft.com/c/api/user?api-version=2")
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    let region = copilot_region(&resp);
    r.see(
        "GET copilot.microsoft.com/c/api/user",
        format!(
            "{} regionCode={}",
            resp.status,
            region.as_deref().unwrap_or("-")
        ),
    );
    if usable(&resp)
        && (resp.body.contains("not yet available in your region")
            || resp.body.contains("isn't available in your region"))
    {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("not available in your region")
            .region(region);
        return;
    }
    if let Some(why) = no_answer(&resp) {
        // A challenge or error page's `regionCode` is not a reading.
        r.undetermined(why);
        return;
    }
    match (resp.status, region) {
        (200, Some(c)) if c == "SY" => {
            // US comprehensive sanctions on Syria ended on 2025-07-01, and
            // Microsoft has not said whether it still counts Syria as an
            // embargoed market: neither verdict has a basis.
            r.undetermined("SY: embargo status unknown since US sanctions were lifted")
                .region(Some(c));
        }
        (200, Some(c)) => {
            by_list(r, "copilot_microsoft", &c, Basis::OfficialList);
            if r.verdict == Verdict::Restricted && c != "CN" {
                // Microsoft names only China; the embargoed markets are the
                // US comprehensive-sanctions set, Zephyr's reading of
                // "embargoed markets" (see data/regions.json).
                r.set(Verdict::Restricted, Basis::Inferred)
                    .reason(format!("{c} treated as an embargoed market (inferred)"));
            }
        }
        _ if resp.is_waf_block() => {
            r.undetermined("waf");
        }
        (s, _) => {
            r.undetermined(format!("unrecognised {s}"));
        }
    }
}

async fn github_copilot(p: &Probe, r: &mut CheckResult) {
    // The refusal (403 trade_restricted_country) needs a signed-in token.
    // Anonymously: reachability, plus the region other services report.
    let resp = match p.get("https://api.githubcopilot.com/models").await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see("GET api.githubcopilot.com/models", resp.short());
    if usable(&resp) && resp.body.contains("trade_restricted_country") {
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("trade_restricted_country");
        return;
    }
    if !copilot_asks_for_auth(&resp) {
        // Reachability is only proven by the endpoint's own request for a
        // token; a block, a rate limit or a server error proves nothing.
        r.undetermined(no_answer(&resp).unwrap_or_else(|| format!("unrecognised {}", resp.status)));
        return;
    }
    let Some(loc) = trace_into(p, r, NEUTRAL_TRACE_HOST).await else {
        r.undetermined("no region");
        return;
    };
    by_list(r, "github_copilot", &loc, Basis::Inferred);
    r.set_note(notes::GITHUB_TRADE);
}

/// The models endpoint asking for a token (400 "missing required
/// Authorization header", or 401): the anonymous request reached GitHub.
fn copilot_asks_for_auth(resp: &Resp) -> bool {
    matches!(resp.status, 400 | 401)
        && usable(resp)
        && resp.body.to_ascii_lowercase().contains("authorization")
}

static GROK_COUNTRY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"countryCode\\?"\s*:\s*\\?"([A-Z]{2})\\?""#).ok());

/// grok.com's `countryCode`, read the way the check reads it (a real
/// country code only). Shared with drift.
pub(crate) fn grok_country(body: &str) -> Option<String> {
    crate::cap_country(&GROK_COUNTRY, body)
}

/// What grok.com's front page said.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GrokWeb {
    /// "This service is not available in your region."
    Refused,
    /// 200: the web app was served.
    Served,
    /// Cloudflare challenge or WAF page: says nothing about region.
    Challenge,
    /// Request failed, or an answer this version does not recognise.
    NoAnswer(String),
}

fn classify_grok_web(resp: &Resp) -> GrokWeb {
    if let Some(why) = resp.failure() {
        GrokWeb::NoAnswer(why)
    } else if resp.is_waf_block() {
        GrokWeb::Challenge
    } else if let Some(why) = no_answer(resp) {
        GrokWeb::NoAnswer(why)
    } else if resp.body.contains("not available in your region") {
        GrokWeb::Refused
    } else if resp.status == 200 && grok_country(&resp.body).is_some() {
        // Only the web app itself carries its `countryCode`; a bare 200 page
        // (maintenance, portal, block page) is not the app being served.
        GrokWeb::Served
    } else if resp.status == 200 {
        GrokWeb::NoAnswer("200 without the web app".to_owned())
    } else {
        GrokWeb::NoAnswer(format!("unrecognised {}", resp.status))
    }
}

/// What `GET api.x.ai/v1/realtime` without credentials said. The rule is the
/// one Cursor's client uses for its Grok Voice reachability check
/// (`molten/dist/electron-main/host.cjs`, `reachability.ts`). Samples
/// 2026-12-16: US, HK (5 exits) and MO (3 exits) all answered 401 with `cf-ray`
/// (verified). The 403 refusal branch has not been seen from any exit yet
/// (unverified); mainland exits never reach xAI.
#[derive(Debug, Clone, PartialEq, Eq)]
enum XaiRealtime {
    /// 403 from xAI's edge (`cf-ray` present) and the body says "not
    /// available in your region"; holds the text.
    Refused(String),
    /// 401 or 200 from xAI's Cloudflare edge (`cf-ray` present): passed
    /// whatever gate stands before authentication.
    NotRefused(u16),
    /// No `cf-ray` and a redirect or an HTML page: something in the path
    /// answered instead of xAI (captive portal, proxy, gateway).
    Gateway,
    /// Cloudflare challenge or WAF page.
    Challenge,
    /// A timeout, rate limit, server error or cut body; holds the reason.
    Failed(String),
    /// Anything else (including 407 from a proxy).
    Other(u16),
}

fn classify_xai_realtime(resp: &Resp) -> XaiRealtime {
    const REFUSAL: &str = "not available in your region";
    // A timeout, rate limit or server error keeps its own reason, even on a
    // challenge page.
    if let Some(why) = resp.failure() {
        return XaiRealtime::Failed(why);
    }
    // A challenge or WAF page is never xAI's refusal, whatever its body says.
    if resp.is_waf_block() {
        return XaiRealtime::Challenge;
    }
    if let Some(why) = resp.no_answer() {
        // A body cut at the size cap, a rate limit or a server error: no
        // answer either way, but the reason is kept.
        return XaiRealtime::Failed(why);
    }
    // xAI answers through its own edge (`cf-ray`), the refusal included: the
    // same words from anything else in the path are not xAI's answer.
    let has_ray = resp.header("cf-ray").is_some();
    if has_ray && resp.status == 403 && resp.body.contains(REFUSAL) {
        let text: String = resp.body.trim().chars().take(200).collect();
        return XaiRealtime::Refused(text.replace(['\n', '\r'], " "));
    }
    if has_ray && matches!(resp.status, 200 | 401) {
        return XaiRealtime::NotRefused(resp.status);
    }
    let html = resp
        .header("content-type")
        .is_some_and(|c| c.contains("text/html"));
    if !has_ray && (resp.status / 100 == 3 || html) {
        return XaiRealtime::Gateway;
    }
    XaiRealtime::Other(resp.status)
}

/// The Grok verdict from both signals, strongest first: a refusal from
/// either, then grok.com serving the app, then the realtime endpoint not
/// refusing. Challenges, gateways and failed requests are never a refusal.
/// Whether api.x.ai supplied the merged Grok verdict (its refusal, or the
/// availability inferred from it), as [`merge_grok`] decides.
fn realtime_won(web: &GrokWeb, rt: Option<&XaiRealtime>) -> bool {
    let refused = matches!(rt, Some(XaiRealtime::Refused(_)));
    let inferred = matches!(rt, Some(XaiRealtime::NotRefused(_)));
    (refused && *web != GrokWeb::Refused)
        || (inferred && !matches!(web, GrokWeb::Refused | GrokWeb::Served))
}

fn merge_grok(web: &GrokWeb, rt: Option<&XaiRealtime>) -> (Verdict, Basis, String, Option<Note>) {
    if *web == GrokWeb::Refused {
        return (
            Verdict::Restricted,
            Basis::ServiceResponse,
            "not available in your region".to_owned(),
            None,
        );
    }
    if let Some(XaiRealtime::Refused(text)) = rt {
        return (
            Verdict::Restricted,
            Basis::ServiceResponse,
            format!("api.x.ai/v1/realtime 403: {text}"),
            Some(notes::XAI_REFUSAL),
        );
    }
    if *web == GrokWeb::Served {
        return (
            Verdict::Available,
            Basis::ServiceResponse,
            String::new(),
            None,
        );
    }
    let web_why = match web {
        GrokWeb::Challenge => "grok.com cf_challenge".to_owned(),
        GrokWeb::NoAnswer(e) => format!("grok.com {e}"),
        GrokWeb::Refused | GrokWeb::Served => String::new(),
    };
    match rt {
        Some(XaiRealtime::NotRefused(code)) => (
            Verdict::Available,
            Basis::Inferred,
            format!("xAI realtime {code}, not refused ({web_why})"),
            Some(notes::GROK_INFERRED),
        ),
        Some(XaiRealtime::Gateway) => (
            Verdict::Undetermined,
            Basis::None,
            format!("{web_why}; xAI realtime answered by a gateway (no cf-ray)"),
            None,
        ),
        Some(XaiRealtime::Challenge) => (
            Verdict::Undetermined,
            Basis::None,
            format!("{web_why}; xAI realtime cf_challenge"),
            None,
        ),
        Some(XaiRealtime::Failed(why)) => (
            Verdict::Undetermined,
            Basis::None,
            format!("{web_why}; xAI realtime {why}"),
            None,
        ),
        Some(XaiRealtime::Other(s)) => (
            Verdict::Undetermined,
            Basis::None,
            format!("{web_why}; xAI realtime unrecognised {s}"),
            None,
        ),
        Some(XaiRealtime::Refused(_)) | None => (
            Verdict::Undetermined,
            Basis::None,
            format!("{web_why}; xAI realtime request failed"),
            None,
        ),
    }
}

async fn grok(p: &Probe, r: &mut CheckResult) {
    let edge = trace_into(p, r, "grok.com").await;
    let (web, served) = match p.get("https://grok.com/").await {
        Ok(resp) => {
            let read = grok_country(&resp.body);
            r.see(
                "GET grok.com/",
                format!(
                    "{} countryCode={}",
                    resp.status,
                    read.as_deref().unwrap_or("-")
                ),
            );
            // Only a recognised answer (the app served, or its refusal)
            // supplies a country; a cut, failed, challenged or unrecognised
            // page (a plain 404) is not the web app's answer, and the edge
            // country stands instead.
            let web = classify_grok_web(&resp);
            let served = read.filter(|_| matches!(web, GrokWeb::Served | GrokWeb::Refused));
            (web, served)
        }
        Err(e) => {
            r.see("GET grok.com/", format!("error {e}"));
            (GrokWeb::NoAnswer(e), None)
        }
    };
    let rt = if web == GrokWeb::Refused {
        None
    } else {
        match p.get("https://api.x.ai/v1/realtime").await {
            Ok(resp) => {
                r.see(
                    "GET api.x.ai/v1/realtime",
                    format!(
                        "{} cf-ray={}",
                        resp.short(),
                        resp.header("cf-ray").unwrap_or("-")
                    ),
                );
                Some(classify_xai_realtime(&resp))
            }
            Err(e) => {
                // A failed request is not a refusal; its reason (a timeout,
                // a reset) is kept for the result, as for an HTTP failure.
                r.see("GET api.x.ai/v1/realtime", format!("error {e}"));
                Some(XaiRealtime::Failed(e))
            }
        }
    };
    let (verdict, basis, reason, note) = merge_grok(&web, rt.as_ref());
    r.set(verdict, basis);
    if !reason.is_empty() {
        r.reason(reason);
    }
    // A verdict api.x.ai supplied (its refusal, or availability inferred
    // from it) reports no region of its own, and grok.com's reading (another
    // host, possibly another exit) is not where api.x.ai answered; both stay
    // in the evidence.
    r.region(if realtime_won(&web, rt.as_ref()) {
        None
    } else {
        served.or(edge)
    });
    match note {
        Some(n) => r.set_note(n),
        None => r.clear_note(),
    }
}

/// Where a followed windsurf.com request ended: `None` off Windsurf's own
/// site (windsurf.com, or devin.ai where it now sends the home page; a
/// portal, an interceptor: no verdict either way), `Some(true)` on
/// its `/restricted` page, `Some(false)` anywhere else on the site. Shared
/// with the drift fingerprint.
pub(crate) fn windsurf_page(url: &str) -> Option<bool> {
    if !crate::on_service_site("windsurf", url) {
        return None;
    }
    let u = reqwest::Url::parse(url).ok()?;
    // The first path segment is exactly `restricted`: `/restricted-access`
    // is another page.
    Some(u.path_segments().and_then(|mut s| s.next()) == Some("restricted"))
}

async fn windsurf(p: &Probe, r: &mut CheckResult) {
    let resp = match p.get_follow("https://windsurf.com/").await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see(
        "GET windsurf.com/ (follow)",
        format!("{} {}", resp.status, resp.url),
    );
    let page = windsurf_page(&resp.url);
    if let Some(why) = no_answer(&resp) {
        r.undetermined(why);
    } else if page.is_none() {
        r.undetermined(format!("redirected off Windsurf's site ({})", resp.status));
    } else if page == Some(true) && (200..300).contains(&resp.status) {
        // The restriction page itself was served; a 404 at that route is
        // not Windsurf refusing.
        r.set(Verdict::Restricted, Basis::ServiceResponse)
            .reason("restricted");
    } else if resp.status == 200 {
        r.set(Verdict::Available, Basis::ServiceResponse);
    } else {
        r.undetermined(format!("unrecognised {}", resp.status));
    }
}

/// Client version the Connect requests announce (Cursor 3.34.23, the build
/// the endpoints were read from).
const CURSOR_CLIENT_VERSION: &str = "3.34.23";

/// `ServerTime` answered by Cursor's backend: 200 with its timestamps.
fn cursor_reachable(resp: &Resp) -> bool {
    resp.status == 200 && usable(resp) && resp.body.contains("transmitTimestamp")
}

async fn cursor(p: &Probe, r: &mut CheckResult) {
    // Cursor filters models by the providers' lists, by request IP. No
    // unauthenticated Cursor endpoint reports a region; `ServerTime` only
    // proves the backend answers, so the verdict stays inferred from the
    // lists.
    let req = p
        .plain
        .post("https://api2.cursor.sh/aiserver.v1.AiService/ServerTime")
        .header("content-type", "application/json")
        .header("connect-protocol-version", "1")
        .header("x-cursor-client-version", CURSOR_CLIENT_VERSION)
        .body("{}");
    let resp = match p.send(req).await {
        Ok(resp) => resp,
        Err(e) => {
            r.undetermined(e);
            return;
        }
    };
    r.see(
        "POST api2.cursor.sh/aiserver.v1.AiService/ServerTime",
        resp.short(),
    );
    if !cursor_reachable(&resp) {
        r.undetermined(no_answer(&resp).unwrap_or_else(|| format!("unrecognised {}", resp.status)));
        return;
    }
    let Some(loc) = trace_into(p, r, NEUTRAL_TRACE_HOST).await else {
        r.undetermined("no region");
        return;
    };
    let mut missing = Vec::new();
    for (vendor, list) in [
        ("OpenAI", "openai"),
        ("Anthropic", "anthropic"),
        ("Google", "gemini_api"),
    ] {
        match regions::check(list, &loc) {
            Some(Listed::Supported) => {}
            Some(Listed::NotSupported) => missing.push(vendor),
            None => {
                // No list answers for this code: nothing is known either way.
                r.undetermined(format!("no list entry for region {loc:?}"));
                return;
            }
        }
    }
    r.region(Some(loc));
    if missing.is_empty() {
        r.set(Verdict::Available, Basis::Inferred);
    } else if missing.len() == 3 {
        r.set(Verdict::Restricted, Basis::Inferred)
            .reason("none of the model vendors (OpenAI, Anthropic, Google) serves this region");
    } else {
        r.set(Verdict::Partial, Basis::Inferred)
            .reason(format!("model vendors unavailable: {}", missing.join(", ")));
    }
    r.set_note(notes::CURSOR_VENDORS);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn statsig_country() {
        let html = r#"..."statsigContext":{"locale":"en-US","ip":"203.0.113.4","country":"TW","region":"Taiwan"}..."#;
        assert_eq!(crate::cap_country(&STATSIG_COUNTRY, html).unwrap(), "TW");
        let escaped = r#"statsigContext\":{\"locale\":\"en-US\",\"country\":\"JP\"}"#;
        assert_eq!(crate::cap_country(&STATSIG_COUNTRY, escaped).unwrap(), "JP");
        // The page also lists countries elsewhere; those must not match.
        assert!(crate::cap1(
            &STATSIG_COUNTRY,
            r#"{"country":"UZ"} statsigContext":{"ip":"x"}"#
        )
        .is_none());
    }

    #[test]
    fn statsig_user_country() {
        let esc = r#"\"user\":{\"customIDs\":{\"DeviceId\":\"a\"},\"ip\":\"203.0.113.81\",\"userAgent\":\"Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/131.0\",\"country\":\"JP\",\"locale\":\"en-US\""#;
        assert_eq!(
            crate::cap_country(&STATSIG_USER_COUNTRY, esc).unwrap(),
            "JP"
        );
        let plain = r#""ip":"2001:db8::1","userAgent":"x","country":"US""#;
        assert_eq!(
            crate::cap_country(&STATSIG_USER_COUNTRY, plain).unwrap(),
            "US"
        );
        // Tax-id tables list countries too; without the ip/userAgent lead-in
        // they must not match.
        assert!(crate::cap1(
            &STATSIG_USER_COUNTRY,
            r#"{\"type\":\"ua_vat\",\"country\":\"UA\"}"#
        )
        .is_none());
    }

    #[test]
    fn gemini_patterns() {
        assert_eq!(
            crate::cap1(&GEMINI_COUNTRY, r#"x,2,1,200,"USA",y"#).unwrap(),
            "USA"
        );
        let k = r#")]}'
[["wrb.fr","K4WWud","[[\"Oregon, USA\",\"SWML_DESCRIPTION_FROM_YOUR_INTERNET_ADDRESS\",false]]"#;
        assert_eq!(crate::cap1(&K4_PLACE, k).unwrap(), "Oregon, USA");
    }

    #[test]
    fn place_country_reads_names_with_commas() {
        assert_eq!(place_country("Oregon, USA").as_deref(), Some("US"));
        assert_eq!(
            place_country("Kinshasa, Democratic Republic of the Congo").as_deref(),
            Some("CD")
        );
        // A country name that carries a comma itself.
        assert_eq!(
            place_country("Kinshasa, Congo, The Democratic Republic of the").as_deref(),
            Some("CD")
        );
        assert_eq!(
            place_country("Charlotte Amalie, Virgin Islands, U.S.").as_deref(),
            Some("VI")
        );
        assert_eq!(place_country("Japan").as_deref(), Some("JP"));
        assert_eq!(place_country("Hong Kong, China").as_deref(), Some("HK"));
        assert_eq!(
            place_country("Central, Hong Kong, China").as_deref(),
            Some("HK")
        );
        assert_eq!(place_country("Macao, China").as_deref(), Some("MO"));
        assert_eq!(place_country("Beijing, China").as_deref(), Some("CN"));
        assert_eq!(
            place_country("Atlanta, Georgia, USA").as_deref(),
            Some("US")
        );
        assert_eq!(place_country("Nowhere, Atlantis"), None);
        let commas = format!("{}Japan", ",".repeat(10_000));
        assert_eq!(place_country(&commas).as_deref(), Some("JP"));
        assert_eq!(place_country(&",".repeat(10_000)), None);
    }

    const XAI_401: &str = r#"{"code":"The request does not have valid authentication credentials","error":"No credentials presented. [WKE=unauthenticated:no-credentials]"}"#;

    #[test]
    fn xai_realtime_rules() {
        // Observed 2026-12-16 from US, HK and MO exits.
        let ok = Resp::fake(
            401,
            &[
                ("cf-ray", "a6aab1586e9a7c66-MFM"),
                ("content-type", "application/json"),
            ],
            XAI_401,
        );
        assert_eq!(classify_xai_realtime(&ok), XaiRealtime::NotRefused(401));
        let refused = Resp::fake(
            403,
            &[("cf-ray", "x-HKG")],
            "This service is not available in your region.",
        );
        assert_eq!(
            classify_xai_realtime(&refused),
            XaiRealtime::Refused("This service is not available in your region.".into())
        );
        // The same words without xAI's ray come from something else in the
        // path: not a refusal.
        let gate = Resp::fake(
            403,
            &[("content-type", "text/html")],
            "<p>This service is not available in your region.</p>",
        );
        assert_eq!(classify_xai_realtime(&gate), XaiRealtime::Gateway);
        let bare = Resp::fake(403, &[], "This service is not available in your region.");
        assert_eq!(classify_xai_realtime(&bare), XaiRealtime::Other(403));
        // A gateway or portal answers without Cloudflare's ray.
        let portal = Resp::fake(302, &[("location", "http://10.0.0.1/login")], "");
        assert_eq!(classify_xai_realtime(&portal), XaiRealtime::Gateway);
        let html = Resp::fake(
            200,
            &[("content-type", "text/html")],
            "<html>blocked</html>",
        );
        assert_eq!(classify_xai_realtime(&html), XaiRealtime::Gateway);
        let challenge = Resp::fake(403, &[("cf-ray", "x"), ("cf-mitigated", "challenge")], "");
        assert_eq!(classify_xai_realtime(&challenge), XaiRealtime::Challenge);
        // 401 without the ray is not xAI's edge.
        let no_ray = Resp::fake(401, &[("content-type", "application/json")], XAI_401);
        assert_eq!(classify_xai_realtime(&no_ray), XaiRealtime::Other(401));
        // A 403 without the wording is not a region refusal.
        let plain403 = Resp::fake(403, &[("cf-ray", "x")], "forbidden");
        assert_eq!(classify_xai_realtime(&plain403), XaiRealtime::Other(403));
        assert_eq!(
            classify_xai_realtime(&Resp::fake(407, &[], "")),
            XaiRealtime::Other(407)
        );
    }

    #[test]
    fn grok_merge_takes_strongest_signal() {
        let refused = XaiRealtime::Refused("not available in your region".into());
        let ok = XaiRealtime::NotRefused(401);
        // A refusal from either source wins.
        let (v, b, _, _) = merge_grok(&GrokWeb::Refused, Some(&ok));
        assert_eq!((v, b), (Verdict::Restricted, Basis::ServiceResponse));
        let (v, b, why, _) = merge_grok(&GrokWeb::Served, Some(&refused));
        assert_eq!((v, b), (Verdict::Restricted, Basis::ServiceResponse));
        assert!(why.contains("not available in your region"));
        // grok.com serving the app beats the realtime 401.
        let (v, b, _, _) = merge_grok(&GrokWeb::Served, Some(&ok));
        assert_eq!((v, b), (Verdict::Available, Basis::ServiceResponse));
        let (v, b, _, _) = merge_grok(&GrokWeb::Served, None);
        assert_eq!((v, b), (Verdict::Available, Basis::ServiceResponse));
        // Challenge on grok.com: the realtime 401 decides, weakly.
        let (v, b, _, note) = merge_grok(&GrokWeb::Challenge, Some(&ok));
        assert_eq!((v, b), (Verdict::Available, Basis::Inferred));
        assert_eq!(note, Some(notes::GROK_INFERRED));
        assert!(notes::GROK_INFERRED.en.contains("unverified"));
        // Only a verdict api.x.ai supplied drops grok.com's region.
        assert!(realtime_won(&GrokWeb::Challenge, Some(&ok)));
        assert!(realtime_won(&GrokWeb::Served, Some(&refused)));
        assert!(!realtime_won(&GrokWeb::Served, Some(&ok)));
        assert!(!realtime_won(&GrokWeb::Refused, Some(&refused)));
        assert!(!realtime_won(
            &GrokWeb::Challenge,
            Some(&XaiRealtime::Gateway)
        ));
        // Challenges, gateways and failures never become a refusal.
        for rt in [
            None,
            Some(XaiRealtime::Gateway),
            Some(XaiRealtime::Challenge),
            Some(XaiRealtime::Other(503)),
            Some(XaiRealtime::Failed("503 server error".into())),
        ] {
            let (v, _, _, _) = merge_grok(&GrokWeb::Challenge, rt.as_ref());
            assert_eq!(v, Verdict::Undetermined);
            let (v, _, _, _) = merge_grok(&GrokWeb::NoAnswer("connect failed".into()), rt.as_ref());
            assert_eq!(v, Verdict::Undetermined);
        }
    }

    #[test]
    fn grok_web_rules() {
        let refused = Resp::fake(403, &[], "This service is not available in your region.");
        assert_eq!(classify_grok_web(&refused), GrokWeb::Refused);
        let ch = Resp::fake(403, &[("cf-mitigated", "challenge")], "Just a moment...");
        assert_eq!(classify_grok_web(&ch), GrokWeb::Challenge);
        let waf = Resp::fake(403, &[], "<title>Attention Required! | Cloudflare</title>");
        assert_eq!(classify_grok_web(&waf), GrokWeb::Challenge);
        assert_eq!(
            classify_grok_web(&Resp::fake(200, &[], r#"{"countryCode":"JP"}"#)),
            GrokWeb::Served
        );
        // A 200 page without the web app's own data is not the app.
        assert!(matches!(
            classify_grok_web(&Resp::fake(200, &[], "<html>Maintenance</html>")),
            GrokWeb::NoAnswer(_)
        ));
        assert!(matches!(
            classify_grok_web(&Resp::fake(500, &[], "")),
            GrokWeb::NoAnswer(_)
        ));
    }

    #[test]
    fn refusal_cause_never_claims_an_unread_region() {
        let none = refusal_cause("openai", None, "403", "address type");
        assert!(none.contains("region unknown"), "{none}");
        let listed = refusal_cause("openai", Some("JP"), "403", "address type");
        assert!(listed.contains("region listed"), "{listed}");
        let not_listed = refusal_cause("openai", Some("CN"), "403", "address type");
        assert!(
            not_listed.contains("not in the official list"),
            "{not_listed}"
        );
    }

    #[test]
    fn positive_signals_need_a_usable_answer() {
        let waf = [("x-amzn-waf-action", "challenge")];
        assert!(passed_gate(
            &Resp::fake(401, &[], "invalid_request_error"),
            "invalid_request_error"
        ));
        assert!(!passed_gate(
            &Resp::fake(401, &waf, "invalid_request_error"),
            "invalid_request_error"
        ));
        assert!(!cursor_reachable(&Resp::fake(
            200,
            &waf,
            "transmitTimestamp"
        )));
        // The iOS endpoint's redirect counts only while it stays on OpenAI.
        let mut ios = Resp::fake(302, &[("location", "https://chatgpt.com/")], "");
        ios.url = "https://ios.chat.openai.com/".to_owned();
        assert!(chatgpt_ios_ordinary(&ios));
        let mut portal = Resp::fake(302, &[("location", "https://portal.example/login")], "");
        portal.url = "https://ios.chat.openai.com/".to_owned();
        assert!(!chatgpt_ios_ordinary(&portal));
        assert!(chatgpt_ios_ordinary(&Resp::fake(404, &[], "")));
        assert!(!chatgpt_ios_ordinary(&Resp::fake(403, &[], "")));
        let redirect = [("location", "https://claude.ai/app-unavailable-in-region")];
        assert!(is_claude_refusal(&Resp::fake(302, &redirect, "")));
        // A Location header on a 200 sent the client nowhere.
        assert!(!is_claude_refusal(&Resp::fake(200, &redirect, "")));
        let cg = [("location", "/unsupported_country")];
        assert!(chatgpt_refusal(&Resp::fake(302, &cg, "")).is_some());
        assert!(chatgpt_refusal(&Resp::fake(200, &cg, "")).is_none());
        assert!(is_claude_refusal(&Resp::fake(
            200,
            &[],
            "App unavailable in region"
        )));
        assert!(!is_claude_refusal(&Resp::fake(429, &redirect, "")));
        // A redirect elsewhere is read by its target, not by wording in its body.
        assert!(!is_claude_refusal(&Resp::fake(
            302,
            &[("location", "https://claude.ai/login")],
            "App unavailable in region"
        )));
        assert!(!is_claude_refusal(&Resp::fake(
            503,
            &[],
            "App unavailable in region"
        )));
    }

    #[test]
    fn claude_redirects_count_only_on_its_own_site() {
        for loc in [
            "/login",
            "https://claude.ai/login?returnTo=%2F",
            "https://www.anthropic.com/claude",
            "https://claude.com/app-unavailable-in-region#_",
        ] {
            assert!(is_claude_own_redirect(Some(loc)), "{loc}");
        }
        for loc in [
            "https://challenge.example.com/check",
            "https://claude.ai.example.com/",
            "http://claude.ai/login",
            "//evil.example/",
        ] {
            assert!(!is_claude_own_redirect(Some(loc)), "{loc}");
        }
        assert!(!is_claude_own_redirect(None));
    }

    #[test]
    fn chatgpt_refusal_redirect_and_windsurf_pages_are_on_their_own_sites() {
        for loc in [
            "https://chatgpt.com/?unsupported_country=1",
            "/unsupported_country",
            "https://auth.openai.com/unsupported",
        ] {
            assert!(is_chatgpt_unsupported_redirect(Some(loc)), "{loc}");
        }
        for loc in [
            "https://portal.example/login?unsupported=true",
            "https://chatgpt.com.evil.example/unsupported",
            "https://chatgpt.com/auth/login",
            "/auth/login?feature=unsupported_browser",
            "https://chatgpt.com/unsupported_browser",
        ] {
            assert!(!is_chatgpt_unsupported_redirect(Some(loc)), "{loc}");
        }
        assert!(!is_chatgpt_unsupported_redirect(None));
        let portal = Resp::fake(
            302,
            &[("location", "https://portal.example/?unsupported=1")],
            "",
        );
        assert_eq!(chatgpt_refusal(&portal), None);
        // The body of a redirect elsewhere may repeat its target; only the
        // validated Location counts.
        let echoed = Resp::fake(
            302,
            &[("location", "https://sso.example/?next=unsupported_country")],
            "Redirecting to https://sso.example/?next=unsupported_country",
        );
        assert_eq!(chatgpt_refusal(&echoed), None);
        assert_eq!(windsurf_page("https://windsurf.com/restricted"), Some(true));
        assert_eq!(
            windsurf_page("https://windsurf.com/restricted/"),
            Some(true)
        );
        assert_eq!(
            windsurf_page("https://windsurf.com/restricted-access"),
            Some(false)
        );
        assert_eq!(
            windsurf_page("https://windsurf.com/restrictedness"),
            Some(false)
        );
        assert_eq!(windsurf_page("https://windsurf.com/editor"), Some(false));
        assert_eq!(windsurf_page("https://codeium.windsurf.com/"), Some(false));
        // Where windsurf.com sends its home page now (2026-12-19).
        assert_eq!(windsurf_page("https://devin.ai/desktop"), Some(false));
        assert_eq!(windsurf_page("https://devin.ai.example/desktop"), None);
        assert_eq!(windsurf_page("https://example.com/restricted"), None);
        assert_eq!(windsurf_page("http://windsurf.com/"), None);
        assert_eq!(gemini_country(r#",2,1,200,"JPN""#).as_deref(), Some("JP"));
        assert_eq!(gemini_country(r#",2,1,200,"XXX""#), None);
        assert_eq!(grok_country(r#"countryCode":"XX""#), None);
    }

    #[test]
    fn claude_refusal_and_download_hosts_are_parsed() {
        assert!(is_claude_unavailable_redirect(Some(
            "/app-unavailable-in-region"
        )));
        assert!(is_claude_unavailable_redirect(Some(
            "https://claude.ai/app-unavailable-in-region?x=1"
        )));
        // The refusal as Claude sends it (2026-12-19, Hong Kong and mainland
        // China, for claude.ai/ and claude.ai/install.sh alike).
        let real = [("location", "https://claude.com/app-unavailable-in-region#_")];
        assert!(is_claude_unavailable_redirect(Some(real[0].1)));
        assert!(is_claude_refusal(&Resp::fake(302, &real, "")));
        assert!(!is_claude_unavailable_redirect(Some(
            "https://claude.com.example/app-unavailable-in-region"
        )));
        assert!(!is_claude_unavailable_redirect(Some(
            "https://portal.example/?next=app-unavailable-in-region"
        )));
        // Only the unavailable page itself, not a path that merely contains it.
        assert!(!is_claude_unavailable_redirect(Some(
            "https://claude.ai/app-unavailable-in-regionary"
        )));
        assert!(!is_claude_unavailable_redirect(Some(
            "https://claude.ai/help/app-unavailable-in-region"
        )));
        assert!(is_claude_code_download(Some(
            "https://downloads.claude.ai/claude-code-releases/bootstrap.sh"
        )));
        for loc in [
            "https://example.com/?u=downloads.claude.ai",
            "http://downloads.claude.ai/x",
            "https://downloads.claude.ai.example.com/x",
        ] {
            assert!(!is_claude_code_download(Some(loc)), "{loc}");
        }
        assert!(!is_claude_code_download(None));
    }

    #[test]
    fn page_countries_must_be_real() {
        let ok = r#"{\"ip\":\"203.0.113.4\",\"userAgent\":\"x\",\"country\":\"JP\"}"#;
        assert_eq!(chatgpt_country(ok).as_deref(), Some("JP"));
        let placeholder = r#"{\"ip\":\"203.0.113.4\",\"userAgent\":\"x\",\"country\":\"XX\"}"#;
        assert_eq!(chatgpt_country(placeholder), None);
        // Without the Statsig user's `ip`, the check cannot read it either.
        assert_eq!(
            chatgpt_country(r#"{"userAgent":"Mozilla","country":"JP"}"#),
            None
        );
        let copilot = |b: &str| copilot_region(&Resp::fake(200, &[], b));
        assert_eq!(copilot(r#"{"regionCode":"us"}"#).as_deref(), Some("US"));
        assert_eq!(copilot(r#"{"regionCode":"XX"}"#), None);
    }

    #[test]
    fn failed_answers_are_no_answer() {
        assert!(no_answer(&Resp::fake(429, &[], "")).is_some());
        assert!(no_answer(&Resp::fake(503, &[], "")).is_some());
        assert!(no_answer(&Resp::fake(403, &[("cf-mitigated", "challenge")], "")).is_some());
        assert!(no_answer(&Resp::fake(200, &[], "<html>")).is_none());
        assert!(no_answer(&Resp::fake(403, &[], "Unable to load site")).is_none());
    }

    #[test]
    fn anthropic_refusal_needs_its_own_shape() {
        let own = Resp::fake(
            403,
            &[],
            r#"{"type":"error","error":{"type":"forbidden","message":"Request not allowed"}}"#,
        );
        assert!(is_anthropic_refusal(&own));
        assert!(!is_anthropic_refusal(&Resp::fake(
            403,
            &[],
            "Forbidden by policy"
        )));
        // A gateway's own JSON with the same word is not Anthropic's shape.
        assert!(!is_anthropic_refusal(&Resp::fake(
            403,
            &[],
            r#"{"message":"forbidden"}"#
        )));
        assert!(!is_anthropic_refusal(&Resp::fake(
            403,
            &[],
            "Request not allowed"
        )));
        assert!(!is_anthropic_refusal(&Resp::fake(
            403,
            &[("cf-mitigated", "challenge")],
            r#""forbidden""#
        )));
        let mut cut = own;
        cut.truncated = true;
        assert!(!is_anthropic_refusal(&cut));
    }

    #[test]
    fn truncated_answers_settle_nothing() {
        let mut auth = Resp::fake(401, &[], "missing required Authorization header");
        auth.truncated = true;
        assert!(!copilot_asks_for_auth(&auth));
        let mut refused = Resp::fake(
            403,
            &[("cf-ray", "x-HKG")],
            "This service is not available in your region.",
        );
        refused.truncated = true;
        assert!(matches!(
            classify_xai_realtime(&refused),
            XaiRealtime::Failed(_)
        ));
        let mut ok = Resp::fake(401, &[("cf-ray", "x")], XAI_401);
        ok.truncated = true;
        assert!(matches!(classify_xai_realtime(&ok), XaiRealtime::Failed(_)));
        assert_eq!(
            classify_xai_realtime(&Resp::fake(503, &[("cf-ray", "x")], "")),
            XaiRealtime::Failed("503 server error".into())
        );
    }

    #[test]
    fn copilot_reachability_needs_the_token_request() {
        let ok = Resp::fake(400, &[], "missing required Authorization header");
        assert!(copilot_asks_for_auth(&ok));
        assert!(!copilot_asks_for_auth(&Resp::fake(
            503,
            &[],
            "authorization"
        )));
        assert!(!copilot_asks_for_auth(&Resp::fake(
            403,
            &[],
            "rate limited"
        )));
        assert!(!copilot_asks_for_auth(&Resp::fake(
            401,
            &[("cf-mitigated", "challenge")],
            "authorization"
        )));
    }

    #[test]
    fn cursor_server_time() {
        let ok = Resp::fake(
            200,
            &[("content-type", "application/json")],
            r#"{"receiveTimestamp":1765853000.1,"transmitTimestamp":1765853000.2}"#,
        );
        assert!(cursor_reachable(&ok));
        assert!(!cursor_reachable(&Resp::fake(
            200,
            &[],
            "<html>Cursor</html>"
        )));
        assert!(!cursor_reachable(&Resp::fake(
            501,
            &[],
            r#"{"code":"unimplemented"}"#
        )));
    }
}
