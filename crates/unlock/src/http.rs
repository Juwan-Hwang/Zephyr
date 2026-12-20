//! Thin HTTP layer: capped bodies, no redirects unless asked (and then only
//! to public hosts), a shared per-host cache of Cloudflare `/cdn-cgi/trace`
//! answers.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, USER_AGENT};
use tokio::sync::Mutex;

pub(crate) const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
/// Prime Video's home page is about 5.7 MB and carries `currentTerritory`
/// near its end (seen 2026-12-16): the cap sits well above every page a
/// check reads.
const MAX_BODY: usize = 16 * 1024 * 1024;

/// A response with its body read (up to 16 MiB).
#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: String,
    /// Final URL (after redirects, when the client followed them).
    pub url: String,
    /// The body was cut at the size cap: what follows the cut is unknown.
    pub truncated: bool,
}

/// `html` without its `<!-- … -->` comments; an unclosed comment runs to
/// the end.
fn strip_comments(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find("<!--") {
        out.push_str(rest.get(..open).unwrap_or_default());
        let after = rest.get(open + 4..).unwrap_or_default();
        match after.find("-->") {
            Some(close) => rest = after.get(close + 3..).unwrap_or_default(),
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Lower-case `html` without the contents of its raw-text elements
/// (`script`, `style`, `textarea`): words written there are not markup. An
/// unclosed one runs to the end. One forward pass: an element ends only at
/// its exact closing tag name followed by `>`, `/` or whitespace
/// (`</script-example>` does not end a script).
fn strip_raw_text(lower: &str) -> String {
    const RAW: [&str; 3] = ["script", "style", "textarea"];
    let delimited = |at: usize| {
        lower
            .get(at..)
            .and_then(|r| r.chars().next())
            .is_some_and(|c| c == '>' || c == '/' || c.is_ascii_whitespace())
    };
    let mut out = String::with_capacity(lower.len());
    let mut copied = 0;
    let mut pos = 0;
    while let Some(off) = lower.get(pos..).and_then(|r| r.find('<')) {
        let name_at = pos + off + 1;
        let opened = RAW.iter().find(|n| {
            lower.get(name_at..).is_some_and(|r| r.starts_with(*n)) && delimited(name_at + n.len())
        });
        let Some(name) = opened else {
            pos = name_at;
            continue;
        };
        out.push_str(lower.get(copied..name_at - 1).unwrap_or_default());
        let close = format!("</{name}");
        let mut from = name_at + name.len();
        let end = loop {
            match lower.get(from..).and_then(|r| r.find(&close)) {
                Some(c) if delimited(from + c + close.len()) => break Some(from + c),
                Some(c) => from += c + close.len(),
                None => break None,
            }
        };
        let Some(gt) = end.and_then(|at| lower.get(at..)?.find('>').map(|g| at + g + 1)) else {
            return out;
        };
        copied = gt;
        pos = gt;
    }
    out.push_str(lower.get(copied..).unwrap_or_default());
    out
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn location(&self) -> Option<&str> {
        self.header("location")
    }

    /// `Location` of an actual redirect (3xx); a `Location` header on any
    /// other answer did not send the client anywhere.
    pub fn redirect_location(&self) -> Option<&str> {
        if (300..400).contains(&self.status) {
            self.location()
        } else {
            None
        }
    }

    /// Google's unusual-traffic page, by this answer's own URL or an actual
    /// redirect to it, relative (`/sorry/index`) or absolute. A `Location` on
    /// a served page sent the client nowhere and does not count.
    pub fn is_google_sorry(&self) -> bool {
        let sorry = |s: &str| {
            reqwest::Url::parse(&self.url)
                .ok()
                .and_then(|base| base.join(s).ok())
                .or_else(|| reqwest::Url::parse(s).ok())
                .is_some_and(|u| {
                    is_google_host(&u.host_str().unwrap_or_default().to_ascii_lowercase())
                        && u.path_segments()
                            .and_then(|mut p| p.next())
                            .is_some_and(|p| p == "sorry")
                })
        };
        sorry(&self.url) || self.redirect_location().is_some_and(sorry)
    }

    /// Cloudflare managed challenge, or an equivalent bot or human check
    /// (AWS WAF, a "verify you are human" page, `PerimeterX`, `DataDome`).
    pub fn is_challenge(&self) -> bool {
        self.header("cf-mitigated") == Some("challenge")
            // AWS WAF answers its CHALLENGE and CAPTCHA actions alike (202 or
            // 405 with this header): neither reached the service.
            || self
                .header("x-amzn-waf-action")
                .is_some_and(|a| a.eq_ignore_ascii_case("challenge") || a.eq_ignore_ascii_case("captcha"))
            || (self.status >= 400 && HUMAN_CHECK.iter().any(|marker| self.body.contains(marker)))
            || self.titled_human_check()
    }

    /// A page whose own `<title>` is a human check, whatever its status: an
    /// interstitial served with 200 is still not the service's page.
    fn titled_human_check(&self) -> bool {
        let title = self.title_lower();
        HUMAN_TITLE.iter().any(|t| title.contains(t))
    }

    /// The page's own `<title>`, lower case (empty when it has none), read
    /// from the first 64 KiB.
    fn title_lower(&self) -> String {
        // Cut at a character boundary: a cut inside a multibyte character
        // must not fall back to the whole body.
        let mut cut = self.body.len().min(64 * 1024);
        while !self.body.is_char_boundary(cut) {
            cut -= 1;
        }
        let lower = strip_raw_text(&strip_comments(
            &self
                .body
                .get(..cut)
                .unwrap_or_default()
                .to_ascii_lowercase(),
        ));
        // The element itself: `<title>` or `<title attr…>`, not `<titlebar>`
        // and not title-like text inside a comment or a script (removed
        // above).
        let Some(open) = lower.match_indices("<title").map(|(i, _)| i).find(|&i| {
            lower
                .get(i + 6..)
                .and_then(|r| r.chars().next())
                .is_some_and(|c| c == '>' || c.is_ascii_whitespace())
        }) else {
            return String::new();
        };
        let rest = lower.get(open..).unwrap_or_default();
        rest.find('>')
            .and_then(|gt| {
                let inner = rest.get(gt + 1..)?;
                inner.find("</title").and_then(|end| inner.get(..end))
            })
            .unwrap_or_default()
            .to_owned()
    }

    /// A CDN or WAF block page that carries no region meaning.
    pub fn is_waf_block(&self) -> bool {
        if self.is_challenge() {
            return true;
        }
        // Cloudflare's block page is sometimes served with 200: its own title
        // is enough, whatever the status.
        if self
            .title_lower()
            .contains("attention required! | cloudflare")
        {
            return true;
        }
        self.status == 403
            && (self.body.contains("Request blocked.") && self.body.contains("cloudfront")
                || self.body.contains("Attention Required! | Cloudflare")
                || self.body.contains("Access Denied")
                    && self
                        .header("server")
                        .is_some_and(|s| s.contains("AkamaiGHost")))
    }

    /// Why this answer carries no verdict at all: a rate limit, a server
    /// error, a timeout or a cut body (reported first, even when the page is
    /// also a challenge), then a challenge or WAF page. Its body is never
    /// read for a verdict, even when it happens to contain one of the
    /// service's phrases.
    pub fn no_answer(&self) -> Option<String> {
        if let Some(why) = self.failure() {
            Some(why)
        } else if self.is_challenge() {
            Some("cf_challenge".to_owned())
        } else if self.is_waf_block() {
            Some("waf".to_owned())
        } else {
            None
        }
    }

    /// Why the answer failed outright, whatever page it shows: a body cut
    /// at the size cap, a request timeout, a rate limit or a server error. A challenge page
    /// with one of these is a failure first, so no fallback (such as the
    /// official list) is read from it.
    pub fn failure(&self) -> Option<String> {
        if self.truncated {
            // The part past the cut may hold the answer, or contradict it.
            Some("body cut at the size cap".to_owned())
        } else if self.status == 408 {
            Some("408 request timeout".to_owned())
        } else if self.status == 429 {
            Some("429 rate limited".to_owned())
        } else if self.status >= 500 {
            Some(format!("{} server error", self.status))
        } else {
            None
        }
    }

    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_str(self.body.trim_start_matches(")]}'").trim()).ok()
    }

    /// A canned response for unit tests.
    #[cfg(test)]
    pub(crate) fn fake(status: u16, headers: &[(&'static str, &'static str)], body: &str) -> Self {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.insert(*k, HeaderValue::from_static(v));
        }
        Self {
            status,
            headers: map,
            body: body.to_owned(),
            url: String::new(),
            truncated: false,
        }
    }

    pub fn short(&self) -> String {
        let mut b: String = self.body.chars().take(160).collect();
        b = b.replace(['\n', '\r'], " ");
        format!("{} {}", self.status, b)
    }
}

/// Wording of bot and human-verification pages (on an error status only).
const HUMAN_CHECK: &[&str] = &[
    "Just a moment...",
    "Verify you are human",
    "verify you are a human",
    "px-captcha",
    "captcha-delivery.com",
];

/// Titles of human-verification interstitials (lower case).
const HUMAN_TITLE: &[&str] = &[
    "just a moment...",
    "verify you are human",
    "verify you are a human",
];

/// Everything a check needs: two clients over the same route (one follows
/// redirects, one does not) and the trace cache.
pub struct Probe {
    pub(crate) plain: reqwest::Client,
    pub(crate) follow: reqwest::Client,
    /// One slot per host: a lookup holds its host's slot, so checks that
    /// share a host send one trace request between them. Only an answer is
    /// kept; a failed lookup leaves the slot empty for the next check to retry.
    traces: Mutex<HashMap<String, Arc<Mutex<Option<Trace>>>>>,
}

#[derive(Debug, Clone)]
pub struct Trace {
    pub ip: String,
    pub loc: String,
    pub warp: String,
}

impl Probe {
    /// Build from a client builder factory, so the caller decides the route
    /// (a proxy, a bound local address, nothing). The factory is called twice.
    pub fn new(builder: impl Fn() -> reqwest::ClientBuilder) -> Result<Self, String> {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(UA));
        headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("text/html,application/json;q=0.9,*/*;q=0.8"),
        );
        let make = |policy: reqwest::redirect::Policy| {
            builder()
                .default_headers(headers.clone())
                .redirect(policy)
                // Google answers with very large header blocks (CSP, reporting);
                // the default limit resets the HTTP/2 stream.
                .http2_max_header_list_size(256 * 1024)
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|e| e.to_string())
        };
        Ok(Self {
            plain: make(reqwest::redirect::Policy::none())?,
            follow: make(public_redirects())?,
            traces: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) async fn send(&self, req: reqwest::RequestBuilder) -> Result<Resp, String> {
        let resp = req.send().await.map_err(describe)?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let url = resp.url().to_string();
        // The status and redirect arrived before the body: a body that then
        // fails keeps them in the error, so the evidence shows what was seen.
        // The redirect's query and fragment stay out: they can carry the
        // request's own values (Bahamut's anonymous device id).
        let head = match headers.get("location").and_then(|v| v.to_str().ok()) {
            Some(loc) => format!("{status} location={}", cut_chars(location_path(loc), 120)),
            None => status.to_string(),
        };
        let mut body = Vec::new();
        let mut truncated = false;
        let mut resp = resp;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("{head}, then body {}", describe(e)))?
        {
            let room = MAX_BODY.saturating_sub(body.len());
            if chunk.len() > room {
                body.extend_from_slice(chunk.get(..room).unwrap_or_default());
                truncated = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Resp {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
            url,
            truncated,
        })
    }

    pub(crate) async fn get(&self, url: &str) -> Result<Resp, String> {
        self.send(self.plain.get(url)).await
    }

    pub(crate) async fn get_follow(&self, url: &str) -> Result<Resp, String> {
        self.send(self.follow.get(url)).await
    }

    /// Cloudflare's trace on `host`: the country the service's own edge sees.
    pub async fn trace(&self, host: &str) -> Option<Trace> {
        let slot = Arc::clone(self.traces.lock().await.entry(host.to_owned()).or_default());
        let mut held = slot.lock().await;
        if held.is_none() {
            *held = match self.get(&format!("https://{host}/cdn-cgi/trace")).await {
                // A challenge, WAF page or cut body is not the edge's answer:
                // it is neither parsed nor kept, so the next lookup retries.
                Ok(r) if r.status == 200 && r.no_answer().is_none() => parse_trace(&r.body),
                _ => None,
            };
        }
        held.clone()
    }
}

/// Follow at most 8 redirects, and only to public `http(s)` hosts: a
/// `Location` naming a loopback, private or link-local address, or a local
/// name, is not followed (the redirect itself is the answer the check sees);
/// neither is one from `https` down to plain `http`.
///
/// The limit of this guarantee: through a proxy a host name is resolved by
/// the proxy (the node's exit), not here, so a public-looking name is
/// followed whatever address the exit resolves it to. That address is on
/// the exit's network, not this machine's, and the request carries no
/// account or cookie. A direct route that installs `PublicDns` (the CLI's)
/// also drops any resolved address that is not public.
fn public_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        // `previous()` holds the first URL too (reqwest's own limit counts
        // it the same way): eight redirects make nine entries.
        if attempt.previous().len() > 8 {
            attempt.error("too many redirects")
        } else if is_public_target(attempt.url())
            && !downgrades(attempt.previous().last(), attempt.url())
        {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// A redirect from an `https` page to plain `http`: not followed, so the
/// answer a check reads is still one the service sent over TLS.
fn downgrades(from: Option<&reqwest::Url>, to: &reqwest::Url) -> bool {
    from.is_some_and(|f| f.scheme() == "https") && to.scheme() == "http"
}

pub(crate) fn is_public_target(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(raw) = url.host_str() else {
        return false;
    };
    // A trailing dot ends a fully qualified name: `127.0.0.1.` is still
    // the loopback address, so it is removed before the address is read.
    let host = raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => is_public_v4(ip),
        Ok(std::net::IpAddr::V6(ip)) => is_public_v6(ip),
        Err(_) => {
            let name = host.trim_end_matches('.').to_ascii_lowercase();
            !(name == "localhost"
                || [
                    ".localhost",
                    ".localdomain",
                    ".local",
                    ".internal",
                    ".lan",
                    ".home.arpa",
                ]
                .iter()
                .any(|suffix| name.ends_with(suffix))
                || !name.contains('.'))
        }
    }
}

const fn is_public_v4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        // 192.0.2.0/24, 198.51.100.0/24, 203.0.113.0/24 (documentation)
        || ip.is_documentation()
        // 0.0.0.0/8 ("this network"), 240.0.0.0/4 (reserved)
        || a == 0
        || a >= 240
        // 100.64.0.0/10 (shared address space), 192.0.0.0/24 (protocol
        // assignments), 198.18.0.0/15 (benchmarking)
        || (a == 100 && b & 0xc0 == 64)
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && b & 0xfe == 18))
}

fn is_public_v6(ip: std::net::Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let [s0, s1, s2, s3, s4, s5, _, _] = ip.segments();
    let [_, _, b2, b3, b4, b5, _, _, _, _, _, _, b12, b13, b14, b15] = ip.octets();
    // Forms that carry an IPv4 address inside are as public as that address:
    // NAT64 (64:ff9b::/96 well-known; 64:ff9b:1::/48 local-use maps into a
    // network's own addresses) and 6to4 (2002::/16, the address in bits
    // 16..48).
    if (s0, s1) == (0x64, 0xff9b) {
        return [s2, s3, s4, s5] == [0, 0, 0, 0]
            && is_public_v4(std::net::Ipv4Addr::new(b12, b13, b14, b15));
    }
    if s0 == 0x2002 {
        return is_public_v4(std::net::Ipv4Addr::new(b2, b3, b4, b5));
    }
    // IPv4-compatible (::/96, deprecated): `::a.b.c.d` is that IPv4 address.
    // `::` and `::1` fall here too and are not public (0.0.0.0/8).
    if [s0, s1, s2, s3, s4, s5] == [0; 6] {
        return is_public_v4(std::net::Ipv4Addr::new(b12, b13, b14, b15));
    }
    let first = s0;
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || first & 0xfe00 == 0xfc00
        || first & 0xffc0 == 0xfe80
        // 2001:db8::/32 (documentation)
        || (first, s1) == (0x2001, 0x0db8)
        // Site-local (deprecated, still routed on some internal networks).
        || first & 0xffc0 == 0xfec0)
}

/// A resolver for a client with no proxy in front of it (the CLI run
/// directly): it drops every resolved address that is not public, so a
/// public-looking name that resolves (or re-resolves) to loopback, a private
/// network or a link-local address is never connected to. It checks the
/// addresses the connection actually uses, which a check on the redirect's
/// spelling cannot. Through a proxy the proxy resolves names on its own
/// side, so this resolver is not involved there.
///
/// 198.18.0.0/15 is kept: a fake-IP DNS (Clash, mihomo) answers every name
/// from that range and routes the connection itself.
pub struct PublicDns;

impl reqwest::dns::Resolve for PublicDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let public: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| resolved_is_public(a.ip()))
                .collect();
            if public.is_empty() {
                return Err(format!("{host} resolves to no public address").into());
            }
            let addrs: reqwest::dns::Addrs = Box::new(public.into_iter());
            Ok(addrs)
        })
    }
}

fn resolved_is_public(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            is_public_v4(v4) || (a == 198 && b & 0xfe == 18)
        }
        std::net::IpAddr::V6(v6) => is_public_v6(v6),
    }
}

pub(crate) fn parse_trace(body: &str) -> Option<Trace> {
    let field = |k: &str| {
        body.lines()
            .find_map(|l| l.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
            .map(str::to_owned)
    };
    let loc = field("loc")?;
    // Cloudflare writes XX for unknown and T1 for Tor: neither is a country.
    // Nor is any other code outside ISO 3166-1 (ZZ, EU, ...).
    if !crate::regions::is_country(&loc) {
        return None;
    }
    // Optional fields go into the evidence: an address that does not parse,
    // or a WARP state longer than its few known words, is left out rather
    // than costing the country reading.
    let ip = field("ip")
        .filter(|ip| ip.len() <= 45 && ip.parse::<std::net::IpAddr>().is_ok())
        .unwrap_or_default();
    let warp = field("warp")
        .filter(|w| w.len() <= 16 && w.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or_default();
    Some(Trace { ip, loc, warp })
}

/// A `Location` value without its query and fragment.
pub(crate) fn location_path(loc: &str) -> String {
    loc.split(['?', '#']).next().unwrap_or_default().to_owned()
}

fn describe(error: reqwest::Error) -> String {
    // The request URL can carry a query value (Bahamut's anonymous device
    // id); the reason that reaches results and reports never names it.
    let e = error.without_url();
    if e.is_timeout() {
        "timeout".to_owned()
    } else if e.is_connect() {
        "connect failed".to_owned()
    } else {
        let mut s = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(inner) = src {
            s.push_str(": ");
            s.push_str(&inner.to_string());
            src = inner.source();
        }
        cut_chars(s, 240)
    }
}

/// The first `max` characters of `s`. Error text can be localised, so the
/// cut falls on a character, never inside one.
fn cut_chars(mut s: String, max: usize) -> String {
    if let Some((at, _)) = s.char_indices().nth(max) {
        s.truncate(at);
    }
    s
}

/// Google's own host: `google.<tld>` or a name under it, where the suffix
/// is one Google registers (`com`, a country code, or `com.`/`co.` plus a
/// country code), so `google.com.example.net` is not Google.
fn is_google_host(host: &str) -> bool {
    let labels: Vec<&str> = host.trim_end_matches('.').split('.').collect();
    let cc = |l: &str| l.len() == 2 && l.bytes().all(|b| b.is_ascii_lowercase());
    labels.iter().enumerate().any(|(i, l)| {
        *l == "google"
            && match labels.get(i + 1..).unwrap_or_default() {
                [one] => *one == "com" || cc(one),
                [sld, top] => (*sld == "com" || *sld == "co") && cc(top),
                _ => false,
            }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn trace_fields() {
        let t = parse_trace("fl=1\nip=203.0.113.4\nloc=TW\nwarp=off\n").unwrap();
        assert_eq!(
            (t.ip.as_str(), t.loc.as_str(), t.warp.as_str()),
            ("203.0.113.4", "TW", "off")
        );
        // Bad optional fields are dropped, the country stays.
        let junk = format!("ip=not-an-ip\nloc=JP\nwarp={}\n", "x".repeat(100));
        let t = parse_trace(&junk).unwrap();
        assert_eq!(
            (t.ip.as_str(), t.loc.as_str(), t.warp.as_str()),
            ("", "JP", "")
        );
        let t = parse_trace("ip=2001:db8::1\nloc=JP\nwarp=plus\n").unwrap();
        assert_eq!((t.ip.as_str(), t.warp.as_str()), ("2001:db8::1", "plus"));
        for loc in ["XX", "ZZ", "EU", "T1", "12", "tw", "USA", ""] {
            assert!(
                parse_trace(&format!("ip=203.0.113.4\nloc={loc}\n")).is_none(),
                "{loc}"
            );
        }
    }

    #[test]
    fn error_text_is_cut_on_a_character() {
        let long = "连接被重置".repeat(100);
        let cut = cut_chars(long, 240);
        assert_eq!(cut.chars().count(), 240);
        assert_eq!(cut_chars("short".to_owned(), 240), "short");
    }

    #[test]
    fn redirects_do_not_drop_to_plain_http() {
        let u = |s: &str| reqwest::Url::parse(s).unwrap();
        assert!(downgrades(
            Some(&u("https://a.example/")),
            &u("http://a.example/")
        ));
        assert!(!downgrades(
            Some(&u("http://a.example/")),
            &u("http://b.example/")
        ));
        assert!(!downgrades(
            Some(&u("http://a.example/")),
            &u("https://a.example/")
        ));
        assert!(!downgrades(
            Some(&u("https://a.example/")),
            &u("https://b.example/")
        ));
        assert!(!downgrades(None, &u("http://a.example/")));
    }

    #[test]
    fn redirects_only_reach_public_hosts() {
        let ok = |u: &str| is_public_target(&reqwest::Url::parse(u).unwrap());
        assert!(ok("https://www.netflix.com/title/1"));
        assert!(ok("https://8.8.8.8/x"));
        for bad in [
            "http://127.0.0.1/",
            "http://127.0.0.1./",
            "http://10.0.0.1./",
            "http://localhost:8080/",
            "http://localhost.localdomain/",
            "http://LOCALHOST.LOCALDOMAIN./",
            "http://10.0.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[fd00::1]/",
            "http://[fe80::1]/",
            "http://[fec0::1]/",
            "http://[::ffff:192.168.0.1]/",
            "http://router.lan/",
            "http://intranet/",
            "http://0.0.0.0/",
            "http://240.0.0.1/",
            "http://192.0.0.8/",
            "http://198.18.0.1/",
            // Documentation ranges.
            "http://203.0.113.9/",
            "http://198.51.100.1/",
            "http://192.0.2.1/",
            "http://[2001:db8::1]/",
            "file:///etc/passwd",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }

    #[test]
    fn resolved_addresses_must_be_public() {
        let ok = |s: &str| resolved_is_public(s.parse().unwrap());
        assert!(ok("8.8.8.8"));
        assert!(ok("2606:4700::1"));
        // A fake-IP DNS answer is routed by the local proxy, not a host.
        assert!(ok("198.18.0.7"));
        for bad in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.0.1",
            "169.254.169.254",
            "100.100.100.100",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "fec0::1",
            "::ffff:127.0.0.1",
            // NAT64 and 6to4 forms of private addresses.
            "64:ff9b::a00:1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::cb00:7109",
            "2002:c0a8:1::1",
            "2002:7f00:1::",
            // IPv4-compatible forms.
            "::192.168.1.1",
            "::127.0.0.1",
            "::",
            // Documentation ranges, also inside NAT64.
            "203.0.113.9",
            "2001:db8::1",
            "64:ff9b::cb00:7109",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        assert!(ok("64:ff9b::808:808"));
        assert!(ok("2002:808:808::1"));
        assert!(ok("::8.8.8.8"));
    }

    #[test]
    fn a_failed_challenge_is_a_failure_first() {
        let limited = Resp::fake(429, &[("cf-mitigated", "challenge")], "");
        assert!(limited.is_challenge());
        assert_eq!(limited.failure().as_deref(), Some("429 rate limited"));
        // The reason the user sees is the failure, not the challenge.
        assert_eq!(limited.no_answer().as_deref(), Some("429 rate limited"));
        let down = Resp::fake(503, &[("cf-mitigated", "challenge")], "");
        assert!(down.failure().is_some());
        let mut cut = Resp::fake(403, &[("cf-mitigated", "challenge")], "<html>");
        cut.truncated = true;
        assert!(cut.failure().is_some());
        // A request timeout is not an answer either.
        assert_eq!(
            Resp::fake(408, &[], "<title>Just a moment...</title>")
                .failure()
                .as_deref(),
            Some("408 request timeout")
        );
        // AWS WAF's CAPTCHA action, like its challenge, never reached the service.
        assert!(Resp::fake(405, &[("x-amzn-waf-action", "captcha")], "").is_challenge());
        assert!(Resp::fake(202, &[("x-amzn-waf-action", "challenge")], "").is_challenge());
        assert!(!Resp::fake(405, &[], "").is_challenge());
        // A plain challenge is not a failure: the list may stand in for it.
        assert!(Resp::fake(403, &[("cf-mitigated", "challenge")], "")
            .failure()
            .is_none());
    }

    #[test]
    fn cut_bodies_and_human_checks_carry_no_answer() {
        let mut cut = Resp::fake(200, &[], "<html>");
        cut.truncated = true;
        assert!(cut.no_answer().is_some());
        let human = Resp::fake(403, &[], "<h1>Verify you are human</h1>");
        assert!(human.is_challenge() && human.no_answer().is_some());
        // The same words on a served page are not a check.
        assert!(!Resp::fake(200, &[], "Verify you are human").is_challenge());
        // An interstitial titled as a human check is one, even served as 200.
        let titled = Resp::fake(200, &[], "<html><head><TITLE>Verify you are human</TITLE>");
        assert!(titled.is_challenge() && titled.no_answer().is_some());
        let moment = Resp::fake(200, &[], "<title>Just a moment...</title>");
        assert!(moment.is_challenge());
        assert!(!Resp::fake(200, &[], "<title>Claude</title>Verify you are human").is_challenge());
        // The 64 KiB cut landing inside a multibyte character still reads
        // only the head, never the whole body.
        let late = format!(
            "{}{}<title>Just a moment...</title>",
            "a".repeat(64 * 1024 - 1),
            "é"
        );
        assert!(!Resp::fake(200, &[], &late).is_challenge());
    }

    #[test]
    fn waf_and_challenge_pages() {
        let cf = Resp::fake(403, &[("cf-mitigated", "challenge")], "");
        assert!(cf.is_challenge() && cf.is_waf_block());
        let jm = Resp::fake(403, &[], "<title>Just a moment...</title>");
        assert!(jm.is_waf_block());
        let blocked = Resp::fake(
            403,
            &[("server", "cloudflare")],
            "<title>Attention Required! | Cloudflare</title> Sorry, you have been blocked",
        );
        assert!(blocked.is_waf_block() && !blocked.is_challenge());
        // The same block page served with 200 is still one.
        let blocked_200 = Resp::fake(200, &[], "<title>Attention Required! | Cloudflare</title>");
        assert!(blocked_200.is_waf_block() && blocked_200.no_answer().is_some());
        assert!(!Resp::fake(200, &[], "<title>Grok</title>").is_waf_block());
        // Title-like text in a comment is not the page's title.
        let commented = Resp::fake(
            200,
            &[],
            "<!-- <title>Just a moment...</title> --><title>Claude</title>",
        );
        assert!(!commented.is_challenge());
        // Nor is one inside a script string.
        let scripted = Resp::fake(
            200,
            &[],
            "<script>const t = \"<title>Just a moment...</title>\";</script><title>Claude</title>",
        );
        assert!(!scripted.is_challenge() && scripted.no_answer().is_none());
        assert_eq!(scripted.title_lower(), "claude");
        // A closing-name prefix does not end the script.
        let prefixed = Resp::fake(
            200,
            &[],
            "<script>a = \"</script-example> <title>Just a moment...</title>\";</script><title>Claude</title>",
        );
        assert!(!prefixed.is_challenge());
        assert_eq!(prefixed.title_lower(), "claude");
        assert_eq!(
            strip_raw_text("a<style>x</style >b<textarea>y</textarea>c<scripts>d"),
            "abc<scripts>d"
        );
        let real = Resp::fake(200, &[], "<title data-x=1>Just a moment...</title>");
        assert!(real.is_challenge());
        let akamai = Resp::fake(403, &[("server", "AkamaiGHost")], "Access Denied");
        assert!(akamai.is_waf_block());
        // A service's own 403 is not a WAF page.
        let own = Resp::fake(
            403,
            &[],
            r#"{"error":{"code":"unsupported_country_region_territory"}}"#,
        );
        assert!(!own.is_waf_block());
    }

    #[test]
    fn google_sorry_is_read_only_from_a_redirect_or_its_own_url() {
        let mut moved = Resp::fake(302, &[("location", "/sorry/index?continue=x")], "");
        moved.url = "https://gemini.google.com/app?hl=en".to_owned();
        assert!(moved.is_google_sorry());
        // A Location on a served page sent the client nowhere.
        let mut served = Resp::fake(
            200,
            &[("location", "https://www.google.com/sorry/index")],
            "",
        );
        served.url = "https://gemini.google.com/app?hl=en".to_owned();
        assert!(!served.is_google_sorry());
        let mut landed = Resp::fake(429, &[], "");
        landed.url = "https://www.google.com/sorry/index?continue=x".to_owned();
        assert!(landed.is_google_sorry());
        let mut elsewhere = Resp::fake(302, &[("location", "https://example.com/sorry/index")], "");
        elsewhere.url = "https://gemini.google.com/app".to_owned();
        assert!(!elsewhere.is_google_sorry());
        // A look-alike name that only starts with Google's is not Google.
        for host in [
            "google.com.example.net",
            "www.google.evil.com",
            "notgoogle.com",
        ] {
            let mut lookalike = Resp::fake(302, &[("location", "/sorry/index")], "");
            lookalike.url = format!("https://{host}/app");
            assert!(!lookalike.is_google_sorry(), "{host}");
        }
        for host in [
            "www.google.com",
            "google.com.hk",
            "www.google.co.jp",
            "google.de",
        ] {
            let mut own = Resp::fake(429, &[], "");
            own.url = format!("https://{host}/sorry/index");
            assert!(own.is_google_sorry(), "{host}");
        }
    }
}
