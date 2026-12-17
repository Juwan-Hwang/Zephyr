//! Thin HTTP layer: capped bodies, no redirects unless asked, a shared
//! per-host cache of Cloudflare `/cdn-cgi/trace` answers.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, USER_AGENT};
use tokio::sync::Mutex;

pub(crate) const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
const MAX_BODY: usize = 4 * 1024 * 1024;

/// A response with its body read (up to 4 MiB).
#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: String,
    /// Final URL (after redirects, when the client followed them).
    pub url: String,
    /// The body was cut at the 4 MiB cap: what follows the cut is unknown.
    pub truncated: bool,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn location(&self) -> Option<&str> {
        self.header("location")
    }

    /// Cloudflare managed challenge, or an equivalent JS challenge page.
    pub fn is_challenge(&self) -> bool {
        self.header("cf-mitigated") == Some("challenge")
            || (self.status == 403 && self.body.contains("Just a moment..."))
            || self.header("x-amzn-waf-action") == Some("challenge")
    }

    /// A CDN or WAF block page that carries no region meaning.
    pub fn is_waf_block(&self) -> bool {
        if self.is_challenge() {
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

    /// Why this answer carries no verdict at all: a challenge or WAF page,
    /// a rate limit or a server error. Its body is never read for a verdict,
    /// even when it happens to contain one of the service's phrases.
    pub fn no_answer(&self) -> Option<String> {
        if self.is_challenge() {
            Some("cf_challenge".to_owned())
        } else if self.is_waf_block() {
            Some("waf".to_owned())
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
            follow: make(reqwest::redirect::Policy::limited(8))?,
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
        let head = match headers.get("location").and_then(|v| v.to_str().ok()) {
            Some(loc) => format!("{status} location={}", cut_chars(loc.to_owned(), 120)),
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
                Ok(r) if r.status == 200 => parse_trace(&r.body),
                _ => None,
            };
        }
        held.clone()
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
    if loc.len() != 2 || !loc.bytes().all(|b| b.is_ascii_uppercase()) || loc == "XX" {
        return None;
    }
    Some(Trace {
        ip: field("ip").unwrap_or_default(),
        loc,
        warp: field("warp").unwrap_or_default(),
    })
}

fn describe(e: reqwest::Error) -> String {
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
        for loc in ["XX", "T1", "12", "tw", "USA", ""] {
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
}
