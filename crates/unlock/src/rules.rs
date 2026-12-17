//! What each check rests on, how far that has been confirmed, and what the
//! service is expected to answer, so a changed answer can be noticed.
//!
//! Every rule records:
//! - `signal`: the service's own signal the check reads;
//! - `verification` and `verified_at`: how much of it was seen from real
//!   exits, and when it was last confirmed;
//! - `fingerprints`: requests whose answers have a known shape. `drift`
//!   replays them; a shape that no longer appears means the rule may be
//!   out of date;
//! - `refusal`: fragments of the service's refusal wording. They are kept for
//!   reference and review: a runner in an allowed region cannot see them.
//!
//! The user-facing notes a check attaches are here too, as a stable key
//! (translated by the app) plus the English text (for the CLI and as a
//! fallback).

use serde::Serialize;

/// How much of a rule was seen from real exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    /// Both the allowed and the refused answer were captured from real exits.
    Verified,
    /// The allowed answer was captured; the refusal (or one branch) was not.
    Partial,
    /// No region answer exists without signing in: the verdict is the
    /// published list against the region the service's edge reported.
    ListOnly,
    /// No reliable answer has been captured yet.
    Unverified,
}

/// A rule older than this is shown as possibly out of date.
pub const STALE_AFTER_DAYS: i64 = 90;

/// Which side of the rule a fingerprint shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// What the service answers to an allowed exit.
    Allowed,
    /// What it answers to a refused exit. Only usable when the runner's own
    /// region is refused (BBC, Bilibili and Viu refuse the US).
    Refused,
}

/// One condition on a response.
#[derive(Debug, Clone, Copy)]
pub enum Cond {
    /// Status is one of these.
    Status(&'static [u16]),
    /// Body contains the text.
    Body(&'static str),
    /// Body does not contain the text.
    BodyLacks(&'static str),
    /// Body matches the regular expression.
    BodyRegex(&'static str),
    /// Header is present.
    Header(&'static str),
    /// Header contains the text.
    HeaderHas(&'static str, &'static str),
    /// Final URL (after redirects) contains the text.
    UrlHas(&'static str),
    /// Final URL (after redirects) does not contain the text.
    UrlLacks(&'static str),
    /// Header is absent, or does not contain the text.
    HeaderLacks(&'static str, &'static str),
    /// The Netflix title page holds this title's own `isAvailable` flag, read
    /// the way the check reads it (not another title's flag on the page).
    NetflixOwnFlag(&'static str),
    /// The final URL is this Viu market segment on a Viu host, read the way
    /// the check reads it (`/ott/<segment>/` on viu.com).
    ViuMarket(&'static str),
    /// The Disney+ session's `inSupportedLocation` is this value, read the
    /// way the check reads it.
    DisneySupported(bool),
    /// A redirect stays on Claude's or Anthropic's own site, read the way
    /// the check reads it; an answer that is not a redirect holds.
    ClaudeOwnRedirect,
    /// Status is in the 2xx range, as the checks that take any success read it.
    Success,
    /// Status is in the 3xx range, as the checks that take any redirect read it.
    Redirect,
    /// Status is below 400 (any success or redirect).
    StatusBelow400,
    /// The page embeds a country the `chatgpt` check can read (same parser).
    ChatgptCountry,
    /// Copilot's `regionCode` is a country the check can read (same parser).
    CopilotRegion,
    /// Abema's `isoCountryCode` is a country the check can read (same parser).
    AbemaCountry,
    /// The redirect goes to Claude Code's download host itself, read the way
    /// the check reads it.
    ClaudeCodeDownload,
    /// The answer carries a country the check's own parser reads (a real
    /// country code; placeholders such as XX do not count).
    Country(CountryField),
    /// The answer carries a country the check's own parser reads, and it is
    /// not this code (a fallback value the check does not trust on its own).
    CountryOtherThan(CountryField, &'static str),
    /// The followed request ended on the service's own site, as the check
    /// requires before it reads anything (service id as in `catalog()`).
    OnSite(&'static str),
    /// The followed windsurf.com request ended on Windsurf's own site
    /// (windsurf.com or devin.ai): on its
    /// `/restricted` page (`true`) or anywhere else there (`false`).
    WindsurfPage(bool),
    /// The `chatgpt.com` unsupported-country redirect, read the way the check
    /// reads it.
    ChatgptUnsupportedRedirect,
    /// The `tiktok.com` market-exit redirect, read the way the check reads it.
    TiktokMarketExit,
    /// The `store_region` of `tiktok.com` is this code (upper case), read the way the
    /// check reads it.
    TiktokRegion(&'static str),
    /// A redirect to Claude's unavailable page on Claude's own site, read the
    /// way the check reads it (the words in a query or on another host do
    /// not count).
    ClaudeUnavailableRedirect,
    /// A redirect is not Claude's unavailable-page redirect (the negation of
    /// `ClaudeUnavailableRedirect`).
    NotClaudeUnavailableRedirect,
    /// The followed Prime Video request ended on its `/servicerestricted`
    /// route (`true`) or not (`false`), read the way the check reads it.
    PrimeRestrictedRoute(bool),
    /// The top-level `code` of a Bilibili answer is this number, read the way
    /// the check reads it (a nested `data.code` does not count).
    BilibiliCode(i64),
    /// The BBC mediaselector `result` is this value, decoded from JSON or
    /// JSONP the way the check reads it.
    BbcResult(&'static str),
    /// The BBC mediaselector answer the check reads as available: no
    /// `result` and at least one playable media item.
    BbcMedia,
    /// The iOS `ChatGPT` endpoint's 403 classing the address as a data centre
    /// (top-level `type` is `dc`), read the way the check reads it.
    ChatgptIosDatacenter,
    /// Abema's top-level `message` is a refusal the check recognises.
    AbemaRefusal,
    /// The getdeviceid answer carries a top-level string `deviceid`, read the
    /// way the check reads it.
    BahamutDeviceId,
    /// Disney+'s location refusal, read the way the check reads it.
    DisneyForbidden,
    /// Anthropic's own 403 (`error.type` is `forbidden`), read the way the
    /// check reads it.
    AnthropicRefusal,
    /// Prime Video's `isServiceRestricted` flag is `true` (or not), whatever
    /// the spacing, read the way the check reads it.
    PrimeServiceRestricted(bool),
    /// A GraphQL answer whose errors are all request errors (validation,
    /// parse or input), none of them about the location.
    GraphqlRequestError,
    /// Abema's top-level `message` is a request error (device or input),
    /// not a refusal.
    AbemaRequestError,
}

/// Which check's country parser a `Cond::Country` uses.
#[derive(Debug, Clone, Copy)]
pub enum CountryField {
    /// `loc=` of a `cdn-cgi/trace` answer.
    Trace,
    /// The alpha-3 country on the Gemini page.
    Gemini,
    /// Netflix's `requestCountry`.
    Netflix,
    /// grok.com's `countryCode`.
    Grok,
    /// `INNERTUBE_CONTEXT_GL` on the Premium page.
    YoutubeGl,
    /// Prime Video's `currentTerritory`.
    PrimeTerritory,
    /// `data.store_region` of the passport answer.
    Tiktok,
}

/// A request to replay.
#[derive(Debug, Clone, Copy)]
pub struct Req {
    pub method: Method,
    pub url: &'static str,
    /// Follow redirects (the check does too).
    pub follow: bool,
    pub headers: &'static [(&'static str, &'static str)],
    pub body: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// A request and the answer shapes it is expected to produce. The
/// fingerprint holds when every condition of any one `expect` group holds.
#[derive(Debug, Clone, Copy)]
pub struct Fingerprint {
    pub label: &'static str,
    pub side: Side,
    /// Answers that say nothing about the rule: the request itself was
    /// refused (a validation or device error). Replayed, they are
    /// inconclusive rather than a missing shape.
    pub noise: &'static [&'static [Cond]],
    /// The other side's known answer (an allowed-side fingerprint answered
    /// with the service's recorded refusal, from a runner in a refused
    /// region): not this fingerprint's to judge, so it is skipped.
    pub opposite: &'static [&'static [Cond]],
    pub req: Req,
    pub expect: &'static [&'static [Cond]],
}

#[derive(Debug, Clone, Copy)]
pub struct Rule {
    pub id: &'static str,
    pub signal: &'static str,
    pub verification: Verification,
    /// `YYYY-MM-DD` the rule was last confirmed against real answers; for an
    /// `Unverified` rule, the date it was last reviewed, used only for aging
    /// (the app shows no verification date for it).
    pub verified_at: &'static str,
    /// `data/regions.json` lists the verdict relies on.
    pub lists: &'static [&'static str],
    pub refusal: &'static [&'static str],
    pub fingerprints: &'static [Fingerprint],
}

/// A note for the user: a stable key the app translates and its English text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Note {
    pub key: &'static str,
    pub en: &'static str,
}

macro_rules! note {
    ($name:ident, $key:literal, $en:literal) => {
        pub const $name: Note = Note { key: $key, en: $en };
    };
}

/// Notes the checks attach (`CheckResult::note_key` / `note`).
pub mod notes {
    use super::Note;
    note!(
        CODEX_INHERITS_API,
        "codex_inherits_api",
        "Reads the OpenAI API route (Codex with an API key); signed in with ChatGPT, Codex goes through chatgpt.com, which the ChatGPT row checks."
    );
    note!(IOS_DATACENTER, "ios_datacenter", "The endpoint classed this exit as a data-centre address (type=dc); whether the app refuses it is unverified.");
    note!(API_OUTSIDE_LIST_BAN, "api_outside_list_ban", "The API let the request through, but the edge country is not on the official list; accounts can be suspended when the list is enforced.");
    note!(
        API_OUTSIDE_LIST,
        "api_outside_list",
        "The API let the request through, but the edge country is not on the official list."
    );
    note!(
        CLAUDE_CODE_INSTALL,
        "claude_code_install",
        "The install URL redirects to Claude's download host; using it goes through the Claude API's verdict."
    );
    note!(GEMINI_GOOGLE_COUNTRY, "gemini_google_country", "The region is the country Google itself assigned on the Gemini page; the account's country is decided separately.");
    note!(GEMINI_API_NO_KEY, "gemini_api_no_key", "Without a key the API reports no region; Google's country was compared with the API list. One generateContent call with your own key gives the final answer.");
    note!(ANTIGRAVITY_ACCOUNT, "antigravity_account", "Antigravity checks both the Google account's country (policies.google.com/terms) and the network location; only the network location is tested here.");
    note!(GITHUB_TRADE, "github_trade", "GitHub decides by IP and billing records; anonymously only the trade-controls list can be compared, and regions such as Crimea cannot be told apart by country code.");
    note!(
        XAI_REFUSAL,
        "xai_refusal",
        "The xAI endpoint returned its region-refusal text."
    );
    note!(GROK_INFERRED, "grok_inferred", "grok.com gave no answer, so the verdict rests on the xAI endpoint not refusing; that endpoint's refusal branch (403 text) has not been seen from a refused region yet, and Hong Kong and Macau exits also returned 401 (unverified).");
    note!(CURSOR_VENDORS, "cursor_vendors", "Cursor hides models by the model vendors' lists; the exact answer needs the model list after signing in.");
    note!(TIKTOK_STORE, "tiktok_store", "store_region is TikTok's store region; signed out it can differ from where the address is.");
}

const fn get(url: &'static str) -> Req {
    Req {
        method: Method::Get,
        url,
        follow: false,
        headers: &[],
        body: None,
    }
}

const fn get_follow(url: &'static str) -> Req {
    Req {
        method: Method::Get,
        url,
        follow: true,
        headers: &[],
        body: None,
    }
}

const fn trace(label: &'static str, url: &'static str) -> Fingerprint {
    Fingerprint {
        label,
        side: Side::Allowed,
        noise: &[],
        opposite: &[],
        req: get(url),
        expect: &[&[Cond::Status(&[200]), Cond::Country(CountryField::Trace)]],
    }
}

const TRACE_CHATGPT: Fingerprint = trace(
    "edge country (cdn-cgi/trace loc=)",
    "https://chatgpt.com/cdn-cgi/trace",
);
const TRACE_OPENAI_API: Fingerprint = trace(
    "edge country (cdn-cgi/trace loc=)",
    "https://api.openai.com/cdn-cgi/trace",
);
/// The node's general exit (GitHub Copilot, Cursor have no trace of their own).
const TRACE_NEUTRAL: Fingerprint = trace(
    "general exit country (cdn-cgi/trace loc=)",
    "https://www.cloudflare.com/cdn-cgi/trace",
);
const TRACE_ANTHROPIC_API: Fingerprint = trace(
    "edge country (cdn-cgi/trace loc=)",
    "https://api.anthropic.com/cdn-cgi/trace",
);
const TRACE_CLAUDE: Fingerprint = trace(
    "edge country (cdn-cgi/trace loc=)",
    "https://claude.ai/cdn-cgi/trace",
);
const TRACE_GROK: Fingerprint = trace(
    "edge country (cdn-cgi/trace loc=)",
    "https://grok.com/cdn-cgi/trace",
);

const OPENAI_API_401: Fingerprint = Fingerprint {
    label: "unauthenticated 401 invalid_request_error",
    side: Side::Allowed,
    noise: &[],
    // OpenAI's documented refusal: from a refused exit this is the answer.
    opposite: &[&[
        Cond::Status(&[403]),
        Cond::Body("unsupported_country_region_territory"),
    ]],
    req: get("https://api.openai.com/v1/models"),
    expect: &[&[Cond::Status(&[401]), Cond::Body("invalid_request_error")]],
};

const ANTHROPIC_API_401: Fingerprint = Fingerprint {
    label: "unauthenticated 401 authentication_error",
    side: Side::Allowed,
    noise: &[],
    // Anthropic's own 403 (`"type":"forbidden"`, "Request not allowed").
    opposite: &[&[Cond::AnthropicRefusal]],
    req: get("https://api.anthropic.com/v1/models"),
    expect: &[&[Cond::Status(&[401]), Cond::Body("authentication_error")]],
};

/// Google's country on the Gemini page (`,2,1,200,"USA"`).
const GEMINI_COUNTRY: Fingerprint = Fingerprint {
    label: "Google-assigned country on the Gemini page",
    side: Side::Allowed,
    noise: &[],
    opposite: &[],
    req: get("https://gemini.google.com/app?hl=en"),
    expect: &[&[Cond::Status(&[200]), Cond::Country(CountryField::Gemini)]],
};

/// The answer's own top-level `code` (`"code": -10403`), as the check reads it.
const BILIBILI_10403: &[&[Cond]] = &[&[Cond::Status(&[200]), Cond::BilibiliCode(-10403)]];
/// The answer the check reads as allowed (`code` 0). A runner whose trace
/// leaves from the US while the Bilibili request is routed to Hong Kong or
/// Taiwan gets it (seen 2026-12-19 through a US exit): the refused shape
/// cannot be judged from there.
const BILIBILI_ALLOWED: &[&[Cond]] = &[&[Cond::Status(&[200]), Cond::BilibiliCode(0)]];

const NETFLIX_ORIGINAL: Fingerprint = Fingerprint {
    label: "title page carries the title's own isAvailable and requestCountry",
    side: Side::Allowed,
    noise: &[],
    opposite: &[],
    req: get_follow("https://www.netflix.com/title/80057281"),
    expect: &[&[
        Cond::Status(&[200]),
        Cond::OnSite("netflix"),
        Cond::NetflixOwnFlag("80057281"),
        Cond::Country(CountryField::Netflix),
    ]],
};

/// The two licensed titles: each page's own flag (either value) is what tells
/// the full catalogue from originals only; the check reads no flag without
/// the page's `requestCountry`, so neither does the replay.
const NETFLIX_LICENSED_A: Fingerprint = Fingerprint {
    label: "licensed title page carries its own isAvailable (70143836)",
    side: Side::Allowed,
    noise: &[],
    opposite: &[],
    req: get_follow("https://www.netflix.com/title/70143836"),
    expect: &[&[
        Cond::Status(&[200]),
        Cond::OnSite("netflix"),
        Cond::NetflixOwnFlag("70143836"),
        Cond::Country(CountryField::Netflix),
    ]],
};
const NETFLIX_LICENSED_B: Fingerprint = Fingerprint {
    label: "licensed title page carries its own isAvailable (81280792)",
    side: Side::Allowed,
    noise: &[],
    opposite: &[],
    req: get_follow("https://www.netflix.com/title/81280792"),
    expect: &[&[
        Cond::Status(&[200]),
        Cond::OnSite("netflix"),
        Cond::NetflixOwnFlag("81280792"),
        Cond::Country(CountryField::Netflix),
    ]],
};

/// Every rule, keyed by check id (same ids as `catalog()`).
pub static RULES: &[Rule] = &[
    Rule {
        id: "chatgpt",
        signal: "chatgpt.com: redirect to or page text `unsupported_country`; OpenAI's 403 \"Unable to load site\" block page; otherwise the Statsig user country chatgpt.com embeds (or the edge loc=) against the OpenAI list",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &["openai"],
        refusal: &["unsupported_country", "Unable to load site"],
        fingerprints: &[
            TRACE_CHATGPT,
            Fingerprint {
                label: "app shell embeds the Statsig user country",
                side: Side::Allowed,
                noise: &[],
                // The refusals the check recognises (a runner in a refused
                // region gets these instead).
                opposite: &[
                    &[Cond::Body("unsupported_country")],
                    &[Cond::ChatgptUnsupportedRedirect],
                    &[Cond::Status(&[403]), Cond::Body("Unable to load site")],
                ],
                req: Req {
                    method: Method::Get,
                    url: "https://chatgpt.com/",
                    follow: false,
                    headers: &[("accept", "*/*")],
                    body: None,
                },
                // The check's own parser: a match means the check can read
                // the country (the Statsig user's `ip` field included).
                // A clean 200 app shell only, as the check reads it.
                expect: &[&[Cond::Status(&[200]), Cond::ChatgptCountry]],
            },
        ],
    },
    Rule {
        id: "chatgpt_ios",
        signal: "ios.chat.openai.com: `unsupported_country_region_territory`, or 403 JSON `type` classing the address (dc)",
        verification: Verification::Partial,
        verified_at: "2026-12-15",
        lists: &["openai"],
        refusal: &["unsupported_country_region_territory"],
        fingerprints: &[Fingerprint {
            label: "403 JSON with the address type, or the app endpoint itself",
            side: Side::Allowed,
            noise: &[],
            // The check reads this as the refusal before any status.
            opposite: &[&[Cond::Body("unsupported_country_region_territory")]],
            req: get("https://ios.chat.openai.com/"),
            expect: &[
                &[Cond::ChatgptIosDatacenter],
                // Any status below 400, or 404, as the check reads it.
                &[Cond::StatusBelow400],
                &[Cond::Status(&[404])],
            ],
        }],
    },
    Rule {
        id: "openai_api",
        signal: "api.openai.com: 403 `unsupported_country_region_territory`; 401 `invalid_request_error` means every network gate passed",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &["openai"],
        refusal: &["unsupported_country_region_territory"],
        fingerprints: &[TRACE_OPENAI_API, OPENAI_API_401],
    },
    Rule {
        id: "codex",
        signal: "The OpenAI API route (Codex with an API key), against the OpenAI list; signed in with ChatGPT, Codex goes through chatgpt.com, which the chatgpt rule checks",
        verification: Verification::Partial,
        verified_at: "2026-12-15",
        lists: &["openai"],
        refusal: &["unsupported_country_region_territory"],
        fingerprints: &[OPENAI_API_401],
    },
    Rule {
        id: "claude",
        signal: "claude.ai: redirect to `app-unavailable-in-region`; served app means allowed; a challenge is pending",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &["anthropic"],
        refusal: &["app-unavailable-in-region", "App unavailable in region"],
        fingerprints: &[
            TRACE_CLAUDE,
            Fingerprint {
                label: "front page served (2xx/3xx, not the unavailable page)",
                side: Side::Allowed,
                noise: &[],
                opposite: &[
                    &[Cond::ClaudeUnavailableRedirect],
                    &[Cond::Body("App unavailable in region")],
                ],
                req: get("https://claude.ai/"),
                // Any 2xx, as the check takes it, or a redirect on Claude's
                // own site.
                expect: &[
                    &[
                        Cond::Success,
                        Cond::BodyLacks("App unavailable in region"),
                    ],
                    &[
                        Cond::Redirect,
                        Cond::ClaudeOwnRedirect,
                        Cond::NotClaudeUnavailableRedirect,
                        Cond::BodyLacks("App unavailable in region"),
                    ],
                ],
            },
        ],
    },
    Rule {
        id: "anthropic_api",
        signal: "api.anthropic.com: 401 `authentication_error` means the gate passed; Anthropic's own 403 (not a WAF page) is a refusal",
        verification: Verification::Verified,
        verified_at: "2026-12-16",
        lists: &["anthropic"],
        refusal: &["forbidden"],
        fingerprints: &[TRACE_ANTHROPIC_API, ANTHROPIC_API_401],
    },
    Rule {
        id: "claude_code",
        signal: "claude.ai/install.sh: redirect to downloads.claude.ai, or to `app-unavailable-in-region`; then the Claude API verdict",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &["anthropic"],
        refusal: &["app-unavailable-in-region"],
        fingerprints: &[
            Fingerprint {
                label: "install script redirects to downloads.claude.ai",
                side: Side::Allowed,
                noise: &[],
                opposite: &[
                    &[Cond::ClaudeUnavailableRedirect],
                    &[Cond::Body("App unavailable in region")],
                ],
                req: get("https://claude.ai/install.sh"),
                expect: &[&[
                    Cond::Status(&[301, 302, 303, 307, 308]),
                    Cond::ClaudeCodeDownload,
                ]],
            },
            ANTHROPIC_API_401,
        ],
    },
    Rule {
        id: "gemini",
        signal: "The country Google assigns on gemini.google.com (alpha-3, or the K4WWud location string) against the Gemini Apps list",
        verification: Verification::ListOnly,
        verified_at: "2026-12-15",
        lists: &["gemini_web"],
        refusal: &[],
        fingerprints: &[GEMINI_COUNTRY],
    },
    Rule {
        id: "gemini_api",
        signal: "generativelanguage.googleapis.com with a placeholder key: `User location is not supported` is a refusal; `API_KEY_INVALID` means reachable, then Google's country against the API list",
        verification: Verification::ListOnly,
        verified_at: "2026-12-15",
        lists: &["gemini_api"],
        refusal: &["User location is not supported"],
        fingerprints: &[
            Fingerprint {
                label: "placeholder key rejected with API_KEY_INVALID",
                side: Side::Allowed,
                noise: &[],
                opposite: &[&[Cond::Body("User location is not supported")]],
                req: get("https://generativelanguage.googleapis.com/v1beta/models?key=AIzaSyA-zephyr-region-probe-000000000000"),
                expect: &[&[Cond::Status(&[400]), Cond::Body("API_KEY_INVALID")]],
            },
            GEMINI_COUNTRY,
        ],
    },
    Rule {
        id: "antigravity",
        signal: "No signed-out region answer (the eligibility reason UNSUPPORTED_LOCATION needs a Google sign-in); Google's country against the Antigravity list",
        verification: Verification::ListOnly,
        verified_at: "2026-12-16",
        lists: &["antigravity"],
        refusal: &["UNSUPPORTED_LOCATION"],
        fingerprints: &[GEMINI_COUNTRY],
    },
    Rule {
        id: "copilot",
        signal: "copilot.microsoft.com/c/api/user `regionCode` against Microsoft's exclusions; \"not available in your region\" is a refusal",
        verification: Verification::ListOnly,
        verified_at: "2026-12-15",
        lists: &["copilot_microsoft"],
        refusal: &["not yet available in your region", "isn't available in your region"],
        fingerprints: &[Fingerprint {
            label: "user endpoint reports regionCode",
            side: Side::Allowed,
            noise: &[],
            opposite: &[
                &[Cond::Body("not yet available in your region")],
                &[Cond::Body("isn't available in your region")],
            ],
            req: get("https://copilot.microsoft.com/c/api/user?api-version=2"),
            // A country code, as the check reads it: an empty or malformed
            // `regionCode` is no reading.
            expect: &[&[Cond::Status(&[200]), Cond::CopilotRegion]],
        }],
    },
    Rule {
        id: "github_copilot",
        signal: "`trade_restricted_country` needs a signed-in token; anonymously the edge loc= against GitHub's trade-controls list",
        verification: Verification::ListOnly,
        verified_at: "2026-12-15",
        lists: &["github_copilot"],
        refusal: &["trade_restricted_country"],
        fingerprints: &[
            Fingerprint {
                label: "models endpoint asks for Authorization",
                side: Side::Allowed,
                noise: &[],
                // The refusal the check knows (seen signed in), should the
                // endpoint ever answer it to an anonymous caller from a
                // refused exit: not this fingerprint's to judge.
                opposite: &[&[Cond::Status(&[403]), Cond::Body("trade_restricted_country")]],
                req: get("https://api.githubcopilot.com/models"),
                expect: &[&[Cond::Status(&[400, 401]), Cond::BodyRegex(r"(?i)authorization")]],
            },
            TRACE_NEUTRAL,
        ],
    },
    Rule {
        id: "grok",
        signal: "grok.com \"not available in your region\" or the served app (countryCode); api.x.ai/v1/realtime 403 with the same text (refusal branch unverified), 401 with cf-ray means not refused",
        verification: Verification::Partial,
        verified_at: "2026-12-16",
        lists: &[],
        refusal: &["not available in your region"],
        fingerprints: &[
            TRACE_GROK,
            Fingerprint {
                label: "front page carries countryCode",
                side: Side::Allowed,
                noise: &[],
                opposite: &[&[Cond::Body("not available in your region")]],
                req: get("https://grok.com/"),
                expect: &[&[Cond::Status(&[200]), Cond::Country(CountryField::Grok)]],
            },
            Fingerprint {
                label: "realtime endpoint: 200 or 401 from xAI's edge (cf-ray)",
                side: Side::Allowed,
                noise: &[],
                // xAI's refusal comes from its own edge, as the check reads it.
                opposite: &[&[
                    Cond::Status(&[403]),
                    Cond::Header("cf-ray"),
                    Cond::Body("not available in your region"),
                ]],
                req: get("https://api.x.ai/v1/realtime"),
                // The live check takes a 200 or a 401 from xAI's edge alike.
                expect: &[&[Cond::Status(&[200, 401]), Cond::Header("cf-ray")]],
            },
        ],
    },
    Rule {
        id: "windsurf",
        signal: "windsurf.com redirects refused regions to /restricted; otherwise the site is served (the home page now goes on to devin.ai/desktop)",
        verification: Verification::Partial,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["/restricted"],
        fingerprints: &[Fingerprint {
            label: "site served without /restricted",
            side: Side::Allowed,
            noise: &[],
            // Only Windsurf's own /restricted page, served (2xx); a page off
            // its site or a 404 there is neither side, as the check reads it.
            opposite: &[&[
                Cond::Success,
                Cond::OnSite("windsurf"),
                Cond::WindsurfPage(true),
            ]],
            req: get_follow("https://windsurf.com/"),
            expect: &[&[
                Cond::Status(&[200]),
                Cond::OnSite("windsurf"),
                Cond::WindsurfPage(false),
            ]],
        }],
    },
    Rule {
        id: "cursor",
        signal: "No signed-out region answer (ERROR_UNSUPPORTED_REGION needs a sign-in); AiService/ServerTime proves the backend answers, then the edge loc= against the OpenAI, Anthropic and Gemini API lists",
        verification: Verification::ListOnly,
        verified_at: "2026-12-16",
        lists: &["openai", "anthropic", "gemini_api"],
        refusal: &["ERROR_UNSUPPORTED_REGION"],
        fingerprints: &[
            Fingerprint {
                label: "ServerTime answers with transmitTimestamp",
                side: Side::Allowed,
                noise: &[],
                opposite: &[],
                req: Req {
                    method: Method::Post,
                    url: "https://api2.cursor.sh/aiserver.v1.AiService/ServerTime",
                    follow: false,
                    headers: &[
                        ("content-type", "application/json"),
                        ("connect-protocol-version", "1"),
                        ("x-cursor-client-version", "3.34.23"),
                    ],
                    body: Some("{}"),
                },
                expect: &[&[Cond::Status(&[200]), Cond::Body("transmitTimestamp")]],
            },
            TRACE_NEUTRAL,
        ],
    },
    Rule {
        id: "netflix",
        signal: "Title pages' `isAvailable` (\"Oh no!\" counts only with `isAvailable:false`): one original and two licensed titles tell full catalogue from originals only",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["Oh no!", "\"isAvailable\":false"],
        fingerprints: &[NETFLIX_ORIGINAL, NETFLIX_LICENSED_A, NETFLIX_LICENSED_B],
    },
    Rule {
        id: "disney",
        signal: "bamgrid registerDevice: `inSupportedLocation` and `location.countryCode`; `forbidden-location` is a refusal",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["forbidden-location", "Forbidden location"],
        fingerprints: &[Fingerprint {
            label: "registerDevice answers with a session in a supported location",
            side: Side::Allowed,
            noise: &[&[Cond::GraphqlRequestError]],
            // The check reads both as a refusal: the runner is not on the
            // allowed side, so neither can confirm the rule.
            opposite: &[
                &[Cond::DisneyForbidden],
                &[Cond::Success, Cond::DisneySupported(false)],
            ],
            req: Req {
                method: Method::Post,
                url: "https://disney.api.edge.bamgrid.com/graph/v1/device/graphql",
                follow: false,
                headers: &[
                    ("authorization", crate::streaming::DISNEY_AUTH),
                    ("content-type", "application/json"),
                ],
                body: Some(crate::streaming::DISNEY_QUERY),
            },
            // Only the shape the check reads as available: a session in a
            // supported location. Any other GraphQL error is a changed
            // answer, not a match.
            expect: &[&[Cond::Success, Cond::DisneySupported(true)]],
        }],
    },
    Rule {
        id: "youtube_premium",
        signal: "youtube.com/premium: \"Premium is not available in your country\" or the purchase button, with INNERTUBE_CONTEXT_GL against the Premium list",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &["youtube_premium"],
        refusal: &["Premium is not available in your country"],
        fingerprints: &[Fingerprint {
            label: "premium page carries the purchase button, or a non-US INNERTUBE_CONTEXT_GL",
            side: Side::Allowed,
            noise: &[],
            // The refusal page carries a GL too (US by fallback): the check
            // reads the refusal first.
            opposite: &[&[Cond::Body("Premium is not available in your country")]],
            req: Req {
                method: Method::Get,
                url: "https://www.youtube.com/premium",
                follow: true,
                headers: &[("cookie", "SOCS=CAI")],
                body: None,
            },
            // What the check reads as an answer: the purchase button, or a
            // GL other than US (US is also YouTube's fallback, so the check
            // never reads it against the list on its own).
            expect: &[
                &[
                    Cond::Status(&[200]),
                    Cond::OnSite("youtube_premium"),
                    Cond::Body("premiumPurchaseButtonRenderer"),
                ],
                &[
                    Cond::Status(&[200]),
                    Cond::OnSite("youtube_premium"),
                    Cond::CountryOtherThan(CountryField::YoutubeGl, "US"),
                ],
            ],
        }],
    },
    Rule {
        id: "prime_video",
        signal: "primevideo.com `currentTerritory`; `isServiceRestricted:true` or a /servicerestricted redirect is a refusal",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["\"isServiceRestricted\":true", "/servicerestricted"],
        fingerprints: &[Fingerprint {
            label: "home page carries currentTerritory",
            side: Side::Allowed,
            noise: &[],
            opposite: &[
                &[
                    Cond::Success,
                    Cond::OnSite("prime_video"),
                    Cond::PrimeRestrictedRoute(true),
                ],
                &[Cond::OnSite("prime_video"), Cond::PrimeServiceRestricted(true)],
            ],
            req: get_follow("https://www.primevideo.com/"),
            expect: &[&[
                Cond::Status(&[200]),
                Cond::OnSite("prime_video"),
                Cond::Country(CountryField::PrimeTerritory),
                Cond::PrimeRestrictedRoute(false),
                Cond::PrimeServiceRestricted(false),
            ]],
        }],
    },
    Rule {
        id: "tiktok",
        signal: "passport/web/store_region `data.store_region`; a redirect to the regional /about page means TikTok left the market",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["/about", "store_region\":\"cn"],
        fingerprints: &[Fingerprint {
            label: "store_region in the passport answer",
            side: Side::Allowed,
            noise: &[],
            // TikTok left the market (the regional /about redirect), or the
            // answer is Douyin's mainland store: both read as refusals.
            opposite: &[
                &[Cond::TiktokMarketExit],
                &[Cond::Status(&[200]), Cond::TiktokRegion("CN")],
            ],
            req: Req {
                method: Method::Post,
                url: "https://www.tiktok.com/passport/web/store_region/",
                follow: false,
                headers: &[],
                body: None,
            },
            expect: &[&[Cond::Status(&[200]), Cond::Country(CountryField::Tiktok)]],
        }],
    },
    Rule {
        id: "bbc_iplayer",
        signal: "mediaselector `result` (geolocation) for BBC One; a media list means UK",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["\"result\":\"geolocation\""],
        fingerprints: &[Fingerprint {
            label: "refusal shape outside the UK (result=geolocation)",
            side: Side::Refused,
            // The selection error the check reads as undetermined says
            // nothing about the region.
            noise: &[&[Cond::Status(&[200]), Cond::BbcResult("selectionunavailable")]],
            // A runner whose trace leaves from the US while the BBC request is
            // routed elsewhere gets the media list (seen 2026-12-19 through a
            // US exit): the allowed answer, so this shape cannot be judged.
            opposite: &[&[Cond::Status(&[200]), Cond::BbcMedia]],
            req: get("https://open.live.bbc.co.uk/mediaselector/6/select/version/2.0/mediaset/pc/vpid/bbc_one_london/format/json/jsfunc/JS_callbacks0"),
            expect: &[&[Cond::Status(&[200]), Cond::BbcResult("geolocation")]],
        }],
    },
    Rule {
        id: "abema",
        signal: "api.abema.io/v1/ip/check `isoCountryCode` (JP full, else overseas catalogue); 403 `message` anonymous_ip (or one naming the region) is a refusal",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["anonymous_ip"],
        fingerprints: &[Fingerprint {
            // Data-centre runners (GitHub's included) get the anonymous_ip
            // answer instead of a country: both are shapes the check reads.
            label: "ip/check answers isoCountryCode, or anonymous_ip to a data-centre runner",
            side: Side::Allowed,
            noise: &[&[Cond::Status(&[400, 401, 403]), Cond::AbemaRequestError]],
            opposite: &[],
            req: get("https://api.abema.io/v1/ip/check?device=android"),
            expect: &[
                &[Cond::Status(&[200]), Cond::AbemaCountry],
                &[Cond::Status(&[403]), Cond::AbemaRefusal],
            ],
        }],
    },
    Rule {
        id: "bilibili_hmt",
        signal: "pgc playurl `code` for a Hong Kong/Macau/Taiwan title: 0 allowed, -10403 refused",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["-10403"],
        fingerprints: &[Fingerprint {
            label: "refusal shape outside HK/MO/TW (code -10403)",
            side: Side::Refused,
            noise: &[],
            opposite: BILIBILI_ALLOWED,
            req: get("https://api.bilibili.com/pgc/player/web/playurl?avid=18281381&cid=29892777&qn=0&type=&otype=json&ep_id=183799&fourk=1&fnver=0&fnval=16&module=bangumi"),
            expect: BILIBILI_10403,
        }],
    },
    Rule {
        id: "bilibili_tw",
        signal: "pgc playurl `code` for a Taiwan-only title: 0 allowed, -10403 refused",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["-10403"],
        fingerprints: &[Fingerprint {
            label: "refusal shape outside Taiwan (code -10403)",
            side: Side::Refused,
            noise: &[],
            opposite: BILIBILI_ALLOWED,
            req: get("https://api.bilibili.com/pgc/player/web/playurl?avid=50762638&cid=100279344&qn=0&type=&otype=json&ep_id=268176&fourk=1&fnver=0&fnval=16&module=bangumi"),
            expect: BILIBILI_10403,
        }],
    },
    Rule {
        id: "bahamut",
        signal: "ani.gamer.com.tw token.php after getdeviceid: a region denial (僅提供台灣地區) is a refusal; device verification errors are not",
        verification: Verification::Unverified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["地區"],
        fingerprints: &[Fingerprint {
            label: "getdeviceid returns a deviceid",
            side: Side::Allowed,
            noise: &[],
            opposite: &[],
            req: get("https://ani.gamer.com.tw/ajax/getdeviceid.php"),
            expect: &[&[Cond::Status(&[200]), Cond::BahamutDeviceId]],
        }],
    },
    Rule {
        id: "viu",
        signal: "viu.com redirects unserved regions to /ott/no-service/",
        verification: Verification::Verified,
        verified_at: "2026-12-15",
        lists: &[],
        refusal: &["/ott/no-service/"],
        fingerprints: &[Fingerprint {
            label: "refusal shape outside Viu markets (/ott/no-service/)",
            side: Side::Refused,
            noise: &[],
            opposite: &[],
            req: get_follow("https://www.viu.com/"),
            // The route answers 2xx; a 404 there is undetermined, as the
            // check reads it.
            expect: &[&[
                Cond::Success,
                Cond::OnSite("viu"),
                Cond::ViuMarket("no-service"),
            ]],
        }],
    },
];

/// The rule for a check id.
#[must_use]
pub fn rule(id: &str) -> Option<&'static Rule> {
    RULES.iter().find(|r| r.id == id)
}

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
#[must_use]
pub const fn days_from_civil(year: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Civil date for days since 1970-01-01.
#[must_use]
pub const fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `YYYY-MM-DD` to days since the epoch.
#[must_use]
pub fn parse_date(s: &str) -> Option<i64> {
    // Exactly `YYYY-MM-DD`: a year of any other length (or a sign) is
    // refused before any calendar arithmetic, which it could overflow.
    let b = s.as_bytes();
    if b.len() != 10
        || b.get(4) != Some(&b'-')
        || b.get(7) != Some(&b'-')
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return None;
    }
    let mut it = s.split('-').map(str::parse::<i64>);
    let (y, m, d) = (it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?);
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // A day the month does not have (2026-02-31) does not round-trip.
    let days = days_from_civil(y, m, d);
    (civil_from_days(days) == (y, m, d)).then_some(days)
}

/// Today (UTC) as days since the epoch.
#[must_use]
pub fn today() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs / 86_400).unwrap_or(0)
}

/// `YYYY-MM-DD` for days since the epoch.
#[must_use]
pub fn format_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Days since the rule was confirmed, as of `today`.
#[must_use]
pub fn age_days(rule: &Rule, today: i64) -> Option<i64> {
    parse_date(rule.verified_at).map(|d| today - d)
}

/// A rule not confirmed within [`STALE_AFTER_DAYS`].
#[must_use]
pub fn is_stale(rule: &Rule, today: i64) -> bool {
    age_days(rule, today).is_none_or(|a| a > STALE_AFTER_DAYS)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn every_check_has_one_rule_with_a_fingerprint() {
        let ids: Vec<&str> = crate::catalog().iter().map(|s| s.id).collect();
        for id in &ids {
            let n = RULES.iter().filter(|r| r.id == *id).count();
            assert_eq!(n, 1, "{id}: {n} rules");
        }
        assert_eq!(RULES.len(), ids.len(), "rule without a check");
        for r in RULES {
            assert!(parse_date(r.verified_at).is_some(), "{} date", r.id);
            assert!(!r.fingerprints.is_empty(), "{} has no fingerprint", r.id);
            for l in r.lists {
                assert!(
                    crate::regions::source(l).is_some(),
                    "{}: unknown list {l}",
                    r.id
                );
            }
            for fp in r.fingerprints {
                assert!(!fp.expect.is_empty(), "{}: {}", r.id, fp.label);
                for group in fp.expect {
                    for c in *group {
                        if let Cond::BodyRegex(re) = c {
                            assert!(regex::Regex::new(re).is_ok(), "{}: bad regex {re}", r.id);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(
            parse_date("2026-12-15"),
            Some(days_from_civil(2026, 12, 15))
        );
        assert_eq!(format_date(days_from_civil(2024, 2, 29)), "2024-02-29");
        assert_eq!(civil_from_days(days_from_civil(2000, 3, 1)), (2000, 3, 1));
        assert!(parse_date("2026-13-01").is_none());
        assert!(parse_date("2026-02-31").is_none());
        assert!(parse_date("2025-02-29").is_none());
        assert!(parse_date("2024-02-29").is_some());
        assert!(parse_date("yesterday").is_none());
        assert!(parse_date("9223372036854775807-01-01").is_none());
        assert!(parse_date("-2026-01-01").is_none());
        assert!(parse_date("2026-1-01").is_none());
        let r = rule("chatgpt").unwrap();
        let d = parse_date(r.verified_at).unwrap();
        assert!(!is_stale(r, d + STALE_AFTER_DAYS));
        assert!(is_stale(r, d + STALE_AFTER_DAYS + 1));
    }
}
