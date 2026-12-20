//! Rule drift: notice when a service changes what the checks rely on.
//!
//! Two kinds of drift. Neither changes the repository, and every request
//! but one only reads: the Disney+ fingerprint registers an anonymous
//! device session, as the check does (sent again on a retry; see
//! `DRIFT.md`).
//!
//! 1. **Lists.** Each official supported-region page recorded in
//!    `data/regions.json` is fetched again, its country names are turned
//!    back into codes and compared with the bundled list. A page whose
//!    layout no longer yields a plausible list is reported as such: the
//!    parser, not the list, may need attention.
//! 2. **Rules.** Each rule's fingerprints (`rules::RULES`) are replayed from
//!    the machine running this: the answer shapes a check reads (a field, a
//!    status, a redirect) should still be there. A shape that is gone means
//!    the rule may be out of date. Errors, WAF pages, bot challenges, rate
//!    limits and server errors are *inconclusive*, never drift, the same way
//!    a check never reads them as a region refusal.
//!
//! Refusal wording cannot be confirmed from an allowed region. Fingerprints
//! of the refused side are only replayed from a US exit, where they were
//! recorded (BBC, Bilibili and Viu refuse the US); every other refusal needs
//! a manual check from a refused region. An allowed-side fingerprint that
//! gets the service's recorded refusal instead is skipped, not missing.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::http::Resp;
use crate::rules::{self, Cond, CountryField, Fingerprint, Method, Rule, Side, Verification};
use crate::Probe;

/// Bump when the report's shape changes incompatibly.
pub const SCHEMA: u32 = 1;

/// A parsed list smaller than this share of the bundled one is a parse
/// failure, not a list that lost most of its countries.
const MIN_PARSED_SHARE: (usize, usize) = (6, 10);

/// The exit region the refused-side fingerprints were recorded from.
const REFUSED_SIDE_FROM: &str = "US";

// ------------------------------------------------------------------ lists

/// How a source page is read.
#[derive(Debug, Clone, Copy)]
pub enum Parse {
    /// A list of country names (`<li>`, `<td>` or Markdown bullets). Codes in
    /// `ignore` are handled in code and left out of the comparison; the
    /// wording in `require` (how the page qualifies them) must still be on
    /// the page, or the list counts as changed.
    Names {
        ignore: &'static [&'static str],
        require: &'static [&'static str],
    },
    /// No list on the page, only wording; each phrase must still be there.
    Phrases(&'static [&'static str]),
}

/// How each list in `data/regions.json` is read back from its source.
#[must_use]
pub fn list_parser(list: &str) -> Option<Parse> {
    Some(match list {
        // youtube_premium: entries marked "temporarily unavailable" (Russia)
        // are read as not listed by `parse_names`, so a lifted suspension
        // shows as a change.
        "openai" | "anthropic" | "gemini_api" | "antigravity" | "youtube_premium" => {
            Parse::Names {
                ignore: &[],
                require: &[],
            }
        }
        // Mainland China is listed for Workspace only, handled in `ai::gemini`:
        // the entry's own wording is tracked, so a dropped or widened
        // exception shows as a change instead of being ignored with the code.
        "gemini_web" => Parse::Names {
            ignore: &["CN"],
            require: &["Mainland China (Workspace only)"],
        },
        // The whole clause, availability included: "where Copilot is
        // available" in its place changes it.
        "copilot_microsoft" => Parse::Phrases(&[
            "China (excluding Hong Kong SAR) and embargoed markets, where Copilot is either not available or not supported.",
        ]),
        "github_copilot" => Parse::Phrases(&[
            // The whole sentence up to its period: a country appended after
            // Luhansk changes it.
            "currently include Cuba, Iran, North Korea, Russia, Belarus, and the following regions of Ukraine: Crimea/Sevastopol and the separatist areas of Donetsk and Luhansk.",
        ]),
        _ => return None,
    })
}

/// Spellings the official pages use that `data/names.json` (Google's
/// spellings) does not carry.
const ALIASES: &[(&str, &str)] = &[
    ("aland islands", "AX"),
    ("bolivia", "BO"),
    ("bosnia & herzegovina", "BA"),
    ("brunei", "BN"),
    ("cabo verde", "CV"),
    ("caribbean netherlands", "BQ"),
    ("congo (brazzaville)", "CG"),
    ("congo (drc)", "CD"),
    ("congo, democratic republic of (drc)", "CD"),
    ("democratic republic of the congo", "CD"),
    ("côte d'ivoire", "CI"),
    ("cote d'ivoire", "CI"),
    ("czechia (czech republic)", "CZ"),
    ("eswatini (swaziland)", "SZ"),
    ("falkland islands", "FK"),
    ("falkland islands (islas malvinas)", "FK"),
    ("french guyana", "GF"),
    ("french southern and antarctic lands", "TF"),
    ("heard island", "HM"),
    ("holy see (vatican city)", "VA"),
    ("vatican city", "VA"),
    ("kosovo", "XK"),
    ("kyrgyzstan", "KG"),
    ("laos", "LA"),
    ("micronesia", "FM"),
    ("moldova", "MD"),
    ("north macedonia", "MK"),
    ("palestine", "PS"),
    ("pitcairn islands", "PN"),
    ("russia", "RU"),
    ("saint barthelemy", "BL"),
    ("saint helena", "SH"),
    ("saint martin", "MF"),
    ("saint martin (french part)", "MF"),
    ("sao tome and principe", "ST"),
    ("são tomé and príncipe", "ST"),
    ("sint maarten", "SX"),
    ("south georgia", "GS"),
    ("south korea", "KR"),
    ("svalbard and jan mayen", "SJ"),
    ("taiwan", "TW"),
    ("tanzania", "TZ"),
    ("the bahamas", "BS"),
    ("the gambia", "GM"),
    ("timor-leste", "TL"),
    ("timor-leste (east timor)", "TL"),
    ("türkiye", "TR"),
    ("türkiye (turkey)", "TR"),
    ("turkey", "TR"),
    ("u.s. outlying islands", "UM"),
    ("u.s. virgin islands", "VI"),
    ("ukraine (with certain exceptions)", "UA"),
    ("united kingdom", "GB"),
    ("united states of america", "US"),
    ("vietnam", "VN"),
];

static ALIAS_MAP: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| ALIASES.iter().copied().collect());

static RE_ITEM: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)<(li|td)\b[^>]*>(.*?)</(?:li|td)>").ok());
/// The tags that shape a list: `<ul>`, `<ol>`, `<li>` and their ends.
static RE_LIST_TAG: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)<(/?)(ul|ol|li)\b[^>]*>").ok());
/// Where a table cell starts, and where its content ends: its own `</td>`,
/// or (HTML lets the end tag go unwritten) the next cell, row or table end.
static RE_CELL_START: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)<td\b[^>]*>").ok());
static RE_CELL_END: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)</td\s*>|<t[dh]\b|</?tr\b|</?t(?:body|head|foot)\b|</table\s*>").ok()
});
static RE_TABLE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?is)<table\b.*?</table>").ok());
static RE_BULLET: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*[*-][ \t]+([^\n<>]{2,})$").ok());
static RE_HIDDEN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?is)<!--.*?-->|<script\b[^>]*>.*?</script\s*>|<style\b[^>]*>.*?</style\s*>|<template\b[^>]*>.*?</template\s*>").ok()
});
/// One attribute in a start tag: its name, then an optional value (quoted
/// or bare), so a word inside a quoted value is never read as a name.
static RE_ATTR: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"([^\s"'>/=]+)(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'>]+))?"#).ok());

/// Elements that have no content and no end tag.
const VOID: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Whether a start tag's attributes include `hidden` as an attribute name.
fn has_hidden_attr(attrs: &str) -> bool {
    RE_ATTR.as_ref().is_some_and(|re| {
        re.captures_iter(attrs)
            .filter_map(|c| c.get(1))
            .any(|n| n.as_str().eq_ignore_ascii_case("hidden"))
    })
}

/// One tag of the page, as `drop_hidden` reads it.
struct Tag {
    start: usize,
    end: usize,
    name: String,
    closing: bool,
    hidden: bool,
    self_closed: bool,
}

/// `html` without the elements marked `hidden` (the element and everything
/// in it): what the page does not show is not what it says. A void element
/// loses its tag; one whose end cannot be found (broken markup) loses its
/// tag only. Tags are read once, quoted attribute values included (a `>`
/// inside `title="..."` does not end a tag), and each start tag is paired
/// with its end tag (same name, nesting counted) in one forward pass.
fn drop_hidden(html: &str) -> String {
    let Some(re) = RE_ANY_TAG.as_ref() else {
        return html.to_owned();
    };
    let tags: Vec<Tag> = re
        .captures_iter(html)
        .filter_map(|c| {
            let whole = c.get(0)?;
            let closing = c.get(1).is_some_and(|m| !m.as_str().is_empty());
            let attrs = c.get(3).map_or("", |m| m.as_str());
            Some(Tag {
                start: whole.start(),
                end: whole.end(),
                name: c.get(2)?.as_str().to_ascii_lowercase(),
                closing,
                hidden: !closing && has_hidden_attr(attrs),
                self_closed: attrs.trim_end().ends_with('/'),
            })
        })
        .collect();
    let mut open: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut end_of: HashMap<usize, usize> = HashMap::new();
    for (i, t) in tags.iter().enumerate() {
        if t.closing {
            if let Some(j) = open.get_mut(t.name.as_str()).and_then(Vec::pop) {
                end_of.insert(j, t.end);
            }
        } else if !t.self_closed && !VOID.contains(&t.name.as_str()) {
            open.entry(t.name.as_str()).or_default().push(i);
        }
    }
    let mut out = String::with_capacity(html.len());
    let mut pos = 0;
    for (i, t) in tags.iter().enumerate() {
        if !t.hidden || t.start < pos {
            continue;
        }
        out.push_str(html.get(pos..t.start).unwrap_or_default());
        out.push(' ');
        pos = if VOID.contains(&t.name.as_str()) || t.self_closed {
            t.end
        } else {
            implied_end(html, t.end, &t.name)
                .or_else(|| end_of.get(&i).copied())
                .unwrap_or(t.end)
        };
    }
    out.push_str(html.get(pos..).unwrap_or_default());
    out
}

/// The end of an `li`, `p`, `td`, `th`, `dt` or `dd` opened before `from`:
/// its own end tag, or the start of what closes it implicitly (a sibling, a
/// block that cannot sit in a paragraph, the end of its parent), with lists
/// and tables nested inside it skipped. `None` for other elements, or when
/// nothing closes it.
fn implied_end(html: &str, from: usize, name: &str) -> Option<usize> {
    // (tags that end it before themselves, containers nested inside it)
    let (closers, nests): (&[&str], &[&str]) = match name {
        "li" => (&["li", "/ul", "/ol", "/menu"], &["ul", "ol", "menu"]),
        "dt" | "dd" => (&["dt", "dd", "/dl"], &["dl"]),
        "td" | "th" => (
            &[
                "td", "th", "tr", "/tr", "tbody", "/tbody", "thead", "/thead", "tfoot", "/tfoot",
                "/table",
            ],
            &["table"],
        ),
        "p" => (
            &[
                "p",
                "div",
                "ul",
                "ol",
                "dl",
                "table",
                "section",
                "article",
                "header",
                "footer",
                "nav",
                "aside",
                "blockquote",
                "pre",
                "form",
                "h1",
                "h2",
                "h3",
                "h4",
                "h5",
                "h6",
                "hr",
                "/div",
                "/li",
                "/td",
                "/th",
                "/section",
                "/article",
                "/body",
                "/main",
                "/blockquote",
                "/dd",
            ],
            &[],
        ),
        _ => return None,
    };
    let re = RE_ANY_TAG.as_ref()?;
    let mut nested = 0usize;
    for m in re.captures_iter(html.get(from..)?) {
        let (Some(tag), Some(slash), Some(tag_name)) = (m.get(0), m.get(1), m.get(2)) else {
            continue;
        };
        let closing = !slash.as_str().is_empty();
        let tn = tag_name.as_str().to_ascii_lowercase();
        if nests.contains(&tn.as_str()) {
            if closing && nested > 0 {
                nested -= 1;
                continue;
            }
            if !closing {
                nested += 1;
                continue;
            }
        }
        if nested > 0 {
            continue;
        }
        if closing && tn == name {
            return Some(from + tag.end());
        }
        let key = if closing { format!("/{tn}") } else { tn };
        if closers.contains(&key.as_str()) {
            return Some(from + tag.start());
        }
    }
    None
}

/// A start or end tag: `/`, its name, and its attributes, where a quoted
/// value may hold `>` without ending the tag.
static RE_ANY_TAG: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)<(/?)([a-z][a-z0-9-]*)((?:[^>"']|"[^"]*"|'[^']*')*)>"#).ok()
});

/// Site chrome (navigation, a country or language picker, the footer):
/// a country named there is not the policy's list.
static RE_CHROME: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?is)<nav\b[^>]*>.*?</nav\s*>|<select\b[^>]*>.*?</select\s*>|<footer\b[^>]*>.*?</footer\s*>|<aside\b[^>]*>.*?</aside\s*>").ok()
});
static RE_TAG: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"<[^>]*>").ok());
static RE_PAREN: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s*\([^)]*\)").ok());
static RE_ENTITY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"&(#[xX][0-9a-fA-F]+|#[0-9]+|[a-zA-Z]+);").ok());

/// Text of an HTML fragment: tags dropped, entities decoded, spaces
/// collapsed.
#[must_use]
pub fn text_of(fragment: &str) -> String {
    // Scripts, styles and comments are not what the page says: old wording
    // kept there must not stand in for the visible text.
    let visible = drop_hidden(&match RE_HIDDEN.as_ref() {
        Some(re) => re.replace_all(fragment, " ").into_owned(),
        None => fragment.to_owned(),
    });
    let no_tags = match RE_TAG.as_ref() {
        Some(re) => re.replace_all(&visible, " ").into_owned(),
        None => visible,
    };
    let decoded = match RE_ENTITY.as_ref() {
        Some(re) => re
            .replace_all(&no_tags, |c: &regex::Captures<'_>| {
                let e = c.get(1).map_or("", |m| m.as_str());
                decode_entity(e).map_or_else(|| format!("&{e};"), String::from)
            })
            .into_owned(),
        None => no_tags,
    };
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_entity(e: &str) -> Option<char> {
    if let Some(hex) = e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")) {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(dec) = e.strip_prefix('#') {
        return dec.parse::<u32>().ok().and_then(char::from_u32);
    }
    Some(match e {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" | "rsquo" | "lsquo" => '\'',
        "nbsp" => ' ',
        "aacute" => 'á',
        "atilde" => 'ã',
        "ccedil" => 'ç',
        "eacute" => 'é',
        "iacute" => 'í',
        "ocirc" => 'ô',
        "uuml" => 'ü',
        _ => return None,
    })
}

/// A page's own content as HTML: what is hidden (a comment, script, style,
/// template or an element marked `hidden`) and the site chrome (navigation, pickers, asides, the footer)
/// are dropped, while the visible markup keeps its block boundaries. A list
/// or policy wording quoted only there is not on the page.
fn policy_content(page: &str) -> String {
    let visible = drop_hidden(
        &RE_HIDDEN
            .as_ref()
            .map_or(std::borrow::Cow::Borrowed(page), |re| {
                re.replace_all(page, " ")
            }),
    );
    RE_CHROME.as_ref().map_or_else(
        || visible.clone(),
        |re| re.replace_all(&visible, " ").into_owned(),
    )
}

/// Candidate list entries on a page, one sequence per list block: each
/// `<ul>`/`<ol>` (its `<li>`), each `<table>` (its `<td>`) and each run of
/// Markdown bullets, so a list is judged by its own entries only.
#[must_use]
pub fn extract_items(page: &str) -> Vec<Vec<String>> {
    let content = policy_content(page);
    let page = content.as_str();
    let mut blocks = Vec::new();
    let cells = |html: &str, tag: &str| -> Vec<String> {
        RE_ITEM.as_ref().map_or_else(Vec::new, |re| {
            re.captures_iter(html)
                .filter(|c| {
                    c.get(1)
                        .is_some_and(|m| m.as_str().eq_ignore_ascii_case(tag))
                })
                .map(|c| text_of(c.get(2).map_or("", |m| m.as_str())))
                .collect()
        })
    };
    let lists = list_blocks(page);
    if lists.is_empty() {
        // Items with no list around them: the page's items in order.
        blocks.push(cells(page, "li"));
    }
    blocks.extend(lists);
    if let Some(re) = RE_TABLE.as_ref() {
        blocks.extend(re.find_iter(page).map(|t| table_cells(t.as_str())));
    }
    let mut run: Vec<String> = Vec::new();
    for line in page.lines() {
        let bullet = RE_BULLET
            .as_ref()
            .and_then(|re| re.captures(line))
            .and_then(|c| c.get(1).map(|m| text_of(m.as_str())));
        match bullet {
            Some(b) => run.push(b),
            None if line.trim().is_empty() => {}
            None => {
                if !run.is_empty() {
                    blocks.push(std::mem::take(&mut run));
                }
            }
        }
    }
    if !run.is_empty() {
        blocks.push(run);
    }
    blocks.retain(|b| !b.is_empty());
    blocks
}

/// The text of each `<td>` in a table, closed or not.
fn table_cells(table: &str) -> Vec<String> {
    let (Some(start), Some(end)) = (RE_CELL_START.as_ref(), RE_CELL_END.as_ref()) else {
        return Vec::new();
    };
    start
        .find_iter(table)
        .map(|open| {
            let rest = table.get(open.end()..).unwrap_or_default();
            let len = end.find(rest).map_or(rest.len(), |m| m.start());
            text_of(rest.get(..len).unwrap_or_default())
        })
        .collect()
}

/// The entries of every `<ul>`/`<ol>` on the page, one block per list, nested
/// lists included as blocks of their own. An entry is the text of its `<li>`
/// without the lists nested in it, so an outer list is never cut at an inner
/// list's end and an inner list's countries are not glued to the outer entry.
/// An outermost list with lists nested in it is also one block with all of
/// their entries: a list grouped by region is one list.
fn list_blocks(page: &str) -> Vec<Vec<String>> {
    struct Open {
        items: Vec<String>,
        /// The open `<li>`'s own text (HTML), if one is open.
        item: Option<String>,
        /// Entries of the lists nested in this one, at any depth.
        nested: Vec<String>,
    }
    let Some(re) = RE_LIST_TAG.as_ref() else {
        return Vec::new();
    };
    let mut stack: Vec<Open> = Vec::new();
    let mut done = Vec::new();
    let mut last = 0;
    let close_item = |open: &mut Open| {
        if let Some(html) = open.item.take() {
            open.items.push(text_of(&html));
        }
    };
    // A list is done: its own block, and its entries handed to the list it
    // sits in (or, outermost, one block with everything nested in it).
    let finish = |mut open: Open, stack: &mut Vec<Open>, done: &mut Vec<Vec<String>>| {
        close_item(&mut open);
        let mut all = open.items.clone();
        all.append(&mut open.nested);
        done.push(open.items);
        match stack.last_mut() {
            Some(parent) => parent.nested.extend(all),
            None if all.len() > done.last().map_or(0, Vec::len) => done.push(all),
            None => {}
        }
    };
    for tag in re.captures_iter(page) {
        let (Some(whole), Some(name)) = (tag.get(0), tag.get(2)) else {
            continue;
        };
        if let Some(open) = stack.last_mut() {
            if let Some(item) = open.item.as_mut() {
                item.push_str(page.get(last..whole.start()).unwrap_or_default());
            }
        }
        last = whole.end();
        let closing = tag.get(1).is_some_and(|m| !m.as_str().is_empty());
        let is_li = name.as_str().eq_ignore_ascii_case("li");
        match (closing, is_li) {
            (false, false) => stack.push(Open {
                items: Vec::new(),
                item: None,
                nested: Vec::new(),
            }),
            (true, false) => {
                if let Some(open) = stack.pop() {
                    finish(open, &mut stack, &mut done);
                }
            }
            (false, true) => {
                if let Some(open) = stack.last_mut() {
                    // An unclosed `<li>` ends where the next one starts.
                    close_item(open);
                    open.item = Some(String::new());
                }
            }
            (true, true) => {
                if let Some(open) = stack.last_mut() {
                    close_item(open);
                }
            }
        }
    }
    // Lists the page never closed (cut, or broken markup) still count.
    while let Some(mut open) = stack.pop() {
        if let Some(item) = open.item.as_mut() {
            item.push_str(page.get(last..).unwrap_or_default());
            last = page.len();
        }
        finish(open, &mut stack, &mut done);
    }
    done
}

/// The ISO code for a country name as an official page writes it.
#[must_use]
pub fn code_for(name: &str) -> Option<String> {
    let n = name
        .trim()
        .trim_end_matches(['*', '†', '¹', '²', '³'])
        .trim()
        .replace(['\u{2019}', '\u{2018}'], "'")
        .to_lowercase();
    if n.is_empty() || n.len() > 80 {
        return None;
    }
    let lookup = |s: &str| {
        ALIAS_MAP
            .get(s)
            .map(|c| (*c).to_owned())
            .or_else(|| crate::regions::name_to_2(s))
    };
    lookup(&n)
        .or_else(|| {
            let stripped = RE_PAREN
                .as_ref()
                .map_or_else(|| n.clone(), |re| re.replace_all(&n, "").trim().to_owned());
            if stripped == n {
                None
            } else {
                lookup(&stripped)
            }
        })
        // "South Korea - Paid memberships only": a qualifier after a dash.
        .or_else(|| {
            n.split_once(" - ")
                .and_then(|(head, _)| lookup(head.trim()))
        })
}

/// Codes read from a page, and the entries of its country lists that match
/// none (a renamed or newly added country, or a parser gap), wherever they
/// sit in the list: first, last or several in a row.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub codes: BTreeSet<String>,
    pub unrecognised: Vec<String>,
    /// The codes of each country block, in page order: which list a code
    /// came from decides whether it can be proposed.
    pub blocks: Vec<BTreeSet<String>>,
}

/// Words that mark a listed country as not offered now.
const SUSPENDED: [&str; 4] = [
    "temporarily unavailable",
    "suspended",
    "paused",
    "no longer available",
];

/// Words that say a suspension has ended: the country is offered again.
const LIFTED: [&str; 5] = [
    "no longer suspended",
    "no longer paused",
    "no longer temporarily unavailable",
    "suspension lifted",
    "suspension has been lifted",
];

/// Whether an entry of a country list says the country is not offered now.
/// A lifted suspension ("no longer suspended") is read before the markers,
/// which it contains.
fn is_suspended(entry: &str) -> bool {
    let mut e = entry.to_lowercase();
    for w in LIFTED {
        e = e.replace(w, " ");
    }
    SUSPENDED.iter().any(|w| e.contains(w))
}

/// How an unread entry is shown in the report (long ones are cut).
fn shown(name: &str) -> String {
    let mut s: String = name.chars().take(80).collect();
    if s.len() < name.len() {
        s.push('…');
    }
    s
}

#[must_use]
pub fn parse_names(page: &str) -> Parsed {
    let mut out = Parsed::default();
    for items in extract_items(page) {
        // A country the page lists as suspended is not offered there now: it
        // reads as not listed, and stops being an unknown entry.
        let seq: Vec<String> = items
            .into_iter()
            .map(|s| if is_suspended(&s) { String::new() } else { s })
            .collect();
        let codes: Vec<Option<String>> = seq.iter().map(|s| code_for(s)).collect();
        // A block with no country in it (navigation, a footer) is not a
        // country list; in one that has any, every entry is meant as one.
        if codes.iter().all(Option::is_none) {
            continue;
        }
        let mut block = BTreeSet::new();
        for (name, code) in seq.iter().zip(codes) {
            match code {
                Some(c) => {
                    out.codes.insert(c.clone());
                    block.insert(c);
                }
                // However long, an entry of a country list that names no
                // country may still be one (with a qualifier): it blocks a
                // patch rather than reading as a removal.
                None if !name.is_empty() => out.unrecognised.push(shown(name)),
                None => {}
            }
        }
        out.blocks.push(block);
    }
    out.unrecognised.sort();
    out.unrecognised.dedup();
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ListStatus {
    /// Same codes as the bundled list.
    Unchanged,
    /// Countries were added or removed.
    Changed,
    /// Same codes, but some entries could not be read as a country.
    Review,
    /// The page no longer yields a plausible list (layout change, moved).
    ParseFailed,
    /// The page could not be read (network, WAF, challenge, server error).
    Inconclusive,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListReport {
    pub list: String,
    pub source: String,
    pub status: ListStatus,
    pub bundled: usize,
    /// Countries read from the page (0 for a list checked by its wording).
    pub parsed: usize,
    /// For a list checked by its wording: the phrases still on the page and
    /// how many there are.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phrases: Option<[usize; 2]>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub unrecognised: Vec<String>,
    pub detail: Option<String>,
    /// The page's codes (with ignored codes kept as bundled), for a patch.
    #[serde(skip)]
    pub proposed: Option<BTreeSet<String>>,
}

impl ListReport {
    fn new(list: &str, source: &str, bundled: usize) -> Self {
        Self {
            list: list.to_owned(),
            source: source.to_owned(),
            status: ListStatus::Inconclusive,
            bundled,
            parsed: 0,
            phrases: None,
            added: Vec::new(),
            removed: Vec::new(),
            unrecognised: Vec::new(),
            detail: None,
            proposed: None,
        }
    }
}

/// The entries of the block that is the policy list: the one with the most
/// entries naming a bundled country. Empty when no block names one.
fn policy_block(blocks: Vec<Vec<String>>, bundled: &BTreeSet<String>) -> Vec<String> {
    blocks
        .into_iter()
        .map(|b| {
            let hits = b
                .iter()
                .filter(|e| code_for(e).is_some_and(|c| bundled.contains(&c)))
                .count();
            (hits, b)
        })
        .filter(|(hits, _)| *hits > 0)
        .max_by_key(|(hits, _)| *hits)
        .map(|(_, b)| b)
        .unwrap_or_default()
}

/// Compare one source page with the bundled list. Pure: the tests feed it
/// saved pages.
#[must_use]
pub fn compare_list(
    list: &str,
    source: &str,
    bundled: &BTreeSet<String>,
    page: &str,
) -> ListReport {
    let mut rep = ListReport::new(list, source, bundled.len());
    match list_parser(list) {
        None => {
            rep.detail = Some("no parser for this list".to_owned());
        }
        Some(Parse::Phrases(phrases)) => {
            // The wording is read from the page's own content: an aside or
            // footer still quoting the old wording does not keep it.
            let text = text_of(&policy_content(page));
            let missing: Vec<String> = phrases
                .iter()
                .filter(|p| !text.contains(**p))
                .map(|p| (*p).to_owned())
                .collect();
            rep.phrases = Some([phrases.len() - missing.len(), phrases.len()]);
            if missing.is_empty() {
                rep.status = ListStatus::Unchanged;
            } else {
                rep.status = ListStatus::Changed;
                rep.detail = Some(format!(
                    "wording no longer on the page: {}",
                    missing.join(" | ")
                ));
            }
        }
        Some(Parse::Names { ignore, require }) => {
            // The qualifier is read from the policy list's own entries: the
            // same words quoted in a changelog paragraph, or in another list
            // on the page, do not prove the current entry still carries them.
            let entries: Vec<String> = if require.is_empty() {
                Vec::new()
            } else {
                policy_block(extract_items(page), bundled)
            };
            // A required entry that now says it is suspended no longer holds.
            let mut missing: Vec<&str> = require
                .iter()
                .copied()
                .filter(|p| !entries.iter().any(|e| e.contains(p) && !is_suspended(e)))
                .collect();
            // A list read as also covering territories relies on the page's
            // own sentence saying so (`regions::TERRITORY_CLAUSES`).
            if let Some((_, clause)) = crate::regions::TERRITORY_CLAUSES
                .iter()
                .find(|(name, _)| *name == list)
            {
                if !text_of(&policy_content(page)).contains(clause) {
                    missing.push(clause);
                }
            }
            let parsed = parse_names(page);
            let ignored: HashSet<&str> = ignore.iter().copied().collect();
            let got: BTreeSet<String> = parsed
                .codes
                .into_iter()
                .filter(|c| !ignored.contains(c.as_str()))
                .collect();
            let want: BTreeSet<String> = bundled
                .iter()
                .filter(|c| !ignored.contains(c.as_str()))
                .cloned()
                .collect();
            // The policy list is the blocks that list at least three bundled
            // countries (all of them, for a shorter list). A country is only
            // still listed when one of those blocks names it: a separate list
            // on the page (an example, related links) naming it does not show
            // the policy kept it.
            let floor = want.len().min(3);
            let anchored: BTreeSet<String> = parsed
                .blocks
                .iter()
                .filter(|b| b.iter().filter(|c| want.contains(*c)).count() >= floor)
                .flatten()
                .filter(|c| !ignored.contains(c.as_str()))
                .cloned()
                .collect();
            rep.parsed = anchored.len();
            rep.unrecognised = parsed.unrecognised;
            if anchored.len() * MIN_PARSED_SHARE.1 < want.len() * MIN_PARSED_SHARE.0 {
                rep.status = ListStatus::ParseFailed;
                rep.detail = Some(format!(
                    "read {} countries where {} are bundled: the page layout may have changed or the list is rendered by script",
                    anchored.len(),
                    want.len()
                ));
                return rep;
            }
            // Any country on the page that is not bundled is reported, so a
            // new one in a list of its own is still seen; only the policy
            // blocks can keep a bundled country.
            rep.added = got.difference(&want).cloned().collect();
            rep.removed = want.difference(&anchored).cloned().collect();
            let elsewhere: Vec<&str> = rep
                .removed
                .iter()
                .filter(|c| got.contains(*c))
                .map(String::as_str)
                .collect();
            if !elsewhere.is_empty() {
                rep.detail = Some(format!(
                    "{} named only in a separate list on the page, not in the policy list; confirm whether the policy still includes it",
                    elsewhere.join(", ")
                ));
            }
            rep.status = if !rep.added.is_empty() || !rep.removed.is_empty() {
                // A patch is only proposed when every entry was read: with an
                // unread entry the page may still list a country the parser
                // missed, and the patch would delete it.
                if rep.unrecognised.is_empty() {
                    // A patch only adds. A country the parser did not find
                    // may still be on the page in a block it cannot tell
                    // from navigation (an entry spelled in a way it does
                    // not read, alone in its own list): a removal is
                    // reported for someone to confirm on the page, never
                    // written into the patch.
                    let mut proposed = got;
                    proposed.extend(rep.removed.iter().cloned());
                    proposed.extend(
                        bundled
                            .iter()
                            .filter(|c| ignored.contains(c.as_str()))
                            .cloned(),
                    );
                    // An addition is only proposed from a block that is
                    // itself part of the policy list: one that lists at least
                    // three bundled countries (all of them, for a shorter
                    // list). A list elsewhere that happens to share a country
                    // (related links, an example naming Japan and Russia) is
                    // not shown to be the policy.
                    let loose: Vec<&str> = rep
                        .added
                        .iter()
                        .filter(|c| !anchored.contains(*c))
                        .map(String::as_str)
                        .collect();
                    if !loose.is_empty() {
                        let note = format!(
                            "no patch proposed: {} found only in a separate list on the page; confirm it is part of the policy",
                            loose.join(", ")
                        );
                        rep.detail = Some(match rep.detail.take() {
                            Some(d) => format!("{d}; {note}"),
                            None => note,
                        });
                    } else if !rep.added.is_empty() {
                        rep.proposed = Some(proposed);
                    }
                    if !rep.removed.is_empty() {
                        let note = if rep.proposed.is_some() {
                            "the patch keeps the removed countries: confirm on the page that they are gone"
                        } else {
                            "confirm on the page that the removed countries are gone"
                        };
                        rep.detail = Some(match rep.detail.take() {
                            Some(d) => format!("{d}; {note}"),
                            None => note.to_owned(),
                        });
                    }
                } else {
                    let note = "no patch proposed: some entries could not be read as a country";
                    rep.detail = Some(match rep.detail.take() {
                        Some(d) => format!("{d}; {note}"),
                        None => note.to_owned(),
                    });
                }
                ListStatus::Changed
            } else if rep.unrecognised.is_empty() {
                ListStatus::Unchanged
            } else {
                ListStatus::Review
            };
            if !missing.is_empty() {
                // The exception handled in code is worded differently now:
                // someone has to read it; no patch covers it.
                rep.status = ListStatus::Changed;
                let note = format!("wording no longer on the page: {}", missing.join(" | "));
                rep.detail = Some(match rep.detail.take() {
                    Some(d) => format!("{d}; {note}"),
                    None => note,
                });
            }
        }
    }
    rep
}

/// The bundled lists: `(name, source, codes)`, allow-lists then exclusions.
#[must_use]
pub fn bundled_lists() -> Vec<(String, String, BTreeSet<String>)> {
    crate::regions::bundled()
}

const REGIONS_JSON: &str = include_str!("../data/regions.json");

async fn check_list(
    probe: &Probe,
    list: &str,
    source: &str,
    bundled: &BTreeSet<String>,
) -> ListReport {
    let resp = match probe.get_follow(source).await {
        Ok(r) => r,
        Err(e) => {
            let mut rep = ListReport::new(list, source, bundled.len());
            rep.detail = Some(e);
            return rep;
        }
    };
    if let Some(why) = inconclusive(&resp) {
        let mut rep = ListReport::new(list, source, bundled.len());
        rep.detail = Some(why);
        return rep;
    }
    if resp.truncated {
        // A cut answer is read as nothing, whatever its status: a cut 404
        // is no proof the page is gone. Countries past the cut would read
        // as removed, and a list that looks complete may go on past it.
        let mut rep = ListReport::new(list, source, bundled.len());
        rep.detail = Some("the page was cut at the size cap".to_owned());
        return rep;
    }
    if !lands_on_policy(list, source, &resp.url) {
        // Whatever an unknown page says proves nothing either way: a page
        // that happens to list the same countries or quote the same wording
        // would clear a tracked change, one with more would propose them,
        // and its 404 is not the policy's.
        let mut rep = ListReport::new(list, source, bundled.len());
        rep.status = ListStatus::Inconclusive;
        rep.detail = Some(format!(
            "redirected to {}, which is not a known home of this policy: confirm the page and update the source",
            crate::http::location_path(&resp.url)
        ));
        return rep;
    }
    if resp.status != 200 {
        let mut rep = ListReport::new(list, source, bundled.len());
        rep.status = if matches!(resp.status, 404 | 410) {
            ListStatus::ParseFailed
        } else {
            ListStatus::Inconclusive
        };
        // The query and fragment stay out of the report, as they do for a
        // replayed redirect.
        rep.detail = Some(format!(
            "HTTP {} from {}",
            resp.status,
            crate::http::location_path(&resp.url)
        ));
        return rep;
    }
    compare_list(list, source, bundled, &resp.body)
}

/// Where a list's source URL is known to redirect now (checked by hand on
/// 2026-12-18): landing there still reads the policy.
const POLICY_MOVES: &[(&str, &str)] = &[
    (
        "copilot_microsoft",
        "https://support.microsoft.com/en-us/microsoft-365-copilot/supported-languages-for-microsoft-365-copilot",
    ),
    (
        "gemini_api",
        "https://aistudio.google.com/docs/available-regions",
    ),
    (
        "openai",
        "https://developers.openai.com/api/docs/supported-countries",
    ),
    (
        "anthropic",
        "https://www.anthropic.com/legal/supported-regions",
    ),
];

/// Whether a followed request for `list` ended on its policy page: the
/// source itself, or a move recorded in `POLICY_MOVES`.
fn lands_on_policy(list: &str, source: &str, landed: &str) -> bool {
    !moved(source, landed)
        || POLICY_MOVES
            .iter()
            .any(|(l, to)| *l == list && !moved(to, landed))
}

/// Whether a followed request ended on another page than `source` (another
/// scheme, host, port or path; case, a trailing slash and the query do not
/// count).
fn moved(source: &str, landed: &str) -> bool {
    let key = |raw: &str| {
        reqwest::Url::parse(raw).ok().map(|url| {
            (
                url.scheme().to_owned(),
                url.host_str().unwrap_or_default().to_ascii_lowercase(),
                url.port_or_known_default(),
                url.path().trim_end_matches('/').to_ascii_lowercase(),
            )
        })
    };
    key(source) != key(landed)
}

/// `data/regions.json` with every changed list replaced by what its source
/// says now, for a reviewer to apply. `None` when nothing changed.
#[must_use]
pub fn regions_patch(lists: &[ListReport], today: &str) -> Option<String> {
    let changed: Vec<&ListReport> = lists.iter().filter(|l| l.proposed.is_some()).collect();
    if changed.is_empty() {
        return None;
    }
    let mut doc: serde_json::Value = serde_json::from_str(REGIONS_JSON).ok()?;
    for l in changed {
        let codes: Vec<serde_json::Value> = l
            .proposed
            .iter()
            .flatten()
            .map(|c| serde_json::Value::String(c.clone()))
            .collect();
        for section in ["lists", "excluded"] {
            if let Some(entry) = doc.get_mut(section).and_then(|s| s.get_mut(&l.list)) {
                if let Some(slot) = entry.get_mut("iso2") {
                    *slot = serde_json::Value::Array(codes.clone());
                }
            }
        }
    }
    if let Some(slot) = doc.get_mut("fetched_at") {
        *slot = serde_json::Value::String(today.to_owned());
    }
    serde_json::to_string_pretty(&doc).ok().map(|s| s + "\n")
}

// ------------------------------------------------------------------ rules

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FpStatus {
    /// The expected answer shape is there.
    Ok,
    /// The service answered normally, without the expected shape.
    Missing,
    /// No usable answer: network error, WAF, challenge, rate limit, 5xx.
    Inconclusive,
    /// Not replayed from this runner (refused side outside the US).
    Skipped,
}

impl FpStatus {
    /// The status as the report words it (its serialized name).
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::Inconclusive => "inconclusive",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FpReport {
    pub label: &'static str,
    pub side: Side,
    pub request: String,
    pub status: FpStatus,
    pub observed: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleStatus {
    /// Every replayed fingerprint still holds.
    Ok,
    /// A fingerprint no longer holds: the rule may be out of date.
    Stale,
    /// Nothing conclusive could be replayed from this runner.
    Inconclusive,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleReport {
    pub id: &'static str,
    pub verification: Verification,
    pub verified_at: &'static str,
    pub age_days: Option<i64>,
    /// Not confirmed within `rules::STALE_AFTER_DAYS`.
    pub overdue: bool,
    pub status: RuleStatus,
    pub fingerprints: Vec<FpReport>,
}

/// Why a response says nothing about the rule, if it does not.
fn inconclusive(resp: &Resp) -> Option<String> {
    if resp.is_waf_block() {
        return Some(format!("{} WAF or bot challenge", resp.status));
    }
    if resp.status == 429 {
        return Some("429 rate limited".to_owned());
    }
    if resp.status == 408 {
        return Some("408 request timeout".to_owned());
    }
    if resp.status >= 500 {
        return Some(format!("{} server error", resp.status));
    }
    if resp.is_google_sorry() {
        return Some("Google unusual-traffic page".to_owned());
    }
    None
}

fn holds(c: &Cond, resp: &Resp) -> bool {
    match *c {
        Cond::Status(list) => list.contains(&resp.status),
        Cond::Body(text) => resp.body.contains(text),
        Cond::BodyLacks(text) => !resp.body.contains(text),
        Cond::BodyRegex(re) => Regex::new(re).is_ok_and(|rx| rx.is_match(&resp.body)),
        Cond::Header(name) => resp.header(name).is_some(),
        Cond::HeaderHas(name, text) => resp.header(name).is_some_and(|v| v.contains(text)),
        Cond::UrlHas(text) => resp.url.contains(text),
        Cond::UrlLacks(text) => !resp.url.contains(text),
        Cond::HeaderLacks(name, text) => !resp.header(name).is_some_and(|v| v.contains(text)),
        Cond::NetflixOwnFlag(id) => crate::streaming::own_availability(&resp.body, id).is_some(),
        Cond::ViuMarket(seg) => crate::streaming::viu_market(&resp.url).as_deref() == Some(seg),
        Cond::DisneySupported(value) => {
            crate::streaming::disney_supported(resp.json().as_ref()) == Some(value)
        }
        Cond::ClaudeOwnRedirect => {
            !(300..400).contains(&resp.status) || crate::ai::is_claude_own_redirect(resp.location())
        }
        Cond::Success => (200..300).contains(&resp.status),
        Cond::Redirect => (300..400).contains(&resp.status),
        Cond::StatusBelow400 => resp.status < 400,
        Cond::ChatgptCountry => crate::ai::chatgpt_country(&resp.body).is_some(),
        Cond::CopilotRegion => crate::ai::copilot_region(resp).is_some(),
        Cond::AbemaCountry => crate::streaming::abema_country(resp.json().as_ref()).is_some(),
        Cond::ClaudeCodeDownload => crate::ai::is_claude_code_download(resp.redirect_location()),
        Cond::Country(field) => country_of(field, resp).is_some(),
        Cond::CountryOtherThan(field, code) => country_of(field, resp).is_some_and(|c| c != code),
        Cond::OnSite(service) => crate::on_service_site(service, &resp.url),
        Cond::WindsurfPage(restricted) => crate::ai::windsurf_page(&resp.url) == Some(restricted),
        Cond::ChatgptUnsupportedRedirect => {
            crate::ai::is_chatgpt_unsupported_redirect(resp.redirect_location())
        }
        Cond::TiktokMarketExit => crate::streaming::is_tiktok_market_exit(resp),
        Cond::TiktokRegion(code) => {
            crate::streaming::tiktok_region(resp.json().as_ref()).as_deref() == Some(code)
        }
        Cond::ClaudeUnavailableRedirect => {
            crate::ai::is_claude_unavailable_redirect(resp.redirect_location())
        }
        Cond::NotClaudeUnavailableRedirect => {
            !crate::ai::is_claude_unavailable_redirect(resp.redirect_location())
        }
        Cond::PrimeRestrictedRoute(on) => {
            crate::streaming::is_prime_restricted_route(&resp.url) == on
        }
        Cond::BilibiliCode(code) => {
            crate::streaming::bilibili_code(resp.json().as_ref()) == Some(code)
        }
        Cond::BbcResult(value) => {
            crate::streaming::bbc_result(&resp.body).as_deref() == Some(value)
        }
        Cond::BbcMedia => {
            crate::streaming::bbc_result(&resp.body).is_none()
                && crate::streaming::bbc_has_media(&resp.body)
        }
        Cond::ChatgptIosDatacenter => crate::ai::is_chatgpt_ios_datacenter(resp),
        Cond::AbemaRefusal => crate::streaming::is_abema_refusal(&crate::streaming::abema_message(
            resp.json().as_ref(),
        )),
        Cond::BahamutDeviceId => {
            crate::streaming::bahamut_device_id(resp.json().as_ref()).is_some()
        }
        Cond::DisneyForbidden => crate::streaming::is_disney_forbidden(&resp.body),
        Cond::AnthropicRefusal => crate::ai::is_anthropic_refusal(resp),
        Cond::PrimeServiceRestricted(on) => {
            crate::streaming::prime_service_restricted(&resp.body) == on
        }
        Cond::GraphqlRequestError => graphql_request_error(resp.json().as_ref()),
        Cond::AbemaRequestError => {
            abema_request_error(&crate::streaming::abema_message(resp.json().as_ref()))
        }
    }
}

/// Every error in a GraphQL answer is a request error (validation, parse or
/// bad input, by its `extensions.code` or `classification`), and none is
/// about the location. A location error, or one of unknown shape, is not
/// noise: it has to reach the missing-shape check.
fn graphql_request_error(json: Option<&serde_json::Value>) -> bool {
    const CODES: [&str; 4] = [
        "graphql_validation_failed",
        "graphql_parse_failed",
        "bad_user_input",
        "validationerror",
    ];
    let Some(errors) = json
        .and_then(|j| j.get("errors"))
        .and_then(|e| e.as_array())
        .filter(|e| !e.is_empty())
    else {
        return false;
    };
    errors.iter().all(|e| {
        // The error's words: its message and its extensions. Its
        // `locations` (line and column in the query) and `path` are not
        // about where the caller is.
        let ext = e.get("extensions");
        let text = format!(
            "{} {}",
            e.get("message")
                .map(ToString::to_string)
                .unwrap_or_default(),
            ext.map(ToString::to_string).unwrap_or_default()
        );
        if crate::streaming::is_disney_forbidden(&text)
            || text.to_ascii_lowercase().contains("location")
        {
            return false;
        }
        [
            ext.and_then(|x| x.get("code")),
            ext.and_then(|x| x.get("classification")),
        ]
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .any(|c| CODES.contains(&c.to_ascii_lowercase().as_str()))
    })
}

/// An Abema request error (about the device, or an invalid or missing
/// input), never a refusal.
fn abema_request_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    !m.is_empty()
        && !crate::streaming::is_abema_refusal(message)
        && ["device", "invalid", "required"]
            .iter()
            .any(|w| m.contains(w))
}

/// The country one check's own parser reads from the answer.
fn country_of(field: CountryField, resp: &Resp) -> Option<String> {
    match field {
        CountryField::Trace => crate::http::parse_trace(&resp.body).map(|t| t.loc),
        CountryField::Gemini => crate::ai::gemini_country(&resp.body),
        CountryField::Netflix => crate::streaming::netflix_country(&resp.body),
        CountryField::Grok => crate::ai::grok_country(&resp.body),
        CountryField::YoutubeGl => crate::streaming::youtube_gl(&resp.body),
        CountryField::PrimeTerritory => crate::streaming::prime_territory(&resp.body),
        CountryField::Tiktok => crate::streaming::tiktok_region(resp.json().as_ref()),
    }
}

/// What a replayed answer is recorded as. An answer that issues a device
/// identifier (Bahamut's `getdeviceid`) is recorded by its status and
/// whether it held one, never its body: the report is uploaded.
fn observed(fp: &Fingerprint, resp: &Resp) -> String {
    let issues_id = fp
        .expect
        .iter()
        .flat_map(|g| g.iter())
        .any(|c| matches!(c, Cond::BahamutDeviceId));
    if issues_id {
        let has = crate::streaming::bahamut_device_id(resp.json().as_ref()).is_some();
        return format!(
            "{} deviceid {}",
            resp.status,
            if has { "issued" } else { "absent" }
        );
    }
    // Only an actual redirect sent the client on, and its query and
    // fragment stay out of the report as they do out of the evidence. A
    // redirect's body is left out too: it often repeats the destination
    // whole, query included.
    match resp.redirect_location() {
        Some(l) => format!("{} → {}", resp.status, crate::http::location_path(l)),
        None => resp.short().trim().to_owned(),
    }
}

/// Judge one replayed answer against a fingerprint. Pure.
#[must_use]
pub fn judge(fp: &Fingerprint, answer: &Result<Resp, String>) -> (FpStatus, String) {
    let resp = match answer {
        Ok(r) => r,
        Err(e) => return (FpStatus::Inconclusive, e.clone()),
    };
    let seen = observed(fp, resp);
    // A WAF page, a rate limit or a server error says nothing about the rule,
    // even when its body happens to contain an expected fragment.
    if let Some(why) = inconclusive(resp) {
        return (FpStatus::Inconclusive, why);
    }
    if resp.truncated {
        // What follows the cut is unknown: it may hold the expected shape,
        // or the other side's answer that contradicts a matching prefix.
        return (
            FpStatus::Inconclusive,
            format!("body cut at the size cap: {seen}"),
        );
    }
    // A fingerprint read on the service's own site says nothing when the
    // answer ended elsewhere (a portal, a login wall): that is not the
    // service's answer either way, so it can neither match nor miss.
    let site = fp
        .expect
        .iter()
        .chain(fp.opposite.iter())
        .flat_map(|g| g.iter())
        .find_map(|c| {
            if let Cond::OnSite(service) = c {
                Some(*service)
            } else {
                None
            }
        });
    if let Some(service) = site {
        if !crate::on_service_site(service, &resp.url) {
            return (
                FpStatus::Inconclusive,
                format!("answer ended off the service's site: {seen}"),
            );
        }
    }
    let any = |groups: &[&[Cond]]| groups.iter().any(|g| g.iter().all(|c| holds(c, resp)));
    // The other side's recorded answer first, as the checks read a refusal
    // before any allowed shape: a refusal that also carries an allowed-side
    // field (a country, a status) is still the refusal.
    if any(fp.opposite) {
        // The runner sits on that side, so this fingerprint cannot be judged
        // from here.
        return (FpStatus::Skipped, format!("other side's answer: {seen}"));
    }
    if any(fp.expect) {
        return (FpStatus::Ok, seen);
    }
    if any(fp.noise) {
        return (
            FpStatus::Inconclusive,
            format!("request error, not a region answer: {seen}"),
        );
    }
    (FpStatus::Missing, seen)
}

fn describe(fp: &Fingerprint) -> String {
    let m = match fp.req.method {
        Method::Get => "GET",
        Method::Post => "POST",
    };
    let url = fp.req.url.split('?').next().unwrap_or(fp.req.url);
    format!("{m} {}", url.trim_start_matches("https://"))
}

async fn replay(probe: &Probe, fp: &Fingerprint) -> Result<Resp, String> {
    let client = if fp.req.follow {
        &probe.follow
    } else {
        &probe.plain
    };
    let mut req = match fp.req.method {
        Method::Get => client.get(fp.req.url),
        Method::Post => client.post(fp.req.url),
    };
    for (k, v) in fp.req.headers {
        req = req.header(*k, *v);
    }
    if let Some(body) = fp.req.body {
        req = req.body(body);
    }
    probe.send(req).await
}

/// One fingerprint's status from a first answer and its retry: a match
/// wins, two misses are a miss, anything with an unusable answer stays
/// inconclusive. Pure.
#[must_use]
pub const fn retried(first: FpStatus, again: FpStatus) -> FpStatus {
    match (first, again) {
        (FpStatus::Ok, _) | (_, FpStatus::Ok) => FpStatus::Ok,
        (FpStatus::Missing, FpStatus::Missing) => FpStatus::Missing,
        (FpStatus::Skipped, FpStatus::Skipped) => FpStatus::Skipped,
        _ => FpStatus::Inconclusive,
    }
}

/// What the report shows for a retried shape: the retry's observation, and
/// the first one too when the two attempts disagree, so an inconclusive
/// outcome shows why the miss was not confirmed. Pure.
#[must_use]
pub fn retry_observed(
    first: FpStatus,
    first_seen: &str,
    again: FpStatus,
    again_seen: String,
) -> String {
    if first == again {
        again_seen
    } else {
        format!(
            "first try ({}): {first_seen}; retry ({}): {again_seen}",
            first.as_str(),
            again.as_str()
        )
    }
}

/// Aggregate fingerprint outcomes into a rule status. Pure.
#[must_use]
pub fn rule_status(fps: &[FpReport]) -> RuleStatus {
    if fps.iter().any(|f| f.status == FpStatus::Missing) {
        RuleStatus::Stale
    } else if fps.iter().any(|f| f.status == FpStatus::Ok)
        && fps.iter().all(|f| {
            // A refused-side shape is skipped where it cannot be seen; an
            // allowed-side one skipped means the runner got the refusal, so
            // the allowed shape was not seen at all.
            f.status == FpStatus::Ok || (f.status == FpStatus::Skipped && f.side == Side::Refused)
        })
    {
        RuleStatus::Ok
    } else {
        RuleStatus::Inconclusive
    }
}

async fn check_rule(
    probe: &Probe,
    rule: &'static Rule,
    runner_loc: Option<&str>,
    today: i64,
) -> RuleReport {
    let mut fps = Vec::new();
    for fp in rule.fingerprints {
        let request = describe(fp);
        if fp.side == Side::Refused && runner_loc != Some(REFUSED_SIDE_FROM) {
            fps.push(FpReport {
                label: fp.label,
                side: fp.side,
                request,
                status: FpStatus::Skipped,
                observed: Some(format!(
                    "refused side is replayed from {REFUSED_SIDE_FROM} only; runner is {}",
                    runner_loc.unwrap_or("unknown")
                )),
            });
            continue;
        }
        // A shape can be missing once (a slow or partial answer): only a
        // second miss counts.
        let mut verdict = judge(fp, &replay(probe, fp).await);
        if verdict.0 != FpStatus::Ok {
            let again = judge(fp, &replay(probe, fp).await);
            verdict = (
                retried(verdict.0, again.0),
                retry_observed(verdict.0, &verdict.1, again.0, again.1),
            );
        }
        fps.push(FpReport {
            label: fp.label,
            side: fp.side,
            request,
            status: verdict.0,
            observed: Some(verdict.1),
        });
    }
    RuleReport {
        id: rule.id,
        verification: rule.verification,
        verified_at: rule.verified_at,
        age_days: rules::age_days(rule, today),
        overdue: rules::is_stale(rule, today),
        status: rule_status(&fps),
        fingerprints: fps,
    }
}

// ------------------------------------------------------------------ report

#[derive(Debug, Clone, Serialize)]
pub struct Runner {
    pub ip: String,
    pub loc: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Summary {
    pub lists_changed: usize,
    pub lists_review: usize,
    pub lists_parse_failed: usize,
    pub lists_inconclusive: usize,
    pub rules_stale: usize,
    pub rules_inconclusive: usize,
    pub rules_overdue: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub schema: u32,
    pub generated_at: String,
    pub crate_version: &'static str,
    pub runner: Option<Runner>,
    /// Anything a maintainer should look at.
    pub drift: bool,
    pub summary: Summary,
    pub lists: Vec<ListReport>,
    pub rules: Vec<RuleReport>,
}

/// What to run.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub skip_lists: bool,
    pub skip_rules: bool,
    /// Rule ids (all when empty).
    pub only: Vec<String>,
}

impl Report {
    /// Build a report from its parts and fill the summary. Pure.
    #[must_use]
    pub fn assemble(
        today: i64,
        runner: Option<Runner>,
        lists: Vec<ListReport>,
        rules: Vec<RuleReport>,
    ) -> Self {
        let count_l = |s: ListStatus| lists.iter().filter(|l| l.status == s).count();
        let count_r = |s: RuleStatus| rules.iter().filter(|r| r.status == s).count();
        let summary = Summary {
            lists_changed: count_l(ListStatus::Changed),
            lists_review: count_l(ListStatus::Review),
            lists_parse_failed: count_l(ListStatus::ParseFailed),
            lists_inconclusive: count_l(ListStatus::Inconclusive),
            rules_stale: count_r(RuleStatus::Stale),
            rules_inconclusive: count_r(RuleStatus::Inconclusive),
            rules_overdue: rules.iter().filter(|r| r.overdue).count(),
        };
        let drift = summary.lists_changed
            + summary.lists_review
            + summary.lists_parse_failed
            + summary.rules_stale
            + summary.rules_overdue
            > 0;
        Self {
            schema: SCHEMA,
            generated_at: rules::format_date(today),
            crate_version: env!("CARGO_PKG_VERSION"),
            runner,
            drift,
            summary,
            lists,
            rules,
        }
    }

    /// Whether any list or rule gave a conclusive answer.
    fn read_any(&self) -> bool {
        self.lists
            .iter()
            .any(|l| l.status != ListStatus::Inconclusive)
            || self
                .rules
                .iter()
                .any(|r| r.status != RuleStatus::Inconclusive)
    }

    /// The report for people (tracking report body, job summary).
    #[must_use]
    pub fn markdown(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "## Unlock rule drift — {}", self.generated_at);
        let _ = writeln!(s);
        let runner = self
            .runner
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |r| format!("{} ({})", r.loc, r.ip));
        let _ = writeln!(
            s,
            "Runner exit: {runner} · zephyr-unlock {}",
            self.crate_version
        );
        let _ = writeln!(s);
        let m = &self.summary;
        let _ = writeln!(
            s,
            "**Lists:** {} changed, {} to review, {} unreadable (parser), {} inconclusive. **Rules:** {} possibly stale, {} overdue for re-verification, {} inconclusive.",
            m.lists_changed, m.lists_review, m.lists_parse_failed, m.lists_inconclusive, m.rules_stale, m.rules_overdue, m.rules_inconclusive
        );
        let _ = writeln!(s);
        if !self.drift {
            // A run that read nothing found no drift because it could not
            // look, not because there is none.
            if self.read_any() {
                let _ = writeln!(s, "No drift found.");
            } else {
                let _ = writeln!(
                    s,
                    "Drift could not be determined: every check was inconclusive."
                );
            }
        }
        let lists: Vec<&ListReport> = self
            .lists
            .iter()
            .filter(|l| l.status != ListStatus::Unchanged)
            .collect();
        if !lists.is_empty() {
            let _ = writeln!(s, "### Official region lists");
            let _ = writeln!(s);
            let _ = writeln!(
                s,
                "| List | Status | Bundled → page | Added | Removed | Note |"
            );
            let _ = writeln!(s, "|---|---|---|---|---|---|");
            for l in lists {
                let mut note = l.detail.clone().unwrap_or_default();
                if !l.unrecognised.is_empty() {
                    if !note.is_empty() {
                        note.push_str("; ");
                    }
                    let _ = write!(note, "unrecognised: {}", l.unrecognised.join(", "));
                }
                // A list checked by its wording shows the phrases found, not
                // a country count.
                let page = l.phrases.map_or_else(
                    || l.parsed.to_string(),
                    |[found, all]| format!("wording {found}/{all}"),
                );
                let _ = writeln!(
                    s,
                    "| [{}]({}) | {} | {} → {} | {} | {} | {} |",
                    l.list,
                    l.source,
                    snake(&l.status),
                    l.bundled,
                    page,
                    l.added.join(" "),
                    l.removed.join(" "),
                    cell(&note)
                );
            }
            let _ = writeln!(s);
        }
        let rules: Vec<&RuleReport> = self
            .rules
            .iter()
            .filter(|r| r.status != RuleStatus::Ok || r.overdue)
            .collect();
        if !rules.is_empty() {
            let _ = writeln!(s, "### Rules");
            let _ = writeln!(s);
            let _ = writeln!(s, "| Rule | Status | Verified | Fingerprint | Observed |");
            let _ = writeln!(s, "|---|---|---|---|---|");
            for r in rules {
                let verified = format!(
                    "{} ({}{})",
                    r.verified_at,
                    snake(&r.verification),
                    if r.overdue { ", overdue" } else { "" }
                );
                let shown: Vec<&FpReport> = r
                    .fingerprints
                    .iter()
                    .filter(|f| f.status != FpStatus::Ok)
                    .collect();
                if shown.is_empty() {
                    let _ = writeln!(
                        s,
                        "| `{}` | {} | {} | all hold | |",
                        r.id,
                        snake(&r.status),
                        verified
                    );
                }
                for f in shown {
                    let _ = writeln!(
                        s,
                        "| `{}` | {} | {} | {}: {} (`{}`) | {} |",
                        r.id,
                        snake(&r.status),
                        verified,
                        snake(&f.status),
                        f.label,
                        f.request,
                        cell(f.observed.as_deref().unwrap_or(""))
                    );
                }
            }
            let _ = writeln!(s);
        }
        let _ = writeln!(
            s,
            "Inconclusive means the runner got no usable answer (network error, WAF or bot challenge, rate limit, server error, a request error); it is never counted as drift. Refused-side fingerprints are replayed only from a US exit (BBC iPlayer, Bilibili and Viu refuse the US); other refusals are not checked here; see `crates/unlock/DRIFT.md`."
        );
        s
    }
}

fn snake<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|j| j.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Text from a service or a page, as one table cell: an inline code span, so
/// nothing in it renders as a link, an image, a mention or formatting.
fn cell(s: &str) -> String {
    // Control characters (escape sequences included) from a service's reply
    // must not reach the terminal the Markdown is printed to.
    let mut t: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .replace('`', "'")
        .replace('|', "\\|");
    if t.chars().count() > 160 {
        t = t.chars().take(157).collect::<String>() + "…";
    }
    if t.trim().is_empty() {
        String::new()
    } else {
        format!("`{t}`")
    }
}

/// Run the drift check through `probe`.
pub async fn run(probe: &Probe, opts: &Options) -> Report {
    let today = rules::today();
    let runner = probe.trace("www.cloudflare.com").await.map(|t| Runner {
        ip: t.ip,
        loc: t.loc,
    });
    let mut lists = Vec::new();
    if !opts.skip_lists {
        for (name, source, codes) in bundled_lists() {
            lists.push(check_list(probe, &name, &source, &codes).await);
        }
    }
    let mut rules_out = Vec::new();
    if !opts.skip_rules {
        let loc = runner.as_ref().map(|r| r.loc.clone());
        for rule in rules::RULES {
            if !opts.only.is_empty() && !opts.only.iter().any(|o| o == rule.id) {
                continue;
            }
            rules_out.push(check_rule(probe, rule, loc.as_deref(), today).await);
        }
    }
    Report::assemble(today, runner, lists, rules_out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {

    #[test]
    fn reads_names_with_a_qualifier_or_a_short_form() {
        assert_eq!(
            code_for("South Korea - Paid memberships only").as_deref(),
            Some("KR")
        );
        assert_eq!(code_for("Bosnia & Herzegovina").as_deref(), Some("BA"));
        assert_eq!(code_for("French Guyana").as_deref(), Some("GF"));
        assert_eq!(code_for("U.S. Outlying Islands").as_deref(), Some("UM"));
        assert_eq!(code_for("Not a country - at all"), None);
    }

    use super::*;

    const LI_PAGE: &str = include_str!("../tests/fixtures/drift/list-li.html");
    const TABLE_PAGE: &str = include_str!("../tests/fixtures/drift/list-table.html");
    const MD_PAGE: &str = include_str!("../tests/fixtures/drift/list-markdown.html");
    const PHRASE_PAGE: &str = include_str!("../tests/fixtures/drift/phrases.html");
    const SPA_PAGE: &str = include_str!("../tests/fixtures/drift/script-rendered.html");

    fn set(codes: &[&str]) -> BTreeSet<String> {
        codes.iter().map(|c| (*c).to_owned()).collect()
    }

    #[test]
    fn text_and_entities() {
        assert_eq!(
            text_of("<b>C&ocirc;te</b> d&#39;Ivoire &amp;&nbsp;x"),
            "Côte d'Ivoire & x"
        );
        assert_eq!(text_of("&bogus; stays"), "&bogus; stays");
        assert_eq!(text_of("S&#xE3;o  Tom&#233;"), "São Tomé");
        assert_eq!(text_of("S&#XE3;o Tom&#233;"), "São Tomé");
    }

    #[test]
    fn names_and_aliases() {
        assert_eq!(code_for("Taiwan").as_deref(), Some("TW"));
        assert_eq!(code_for("Congo (DRC)").as_deref(), Some("CD"));
        assert_eq!(code_for("Congo (Brazzaville)").as_deref(), Some("CG"));
        assert_eq!(code_for("Holy See (Vatican City)").as_deref(), Some("VA"));
        assert_eq!(code_for("Côte d\u{2019}Ivoire").as_deref(), Some("CI"));
        assert_eq!(
            code_for("Ukraine (except Crimea, Donetsk and Luhansk)").as_deref(),
            Some("UA")
        );
        assert_eq!(code_for("South Korea*").as_deref(), Some("KR"));
        assert_eq!(code_for("Pricing"), None);
    }

    #[test]
    fn li_page_diff_and_unrecognised() {
        // Page: Albania, Algeria, Atlantis (unknown), Brunei, Japan, Taiwan,
        // plus navigation items that must not count.
        let p = parse_names(LI_PAGE);
        assert_eq!(p.codes, set(&["AL", "BN", "DZ", "JP", "TW"]));
        assert_eq!(p.unrecognised, vec!["Atlantis".to_owned()]);
        let bundled = set(&["AL", "DZ", "JP", "TW", "US"]);
        let rep = compare_list("openai", "https://example.test/", &bundled, LI_PAGE);
        assert_eq!(rep.status, ListStatus::Changed);
        assert_eq!(rep.added, vec!["BN"]);
        assert_eq!(rep.removed, vec!["US"]);
        // Atlantis could not be read: no patch until it is.
        assert!(rep.proposed.is_none());
        let clean = LI_PAGE.replace("<li>Atlantis</li>\n", "");
        let rep = compare_list("openai", "https://example.test/", &bundled, &clean);
        // The patch adds Brunei; the US, no longer found, is reported as
        // removed but stays in the patch until someone confirms it.
        assert_eq!(rep.removed, vec!["US"]);
        assert_eq!(
            rep.proposed,
            Some(set(&["AL", "BN", "DZ", "JP", "TW", "US"]))
        );
        assert!(rep
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("keeps the removed countries")));
        // Only a removal: reported, no patch.
        let only_removed = compare_list(
            "openai",
            "https://example.test/",
            &set(&["AL", "BN", "DZ", "JP", "TW", "US"]),
            &clean,
        );
        assert_eq!(only_removed.status, ListStatus::Changed);
        assert_eq!(only_removed.removed, vec!["US"]);
        assert!(only_removed.proposed.is_none());
        let same = compare_list("openai", "", &set(&["AL", "BN", "DZ", "JP", "TW"]), LI_PAGE);
        assert_eq!(
            same.status,
            ListStatus::Review,
            "unrecognised entry needs a look"
        );
    }

    #[test]
    fn gemini_china_exception_wording_is_tracked() {
        let page = "<ul><li>Albania</li><li>Japan</li><li>Mainland China (Workspace only)</li><li>Taiwan</li></ul>";
        let bundled = set(&["AL", "JP", "TW"]);
        let rep = compare_list("gemini_web", "", &bundled, page);
        assert_eq!(rep.status, ListStatus::Unchanged, "{rep:?}");
        // Mainland China listed without the Workspace qualifier: a change to read.
        let widened = page.replace("Mainland China (Workspace only)", "China");
        let rep = compare_list("gemini_web", "", &bundled, &widened);
        assert_eq!(rep.status, ListStatus::Changed, "{rep:?}");
        assert!(rep.added.is_empty() && rep.removed.is_empty());
        assert!(rep
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("Workspace only")));
        // Old wording quoted in a changelog does not stand for the entry.
        let quoted = format!("{widened}<p>Previously: Mainland China (Workspace only).</p>");
        assert_eq!(
            compare_list("gemini_web", "", &bundled, &quoted).status,
            ListStatus::Changed
        );
        // The qualifier quoted in another list on the page (a change
        // history) does not stand for the policy entry either.
        let history = format!(
            "{widened}<h2>History</h2><ul><li>Mainland China (Workspace only) added</li></ul>"
        );
        assert_eq!(
            compare_list("gemini_web", "", &bundled, &history).status,
            ListStatus::Changed
        );
        // Dropped altogether: the same.
        let dropped = page.replace("<li>Mainland China (Workspace only)</li>", "");
        assert_eq!(
            compare_list("gemini_web", "", &bundled, &dropped).status,
            ListStatus::Changed
        );
    }

    #[test]
    fn suspended_required_entry_no_longer_holds() {
        let page = "<ul><li>Albania</li><li>Japan</li><li>Mainland China (Workspace only)</li><li>Taiwan</li></ul>";
        let bundled = set(&["AL", "JP", "TW"]);
        // The Workspace exception now marked suspended: the entry is gone.
        let suspended = page.replace(
            "Mainland China (Workspace only)",
            "Mainland China (Workspace only) - suspended",
        );
        let rep = compare_list("gemini_web", "", &bundled, &suspended);
        assert_eq!(rep.status, ListStatus::Changed, "{rep:?}");
        // Other suspension wordings read the same as "temporarily unavailable".
        for word in ["paused", "no longer available", "Temporarily Unavailable"] {
            let p = parse_names(&format!("<ul><li>Albania</li><li>Japan ({word})</li></ul>"));
            assert_eq!(p.codes, set(&["AL"]), "{word}");
        }
        // A lifted suspension is listed again.
        for word in [
            "no longer suspended",
            "suspension lifted",
            "no longer paused",
        ] {
            let p = parse_names(&format!("<ul><li>Albania</li><li>Japan ({word})</li></ul>"));
            assert_eq!(p.codes, set(&["AL", "JP"]), "{word}");
        }
    }

    #[test]
    fn aside_and_separate_lists_are_not_the_policy() {
        let bundled = set(&["AL", "JP"]);
        // A sidebar is page chrome: its countries are not read at all.
        let sidebar = "<ul><li>Albania</li><li>Japan</li></ul><aside><ul><li>Brunei</li><li>Taiwan</li></ul></aside>";
        assert_eq!(parse_names(sidebar).codes, set(&["AL", "JP"]));
        let rep = compare_list("openai", "", &bundled, sidebar);
        assert_eq!(rep.status, ListStatus::Unchanged, "{rep:?}");
        // A country found only in a list that shares no bundled country is
        // reported, but never proposed as a patch.
        let separate =
            "<ul><li>Albania</li><li>Japan</li></ul><p>Example</p><ol><li>Brunei</li></ol>";
        let rep = compare_list("openai", "", &bundled, separate);
        assert_eq!(rep.status, ListStatus::Changed, "{rep:?}");
        assert_eq!(rep.added, vec!["BN"]);
        assert!(rep.proposed.is_none(), "{rep:?}");
        assert!(rep
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("separate list")));
        // An example list sharing one bundled country is not the policy
        // either.
        let example = "<ul><li>Albania</li><li>Japan</li></ul><p>For example</p><ul><li>Japan</li><li>Brunei</li></ul>";
        let rep = compare_list("openai", "", &bundled, example);
        assert_eq!(rep.added, vec!["BN"]);
        assert!(rep.proposed.is_none(), "{rep:?}");
        // The same country inside the policy's own list is proposed.
        let joined = "<ul><li>Albania</li><li>Brunei</li><li>Japan</li></ul>";
        let rep = compare_list("openai", "", &bundled, joined);
        assert_eq!(rep.proposed, Some(set(&["AL", "BN", "JP"])), "{rep:?}");
        // A country dropped from the policy list but still named in an
        // example is a removal to confirm, not unchanged.
        let bundled = set(&["AL", "DZ", "JP", "TW"]);
        let dropped = "<ul><li>Albania</li><li>Algeria</li><li>Japan</li></ul><p>For example</p><ul><li>Taiwan</li></ul>";
        let rep = compare_list("openai", "", &bundled, dropped);
        assert_eq!(rep.status, ListStatus::Changed, "{rep:?}");
        assert_eq!(rep.removed, vec!["TW"]);
        assert!(rep
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("TW named only in a separate list")));
    }

    #[test]
    fn hidden_elements_are_not_on_the_page() {
        // A hidden entry is not listed; a hidden paragraph is not wording.
        let hidden = "<ul><li>Albania</li><li>Japan</li><li hidden>Brunei</li></ul>";
        assert_eq!(parse_names(hidden).codes, set(&["AL", "JP"]));
        let nested = "<ul><li>Albania</li><li>Japan</li></ul><div hidden><ul><li>Brunei</li><li>Taiwan</li></ul></div>";
        assert_eq!(parse_names(nested).codes, set(&["AL", "JP"]));
        assert!(!text_of("<p hidden>Old wording</p><p>New</p>").contains("Old wording"));
        // The same markup without the attribute is read (and `data-hidden`
        // is not the attribute).
        assert_eq!(
            parse_names("<ul><li>Albania</li><li data-hidden=\"1\">Brunei</li></ul>").codes,
            set(&["AL", "BN"])
        );
        assert!(text_of("<p>Old wording</p>").contains("Old wording"));
        // `hidden` inside a quoted value is not the attribute.
        assert_eq!(
            parse_names(
                "<ul title=\"This list has hidden entries\"><li>Albania</li><li>Japan</li></ul>"
            )
            .codes,
            set(&["AL", "JP"])
        );
        // Implicit ends: an unclosed hidden item or paragraph ends where its
        // sibling (or a block) starts, not at the page's end.
        assert_eq!(
            parse_names("<ul><li>Albania<li hidden>Brunei<li>Japan</ul>").codes,
            set(&["AL", "JP"])
        );
        let text =
            text_of("<p hidden>China and embargoed markets<p>Copilot is available everywhere");
        assert!(!text.contains("embargoed"), "{text}");
        assert!(text.contains("available everywhere"), "{text}");
        // A hidden item holding a nested list ends after that list.
        assert_eq!(
            parse_names("<ul><li>Albania</li><li hidden>Old<ul><li>Brunei</li></ul></li><li>Japan</li></ul>").codes,
            set(&["AL", "JP"])
        );
        // Hidden void elements lose their tag only, and many of them are one
        // pass over the page.
        let inputs = format!(
            "{}<ul><li>Albania</li><li>Japan</li></ul>",
            "<input hidden>".repeat(20_000)
        );
        assert_eq!(parse_names(&inputs).codes, set(&["AL", "JP"]));
        let unclosed = format!("{}<p>Kept</p>", "<span hidden>x".repeat(20_000));
        assert!(text_of(&unclosed).contains("Kept"));
        // Many openings and one end tag: still one pass, and only the
        // element that end tag closes goes.
        let one_close = format!("{}y</span><p>Kept</p>", "<span hidden>x".repeat(20_000));
        let text = text_of(&one_close);
        assert!(text.contains("Kept") && !text.contains('y'), "{text}");
        // A balanced hidden subtree goes whole.
        let balanced = text_of("<div hidden><span>a<span>b</span>c</span>Gone</div><p>Shown</p>");
        assert!(
            !balanced.contains("Gone") && balanced.contains("Shown"),
            "{balanced}"
        );
        // A quoted `>` does not end the tag before `hidden`.
        let quoted = text_of("<p title=\"1 > 0\" hidden>Old wording</p><p>New</p>");
        assert!(
            !quoted.contains("Old wording") && quoted.contains("New"),
            "{quoted}"
        );
    }

    #[test]
    fn only_the_policy_page_or_a_recorded_move_is_read() {
        let ms = "https://support.microsoft.com/en-us/topic/copilot-regions";
        // Microsoft's recorded move is still the policy, for a phrase list too.
        assert!(lands_on_policy(
            "copilot_microsoft",
            ms,
            "https://support.microsoft.com/en-us/microsoft-365-copilot/supported-languages-for-microsoft-365-copilot"
        ));
        // Any other destination is not, whatever the parser type.
        assert!(!lands_on_policy(
            "copilot_microsoft",
            ms,
            "https://support.microsoft.com/en-us/home"
        ));
        assert!(!lands_on_policy(
            "openai",
            "https://help.openai.com/en/articles/supported-countries",
            "https://help.openai.com/en/"
        ));
        // A move recorded for one list does not open it to another.
        assert!(!lands_on_policy(
            "openai",
            "https://help.openai.com/en/articles/supported-countries",
            "https://aistudio.google.com/docs/available-regions"
        ));
        // Case, a trailing slash and the query do not count as a move.
        assert!(lands_on_policy(
            "openai",
            "https://help.openai.com/en/articles/supported-countries",
            "https://HELP.openai.com/en/articles/supported-countries/?x=1"
        ));
    }

    #[test]
    fn table_page_and_suspended_entries() {
        // Russia is listed as temporarily unavailable: read as not listed.
        let bundled = set(&["AR", "AU", "JP", "KR", "US"]);
        let rep = compare_list("youtube_premium", "", &bundled, TABLE_PAGE);
        assert_eq!(rep.status, ListStatus::Unchanged, "{rep:?}");
        assert!(rep.added.is_empty() && rep.removed.is_empty());
        // The suspension lifted: Russia is a new entry.
        let lifted = TABLE_PAGE.replace("Russia (temporarily unavailable)", "Russia");
        let rep = compare_list("youtube_premium", "", &bundled, &lifted);
        assert_eq!(rep.status, ListStatus::Changed, "{rep:?}");
        assert_eq!(rep.added, vec!["RU"]);
        // HTML lets a cell's end tag go unwritten: every cell is still read.
        let open = TABLE_PAGE.replace("</td>", "");
        let rep = compare_list("youtube_premium", "", &bundled, &open);
        assert_eq!(rep.status, ListStatus::Unchanged, "{rep:?}");
    }

    #[test]
    fn unread_entries_anywhere_in_the_list_block_a_removal_patch() {
        let bundled: BTreeSet<String> = ["AL", "DZ", "TW", "MK"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        // The last entry is a spelling the parser does not know.
        let tail =
            "<ul><li>Albania</li><li>Algeria</li><li>Taiwan</li><li>Macedonia, FYR</li></ul>";
        let rep = compare_list("openai", "https://example.test", &bundled, tail);
        assert_eq!(rep.status, ListStatus::Changed);
        assert_eq!(rep.removed, vec!["MK".to_owned()]);
        assert!(rep.proposed.is_none(), "no patch may delete MK");
        // Two unknown spellings in a row inside the list.
        let gap = "<ul><li>Albania</li><li>Algérie (DZ)</li><li>Taiwan Province</li><li>North Macedonia</li></ul>";
        let parsed = parse_names(gap);
        assert_eq!(parsed.unrecognised.len(), 2, "{parsed:?}");
        let rep = compare_list("openai", "https://example.test", &bundled, gap);
        assert!(rep.proposed.is_none());
        // A clean list that only lost MK: reported, but no patch deletes it.
        let clean = "<ul><li>Albania</li><li>Algeria</li><li>Taiwan</li></ul>";
        let rep = compare_list("openai", "https://example.test", &bundled, clean);
        assert_eq!(rep.removed, vec!["MK".to_owned()]);
        assert!(rep.proposed.is_none());
        // The unread spelling alone in a block of its own (read as no
        // country list): MK is still only reported, and a patch that adds a
        // country keeps it.
        let split = "<ul><li>Albania</li><li>Algeria</li><li>Taiwan</li><li>Japan</li></ul><ul><li>Macedonia, FYR</li></ul>";
        let rep = compare_list("openai", "https://example.test", &bundled, split);
        assert_eq!(rep.removed, vec!["MK".to_owned()]);
        assert_eq!(rep.added, vec!["JP".to_owned()]);
        assert!(rep
            .proposed
            .as_ref()
            .is_some_and(|p| p.contains("MK") && p.contains("JP")));
    }

    #[test]
    fn long_unread_entries_block_a_removal_patch() {
        let bundled = set(&["AL", "DZ", "TW", "MK"]);
        let page = "<ul><li>Albania</li><li>Algeria</li><li>Taiwan</li><li>North Macedonia \u{2014} available only to customers who have an active subscription and a verified billing address</li></ul>";
        let rep = compare_list("openai", "https://example.test", &bundled, page);
        assert_eq!(rep.unrecognised.len(), 1, "{rep:?}");
        assert!(rep.unrecognised[0].ends_with('…'));
        assert!(rep.proposed.is_none(), "no patch may delete MK");
    }

    #[test]
    fn nested_lists_are_read_whole() {
        let bundled = set(&["AL", "DZ", "TW", "MK", "JP"]);
        // An inner list inside an outer entry: the outer list goes on past
        // the inner list's end, and its countries are not glued together.
        let page = "<ul><li>Albania</li><li>Asia<ul><li>Japan</li><li>Taiwan</li></ul></li><li>Algeria</li><li>North Macedonia</li></ul>";
        let parsed = parse_names(page);
        assert_eq!(parsed.codes, set(&["AL", "DZ", "JP", "MK", "TW"]));
        assert_eq!(parsed.unrecognised, vec!["Asia".to_owned()], "{parsed:?}");
        let rep = compare_list("openai", "https://example.test", &bundled, page);
        assert!(rep.removed.is_empty(), "{rep:?}");
        // Unclosed items end where the next one starts.
        let loose = parse_names("<ol><li>Albania<li>Algeria</ol>");
        assert_eq!(loose.codes, set(&["AL", "DZ"]));
    }

    #[test]
    fn report_cells_render_nothing_from_the_service() {
        assert_eq!(
            cell("[click](https://evil.test) `x` | y"),
            "`[click](https://evil.test) 'x' \\| y`"
        );
        assert_eq!(cell(""), "");
        assert_eq!(cell("403 a\u{1b}[2Jb\tc\u{7}"), "`403 a [2Jb c `");
    }

    #[test]
    fn retry_needs_two_misses() {
        use FpStatus::{Inconclusive as I, Missing as M, Ok as K};
        assert_eq!(retried(M, M), M);
        assert_eq!(retried(M, I), I);
        assert_eq!(retried(I, M), I);
        assert_eq!(retried(I, I), I);
        assert_eq!(retried(M, K), K);
        assert_eq!(retried(I, K), K);
    }

    #[test]
    fn markdown_bullets() {
        let p = parse_names(MD_PAGE);
        assert_eq!(p.codes, set(&["AL", "AS", "BS", "TW", "US"]));
        let rep = compare_list(
            "gemini_api",
            "",
            &set(&["AL", "AS", "BS", "TW", "US"]),
            MD_PAGE,
        );
        assert_eq!(rep.status, ListStatus::Unchanged);
    }

    #[test]
    fn anthropic_territory_clause_is_tracked() {
        let bundled = set(&["JP", "TW", "US"]);
        let list = "<ul><li>Japan</li><li>Taiwan</li><li>United States</li></ul>";
        let page = format!(
            "<html><body><main><p>Territories and dependencies of a listed country are also supported (for example, Puerto Rico as a territory of the United States).</p>{list}</main></body></html>"
        );
        assert_eq!(
            compare_list("anthropic", "", &bundled, &page).status,
            ListStatus::Unchanged
        );
        let dropped = format!("<html><body><main>{list}</main></body></html>");
        let rep = compare_list("anthropic", "", &bundled, &dropped);
        assert_eq!(rep.status, ListStatus::Changed);
        assert!(rep
            .detail
            .is_some_and(|d| d.contains("Territories and dependencies")));
        // Other lists do not read the clause.
        assert_eq!(
            compare_list("openai", "", &bundled, &dropped).status,
            ListStatus::Unchanged
        );
    }

    #[test]
    fn layout_change_is_a_parse_failure_not_a_removal() {
        let bundled = set(&["AL", "DZ", "JP", "TW", "US", "GB", "FR", "DE"]);
        assert!(parse_names(SPA_PAGE).codes.is_empty());
        let rep = compare_list("anthropic", "", &bundled, SPA_PAGE);
        assert_eq!(rep.status, ListStatus::ParseFailed);
        assert!(rep.removed.is_empty());
        assert!(rep.proposed.is_none());
    }

    #[test]
    fn phrases() {
        let ok = compare_list("github_copilot", "", &set(&["CU"]), PHRASE_PAGE);
        assert_eq!(ok.status, ListStatus::Unchanged, "{ok:?}");
        // A country appended to the sentence keeps its opening words intact.
        let appended =
            PHRASE_PAGE.replace("Donetsk and Luhansk.", "Donetsk and Luhansk, and Syria.");
        let added = compare_list("github_copilot", "", &set(&["CU"]), &appended);
        assert_eq!(added.status, ListStatus::Changed, "{added:?}");
        // Microsoft's page with its wording intact.
        let ms = "<p>There are a few exceptions for regions like China (excluding Hong Kong SAR) and embargoed markets, where Copilot is either not available or not supported.</p>";
        let intact = compare_list("copilot_microsoft", "", &set(&["CN"]), ms);
        assert_eq!(intact.status, ListStatus::Unchanged, "{intact:?}");
        // The same markets, now where Copilot is available: a change.
        let reversed = ms.replace("is either not available or not supported", "is available");
        let flipped = compare_list("copilot_microsoft", "", &set(&["CN"]), &reversed);
        assert_eq!(flipped.status, ListStatus::Changed, "{flipped:?}");
        // The old wording kept only in an aside does not keep it.
        let aside = format!("<p>Copilot is available widely.</p><aside>{ms}</aside>");
        let quoted = compare_list("copilot_microsoft", "", &set(&["CN"]), &aside);
        assert_eq!(quoted.status, ListStatus::Changed, "{quoted:?}");
        let gone = compare_list("copilot_microsoft", "", &set(&["CN"]), PHRASE_PAGE);
        assert_eq!(gone.status, ListStatus::Changed);
        assert!(gone.detail.as_deref().unwrap().contains("embargoed"));
        // The phrases are counted as phrases, not as countries on the page.
        assert_eq!((gone.parsed, gone.phrases), (0, Some([0, 1])));
        assert_eq!(intact.phrases, Some([1, 1]));
    }

    #[test]
    fn patch_replaces_only_changed_lists() {
        let bundled = bundled_lists();
        let (name, source, codes) = bundled.iter().find(|(n, _, _)| n == "anthropic").unwrap();
        let mut rep = ListReport::new(name, source, codes.len());
        let mut proposed = codes.clone();
        proposed.insert("CN".to_owned());
        rep.proposed = Some(proposed);
        rep.status = ListStatus::Changed;
        let patched = regions_patch(&[rep], "2027-01-02").unwrap();
        let v: serde_json::Value = serde_json::from_str(&patched).unwrap();
        assert_eq!(v["fetched_at"], "2027-01-02");
        assert!(v["lists"]["anthropic"]["iso2"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c.as_str() == Some("CN")));
        assert_eq!(
            v["lists"]["openai"]["iso2"].as_array().unwrap().len(),
            bundled
                .iter()
                .find(|(n, _, _)| n == "openai")
                .unwrap()
                .2
                .len()
        );
        assert!(regions_patch(&[], "2027-01-02").is_none());
    }

    #[test]
    fn bundled_lists_all_have_parsers() {
        let all = bundled_lists();
        assert!(all.len() >= 8);
        for (name, source, codes) in &all {
            assert!(list_parser(name).is_some(), "{name}: no parser");
            assert!(source.starts_with("https://"), "{name}");
            assert!(!codes.is_empty(), "{name}");
        }
    }

    fn fp(id: &str, i: usize) -> &'static Fingerprint {
        &rules::rule(id).unwrap().fingerprints[i]
    }

    #[test]
    fn us_refusals_skip_an_answer_routed_elsewhere() {
        // A US exit whose Bilibili or BBC request is routed to an allowed
        // region gets the allowed answer (seen 2026-12-19): not drift.
        for id in ["bilibili_hmt", "bilibili_tw"] {
            let allowed = Resp::fake(200, &[], r#"{"code":0,"message":"success","result":{}}"#);
            assert_eq!(judge(fp(id, 0), &Ok(allowed)).0, FpStatus::Skipped, "{id}");
            let refused = Resp::fake(200, &[], r#"{"code":-10403,"message":"x"}"#);
            assert_eq!(judge(fp(id, 0), &Ok(refused)).0, FpStatus::Ok, "{id}");
            let other = Resp::fake(200, &[], r#"{"code":-404,"message":"x"}"#);
            assert_eq!(judge(fp(id, 0), &Ok(other)).0, FpStatus::Missing, "{id}");
        }
        let media = Resp::fake(
            200,
            &[],
            r#"/**/ JS_callbacks0({"media":[{"kind":"video","connection":[{"href":"https://m.example/a.mpd"}]}]});"#,
        );
        assert_eq!(judge(fp("bbc_iplayer", 0), &Ok(media)).0, FpStatus::Skipped);
        let geo = Resp::fake(200, &[], r#"/**/ JS_callbacks0({"result":"geolocation"});"#);
        assert_eq!(judge(fp("bbc_iplayer", 0), &Ok(geo)).0, FpStatus::Ok);
        let empty = Resp::fake(200, &[], r#"/**/ JS_callbacks0({"media":[]});"#);
        assert_eq!(judge(fp("bbc_iplayer", 0), &Ok(empty)).0, FpStatus::Missing);
    }

    #[test]
    fn fingerprints_judge_answers() {
        // OpenAI API: the 401 shape holds.
        let ok = Resp::fake(401, &[], r#"{"error":{"type":"invalid_request_error"}}"#);
        assert_eq!(judge(fp("openai_api", 1), &Ok(ok)).0, FpStatus::Ok);
        // A changed error body from the service itself: drift.
        let changed = Resp::fake(401, &[], r#"{"error":{"type":"auth_required"}}"#);
        assert_eq!(
            judge(fp("openai_api", 1), &Ok(changed)).0,
            FpStatus::Missing
        );
        // Challenge, rate limit, 5xx and errors are never drift.
        let cf = Resp::fake(403, &[("cf-mitigated", "challenge")], "");
        assert_eq!(
            judge(fp("openai_api", 1), &Ok(cf)).0,
            FpStatus::Inconclusive
        );
        let rl = Resp::fake(429, &[], "slow down");
        assert_eq!(
            judge(fp("openai_api", 1), &Ok(rl)).0,
            FpStatus::Inconclusive
        );
        let down = Resp::fake(503, &[], "");
        assert_eq!(
            judge(fp("openai_api", 1), &Ok(down)).0,
            FpStatus::Inconclusive
        );
        assert_eq!(
            judge(fp("openai_api", 1), &Err("timeout".into())).0,
            FpStatus::Inconclusive
        );
        // Trace: loc= present.
        let t = Resp::fake(200, &[], "fl=1\nip=203.0.113.7\nloc=US\nwarp=off\n");
        assert_eq!(judge(fp("openai_api", 0), &Ok(t)).0, FpStatus::Ok);
        let t2 = Resp::fake(200, &[], "fl=1\nip=203.0.113.7\n");
        assert_eq!(judge(fp("openai_api", 0), &Ok(t2)).0, FpStatus::Missing);
        // Gemini behind Google's sorry page.
        let sorry = Resp::fake(
            302,
            &[("location", "https://www.google.com/sorry/index")],
            "",
        );
        assert_eq!(judge(fp("gemini", 0), &Ok(sorry)).0, FpStatus::Inconclusive);
        // A served page that only carries such a header is not that page.
        let header_only = Resp::fake(
            200,
            &[("location", "https://www.google.com/sorry/index")],
            "",
        );
        assert!(inconclusive(&header_only).is_none());
        // A relative redirect to the same host's sorry page reads the same.
        let mut relative = Resp::fake(302, &[("location", "/sorry/index?continue=x")], "");
        relative.url = "https://gemini.google.com/app".to_owned();
        assert_eq!(
            judge(fp("gemini", 0), &Ok(relative)).0,
            FpStatus::Inconclusive
        );
        // Grok realtime: 401 needs xAI's cf-ray.
        let rt = Resp::fake(401, &[("cf-ray", "8f-SJC")], "");
        assert_eq!(judge(fp("grok", 2), &Ok(rt)).0, FpStatus::Ok);
        let gw = Resp::fake(401, &[], "");
        assert_eq!(judge(fp("grok", 2), &Ok(gw)).0, FpStatus::Missing);
        // Claude Code: install redirect.
        let inst = Resp::fake(
            302,
            &[(
                "location",
                "https://downloads.claude.ai/claude-code-releases/bootstrap.sh",
            )],
            "",
        );
        assert_eq!(judge(fp("claude_code", 0), &Ok(inst)).0, FpStatus::Ok);
        // Abema: either shape.
        let ab = Resp::fake(403, &[], r#"{"message":"anonymous_ip"}"#);
        assert_eq!(judge(fp("abema", 0), &Ok(ab)).0, FpStatus::Ok);
    }

    #[test]
    fn fingerprints_read_like_their_checks() {
        // Netflix: another title's flag on the page is not the title's own.
        let other = Resp::fake(
            200,
            &[],
            r#""requestCountry":{"id":"US"},"metaData":{"videoId":9,"isAvailable":true}"#,
        );
        assert_eq!(
            judge(fp("netflix", 0), &Ok(at(other, NF))).0,
            FpStatus::Missing
        );
        let own = Resp::fake(
            200,
            &[],
            r#""requestCountry":{"id":"US"},"metaData":{"videoId":80057281,"isAvailable":true}"#,
        );
        assert_eq!(
            judge(fp("netflix", 0), &Ok(at(own.clone(), NF))).0,
            FpStatus::Ok
        );
        // The same page off netflix.com is not Netflix's answer.
        assert_eq!(
            judge(
                fp("netflix", 0),
                &Ok(at(own, "https://portal.example/title/80057281"))
            )
            .0,
            FpStatus::Inconclusive
        );
        // Viu: the refusal segment counts on a Viu host only.
        let mut viu = Resp::fake(200, &[], "");
        viu.url = "https://www.viu.com/ott/no-service/".to_owned();
        assert_eq!(judge(fp("viu", 0), &Ok(viu.clone())).0, FpStatus::Ok);
        viu.url = "https://elsewhere.example/ott/no-service/".to_owned();
        assert_eq!(judge(fp("viu", 0), &Ok(viu)).0, FpStatus::Inconclusive);
        // Known refusals seen from a refused region are skipped, not missing.
        let shell = Resp::fake(403, &[], "<title>Unable to load site</title>");
        assert_eq!(judge(fp("chatgpt", 1), &Ok(shell)).0, FpStatus::Skipped);
        let gapi = Resp::fake(
            400,
            &[],
            r#"{"error":{"message":"User location is not supported for the API use."}}"#,
        );
        assert_eq!(judge(fp("gemini_api", 0), &Ok(gapi)).0, FpStatus::Skipped);
        let tt = Resp::fake(302, &[("location", "https://www.tiktok.com/about")], "");
        assert_eq!(judge(fp("tiktok", 0), &Ok(tt)).0, FpStatus::Skipped);
    }

    #[test]
    fn fingerprints_read_the_checks_own_parsers() {
        // Any 2xx the checks take counts, as they read it.
        let created = Resp::fake(
            201,
            &[],
            r#"{"extensions":{"sdk":{"session":{"inSupportedLocation":true}}}}"#,
        );
        assert_eq!(judge(fp("disney", 0), &Ok(created)).0, FpStatus::Ok);
        let served = Resp::fake(201, &[], "<html>");
        assert_eq!(judge(fp("claude", 1), &Ok(served)).0, FpStatus::Ok);
        // Claude Code: the download host itself, not its name in a query.
        let off = Resp::fake(
            302,
            &[("location", "https://example.com/?u=downloads.claude.ai")],
            "",
        );
        assert_eq!(judge(fp("claude_code", 0), &Ok(off)).0, FpStatus::Missing);
        // Abema: a null country is no reading.
        let null_c = Resp::fake(200, &[], r#"{"isoCountryCode":null}"#);
        assert_eq!(judge(fp("abema", 0), &Ok(null_c)).0, FpStatus::Missing);
        let jp = Resp::fake(200, &[], r#"{"isoCountryCode":"JP"}"#);
        assert_eq!(judge(fp("abema", 0), &Ok(jp)).0, FpStatus::Ok);
        // ChatGPT: the check's parser, `ip` field included.
        let no_ip = Resp::fake(200, &[], r#"{"userAgent":"Mozilla","country":"JP"}"#);
        assert_eq!(judge(fp("chatgpt", 1), &Ok(no_ip)).0, FpStatus::Missing);
        let user = Resp::fake(
            200,
            &[],
            r#"{"ip":"203.0.113.4","userAgent":"Mozilla","country":"JP"}"#,
        );
        assert_eq!(judge(fp("chatgpt", 1), &Ok(user)).0, FpStatus::Ok);
        // Netflix licensed titles: their own flag, either value, and the
        // country the check needs beside any readable flag.
        let lic = Resp::fake(
            200,
            &[],
            r#""requestCountry":{"id":"JP"},"metaData":{"videoId":70143836,"isAvailable":false}"#,
        );
        assert_eq!(judge(fp("netflix", 1), &Ok(at(lic, NF))).0, FpStatus::Ok);
        let lic_nc = Resp::fake(
            200,
            &[],
            r#""metaData":{"videoId":70143836,"isAvailable":true}"#,
        );
        assert_eq!(
            judge(fp("netflix", 1), &Ok(at(lic_nc, NF))).0,
            FpStatus::Missing
        );
        let lic_b = Resp::fake(200, &[], r#""metaData":{"videoId":9,"isAvailable":true}"#);
        assert_eq!(
            judge(fp("netflix", 2), &Ok(at(lic_b, NF))).0,
            FpStatus::Missing
        );
    }

    const NF: &str = "https://www.netflix.com/title/80057281";

    #[test]
    fn fingerprints_read_shapes_with_the_checks_own_parsers() {
        // Bahamut: a deviceid the check cannot use is not a match.
        let null_id = Resp::fake(200, &[], r#"{"deviceid":null}"#);
        assert_eq!(judge(fp("bahamut", 0), &Ok(null_id)).0, FpStatus::Missing);
        let id = Resp::fake(200, &[], r#"{"deviceid":"abc123secret"}"#);
        let (status, seen) = judge(fp("bahamut", 0), &Ok(id));
        assert_eq!(status, FpStatus::Ok);
        // The issued identifier is never recorded.
        assert!(!seen.contains("abc123secret"), "{seen}");
        assert!(seen.contains("deviceid issued"), "{seen}");
        // Abema: anonymous_ip only counts as the top-level message.
        let nested = Resp::fake(403, &[], r#"{"detail":"anonymous_ip","message":"x"}"#);
        assert_ne!(judge(fp("abema", 0), &Ok(nested)).0, FpStatus::Ok);
        let top = Resp::fake(403, &[], r#"{"message":"anonymous_ip"}"#);
        assert_eq!(judge(fp("abema", 0), &Ok(top)).0, FpStatus::Ok);
        // ChatGPT iOS: only the dc type the check reads.
        let res = Resp::fake(403, &[], r#"{"type":"residential"}"#);
        assert_eq!(judge(fp("chatgpt_ios", 0), &Ok(res)).0, FpStatus::Missing);
        let dc = Resp::fake(403, &[], r#"{"type":"dc"}"#);
        assert_eq!(judge(fp("chatgpt_ios", 0), &Ok(dc)).0, FpStatus::Ok);
        // Disney+: the refusal in any letter case, as the check reads it, is
        // the refused side's answer.
        let upper = Resp::fake(200, &[], r#"{"errors":[{"message":"FORBIDDEN LOCATION"}]}"#);
        assert_eq!(judge(fp("disney", 0), &Ok(upper)).0, FpStatus::Skipped);
    }

    #[test]
    fn observed_names_only_real_redirects_and_drops_their_query() {
        let f = fp("chatgpt", 0);
        let moved = Resp::fake(302, &[("location", "https://x.test/a?id=secret#f")], "");
        let seen = observed(f, &moved);
        assert!(seen.ends_with("→ https://x.test/a"), "{seen}");
        let served = Resp::fake(200, &[("location", "https://x.test/b")], "");
        assert!(!observed(f, &served).contains('→'));
        // A redirect body that repeats the destination is not quoted.
        let echoed = Resp::fake(
            302,
            &[("location", "https://x.test/a?id=secret")],
            r#"<a href="/login?state=secret#go">Continue</a>"#,
        );
        assert_eq!(observed(f, &echoed), "302 → https://x.test/a");
    }

    fn at(mut r: Resp, url: &str) -> Resp {
        r.url = url.to_owned();
        r
    }

    #[test]
    fn fingerprints_take_only_the_countries_and_sites_the_checks_take() {
        // Placeholder countries are no reading, as in each check.
        let pv = Resp::fake(200, &[], r#"{"currentTerritory":"XX"}"#);
        assert_eq!(
            judge(
                fp("prime_video", 0),
                &Ok(at(pv, "https://www.primevideo.com/"))
            )
            .0,
            FpStatus::Missing
        );
        let pv = Resp::fake(200, &[], r#"{"currentTerritory":"JP"}"#);
        assert_eq!(
            judge(
                fp("prime_video", 0),
                &Ok(at(pv.clone(), "https://www.primevideo.com/"))
            )
            .0,
            FpStatus::Ok
        );
        assert_eq!(
            judge(
                fp("prime_video", 0),
                &Ok(at(pv, "https://elsewhere.example/"))
            )
            .0,
            FpStatus::Inconclusive
        );
        assert_eq!(
            judge(
                fp("openai_api", 0),
                &Ok(Resp::fake(200, &[], "ip=203.0.113.7\nloc=XX\n"))
            )
            .0,
            FpStatus::Missing
        );
        assert_eq!(
            judge(
                fp("openai_api", 0),
                &Ok(Resp::fake(200, &[], "ip=203.0.113.7\nloc=JP\n"))
            )
            .0,
            FpStatus::Ok
        );
        let gem = |c: &str| Resp::fake(200, &[], &format!(r#"x,2,1,200,"{c}"]"#));
        assert_eq!(judge(fp("gemini", 0), &Ok(gem("USA"))).0, FpStatus::Ok);
        assert_eq!(judge(fp("gemini", 0), &Ok(gem("XXX"))).0, FpStatus::Missing);
        let grok = Resp::fake(200, &[], r#"{"countryCode":"XX"}"#);
        assert_eq!(judge(fp("grok", 1), &Ok(grok)).0, FpStatus::Missing);
        let yt = |gl: &str| {
            at(
                Resp::fake(200, &[], &format!(r#""INNERTUBE_CONTEXT_GL":"{gl}""#)),
                "https://www.youtube.com/premium",
            )
        };
        assert_eq!(
            judge(fp("youtube_premium", 0), &Ok(yt("JP"))).0,
            FpStatus::Ok
        );
        assert_eq!(
            judge(fp("youtube_premium", 0), &Ok(yt("XX"))).0,
            FpStatus::Missing
        );
        // GL=US alone is YouTube's fallback, which the check does not read:
        // only with the purchase button is it an answer.
        assert_eq!(
            judge(fp("youtube_premium", 0), &Ok(yt("US"))).0,
            FpStatus::Missing
        );
        let us_buy = at(
            Resp::fake(
                200,
                &[],
                r#""INNERTUBE_CONTEXT_GL":"US" "premiumPurchaseButtonRenderer""#,
            ),
            "https://www.youtube.com/premium",
        );
        assert_eq!(judge(fp("youtube_premium", 0), &Ok(us_buy)).0, FpStatus::Ok);
        // YouTube's refusal page carries GL=US: the refused side's answer.
        let refused = at(
            Resp::fake(
                200,
                &[],
                r#""INNERTUBE_CONTEXT_GL":"US" Premium is not available in your country"#,
            ),
            "https://www.youtube.com/premium",
        );
        assert_eq!(
            judge(fp("youtube_premium", 0), &Ok(refused)).0,
            FpStatus::Skipped
        );
        // TikTok: Douyin's mainland store is the refused side; JP passes.
        let cn = Resp::fake(200, &[], r#"{"data":{"store_region":"cn"}}"#);
        assert_eq!(judge(fp("tiktok", 0), &Ok(cn)).0, FpStatus::Skipped);
        let jp = Resp::fake(200, &[], r#"{"data":{"store_region":"jp"}}"#);
        assert_eq!(judge(fp("tiktok", 0), &Ok(jp)).0, FpStatus::Ok);
        // /about in a sign-in link's query is not the market exit.
        let login = Resp::fake(
            302,
            &[("location", "https://www.tiktok.com/login?next=/about")],
            "",
        );
        assert_eq!(judge(fp("tiktok", 0), &Ok(login)).0, FpStatus::Missing);
        // Windsurf: a 200 off windsurf.com is not the service's answer.
        let ws = at(Resp::fake(200, &[], "<html>"), "https://example.com/login");
        assert_eq!(judge(fp("windsurf", 0), &Ok(ws)).0, FpStatus::Inconclusive);
        let ws = at(Resp::fake(200, &[], "<html>"), "https://windsurf.com/");
        assert_eq!(judge(fp("windsurf", 0), &Ok(ws)).0, FpStatus::Ok);
        // windsurf.com now ends on devin.ai/desktop (2026-12-19).
        let ws = at(Resp::fake(200, &[], "<html>"), "https://devin.ai/desktop");
        assert_eq!(judge(fp("windsurf", 0), &Ok(ws)).0, FpStatus::Ok);
        // ChatGPT app shell: a clean 200 only; a 404 with a country is not it.
        let lost = Resp::fake(
            404,
            &[],
            r#"{"ip":"203.0.113.4","userAgent":"M","country":"JP"}"#,
        );
        assert_eq!(judge(fp("chatgpt", 1), &Ok(lost)).0, FpStatus::Missing);
        // OpenAI's own unsupported redirect is the refused side; the word on
        // a portal is not.
        let refused = Resp::fake(
            302,
            &[("location", "https://chatgpt.com/?unsupported_country=1")],
            "",
        );
        assert_eq!(judge(fp("chatgpt", 1), &Ok(refused)).0, FpStatus::Skipped);
        let portal = Resp::fake(
            302,
            &[("location", "https://portal.example/login?unsupported=true")],
            "",
        );
        assert_eq!(judge(fp("chatgpt", 1), &Ok(portal)).0, FpStatus::Missing);
    }

    #[test]
    fn refusal_shapes_are_read_with_the_checks_parsers() {
        // Claude: the words in a query or on another host are not its
        // refusal, for the front page and the install script alike.
        let portal = Resp::fake(
            302,
            &[(
                "location",
                "https://portal.example/?next=app-unavailable-in-region",
            )],
            "",
        );
        assert_eq!(
            judge(fp("claude", 1), &Ok(portal.clone())).0,
            FpStatus::Missing
        );
        assert_eq!(
            judge(fp("claude_code", 0), &Ok(portal)).0,
            FpStatus::Missing
        );
        let refused = Resp::fake(
            302,
            &[("location", "https://claude.ai/app-unavailable-in-region")],
            "",
        );
        assert_eq!(
            judge(fp("claude", 1), &Ok(refused.clone())).0,
            FpStatus::Skipped
        );
        assert_eq!(
            judge(fp("claude_code", 0), &Ok(refused)).0,
            FpStatus::Skipped
        );
        // Bilibili: only the top-level code.
        let nested = Resp::fake(200, &[], r#"{"code":-400,"data":{"code":-10403}}"#);
        assert_eq!(
            judge(fp("bilibili_hmt", 0), &Ok(nested)).0,
            FpStatus::Missing
        );
        let top = Resp::fake(200, &[], r#"{"code": -10403,"message":"x"}"#);
        assert_eq!(judge(fp("bilibili_hmt", 0), &Ok(top)).0, FpStatus::Ok);
        // BBC: the result however it is spaced, in JSONP.
        let spaced = Resp::fake(200, &[], r#"JS_callbacks0({"result": "geolocation"});"#);
        assert_eq!(judge(fp("bbc_iplayer", 0), &Ok(spaced)).0, FpStatus::Ok);
        // Prime Video: the route, not the words in a query.
        let mut query = Resp::fake(200, &[], r#"{"currentTerritory":"US"}"#);
        query.url = "https://www.primevideo.com/help?next=/servicerestricted".to_owned();
        assert_eq!(judge(fp("prime_video", 0), &Ok(query)).0, FpStatus::Ok);
        let mut route = Resp::fake(200, &[], "");
        route.url = "https://www.primevideo.com/servicerestricted".to_owned();
        assert_eq!(judge(fp("prime_video", 0), &Ok(route)).0, FpStatus::Skipped);
    }

    #[test]
    fn only_recognised_request_errors_are_noise() {
        // Any other Abema 403 message is a changed answer, not noise.
        let unknown = Resp::fake(403, &[], r#"{"message":"service unavailable here"}"#);
        assert_eq!(judge(fp("abema", 0), &Ok(unknown)).0, FpStatus::Missing);
        // An unrecognised error, or one about the location, is a changed
        // answer that has to reach the missing-shape check.
        let unknown = Resp::fake(200, &[], r#"{"errors":[{"message":"validation"}]}"#);
        assert_eq!(judge(fp("disney", 0), &Ok(unknown)).0, FpStatus::Missing);
        let place = Resp::fake(
            200,
            &[],
            r#"{"errors":[{"message":"This location is not supported","extensions":{"code":"BAD_USER_INPUT"}}]}"#,
        );
        assert_eq!(judge(fp("disney", 0), &Ok(place)).0, FpStatus::Missing);
    }

    #[test]
    fn a_location_header_counts_only_on_a_redirect() {
        // The same header on a served page sent the client nowhere.
        let header_only = Resp::fake(
            200,
            &[("location", "https://claude.ai/app-unavailable-in-region")],
            "",
        );
        assert_ne!(
            judge(fp("claude", 1), &Ok(header_only)).0,
            FpStatus::Skipped
        );
    }

    #[test]
    fn graphql_query_locations_are_not_a_location_error() {
        // Its query line and column (`locations`) are not a location error.
        let located = Resp::fake(
            200,
            &[],
            r#"{"errors":[{"message":"validation","locations":[{"line":1,"column":12}],"extensions":{"code":"GRAPHQL_VALIDATION_FAILED"}}]}"#,
        );
        assert_eq!(
            judge(fp("disney", 0), &Ok(located)).0,
            FpStatus::Inconclusive
        );
        let refused = Resp::fake(
            200,
            &[],
            r#"{"errors":[{"message":"Not available in your location","extensions":{"code":"GRAPHQL_VALIDATION_FAILED"}}]}"#,
        );
        assert_ne!(
            judge(fp("disney", 0), &Ok(refused)).0,
            FpStatus::Inconclusive
        );
    }

    #[test]
    fn fingerprints_judge_service_specific_answers() {
        // A device error is the request refused, not a region answer.
        let other = Resp::fake(403, &[], r#"{"message":"invalid device"}"#);
        assert_eq!(judge(fp("abema", 0), &Ok(other)).0, FpStatus::Inconclusive);
        let changed = Resp::fake(200, &[], r#"{"country":"JP"}"#);
        assert_eq!(judge(fp("abema", 0), &Ok(changed)).0, FpStatus::Missing);
        // Disney+: a GraphQL request error or a 5xx says nothing about the
        // region; a non-2xx that carries the field is not the recorded
        // shape, so it counts as missing.
        let gql = Resp::fake(
            200,
            &[],
            r#"{"errors":[{"message":"validation","extensions":{"code":"GRAPHQL_VALIDATION_FAILED"}}]}"#,
        );
        assert_eq!(judge(fp("disney", 0), &Ok(gql)).0, FpStatus::Inconclusive);
        let down = Resp::fake(503, &[], r#"{"inSupportedLocation":true}"#);
        assert_eq!(judge(fp("disney", 0), &Ok(down)).0, FpStatus::Inconclusive);
        let denied = Resp::fake(403, &[], r#"{"inSupportedLocation":true}"#);
        assert_eq!(judge(fp("disney", 0), &Ok(denied)).0, FpStatus::Missing);
        let session = Resp::fake(
            200,
            &[],
            r#"{"extensions":{"sdk":{"session":{"inSupportedLocation":true}}}}"#,
        );
        assert_eq!(judge(fp("disney", 0), &Ok(session.clone())).0, FpStatus::Ok);
        // A matching prefix of a cut body proves nothing: the rest may
        // contradict it.
        let mut cut = session;
        cut.truncated = true;
        assert_eq!(judge(fp("disney", 0), &Ok(cut)).0, FpStatus::Inconclusive);
        // Claude: the redirect to the unavailable page is the refused side's
        // answer (a runner in a refused region), not a missing served app.
        let gone = Resp::fake(
            307,
            &[("location", "https://claude.ai/app-unavailable-in-region")],
            "",
        );
        assert_eq!(judge(fp("claude", 1), &Ok(gone)).0, FpStatus::Skipped);
        let odd = Resp::fake(404, &[], "");
        assert_eq!(judge(fp("claude", 1), &Ok(odd)).0, FpStatus::Missing);
        // A redirect off Claude's own site is not the served app, as in the
        // live check; its sign-in page is.
        let away = Resp::fake(302, &[("location", "https://example.org/login")], "");
        assert_eq!(judge(fp("claude", 1), &Ok(away)).0, FpStatus::Missing);
        let login = Resp::fake(302, &[("location", "/login")], "");
        assert_eq!(judge(fp("claude", 1), &Ok(login)).0, FpStatus::Ok);
        // Disney+: the session flag must be a boolean, as the check reads it,
        // and only `true` is the allowed side.
        let null = Resp::fake(
            200,
            &[],
            r#"{"extensions":{"sdk":{"session":{"inSupportedLocation":null}}}}"#,
        );
        assert_eq!(judge(fp("disney", 0), &Ok(null)).0, FpStatus::Missing);
        let no = Resp::fake(
            200,
            &[],
            r#"{"extensions":{"sdk":{"session":{"inSupportedLocation":false}}}}"#,
        );
        // An unsupported location is the check's refusal: it never confirms
        // the allowed side.
        assert_eq!(judge(fp("disney", 0), &Ok(no)).0, FpStatus::Skipped);
        // Windsurf: /restricted after redirects is the refused side.
        let mut ws = Resp::fake(200, &[], "<html>");
        ws.url = "https://windsurf.com/restricted".to_owned();
        assert_eq!(judge(fp("windsurf", 0), &Ok(ws)).0, FpStatus::Skipped);
        // Prime Video: the refusal redirect is the refused side.
        let mut pv = Resp::fake(200, &[], r#""currentTerritory":"US""#);
        pv.url = "https://www.primevideo.com/servicerestricted".to_owned();
        assert_eq!(judge(fp("prime_video", 0), &Ok(pv)).0, FpStatus::Skipped);
        // Bilibili: the refusal code however the JSON is spaced.
        let bili = Resp::fake(200, &[], r#"{"code": -10403,"message":"x"}"#);
        assert_eq!(judge(fp("bilibili_tw", 0), &Ok(bili)).0, FpStatus::Ok);
        let bili_other = Resp::fake(200, &[], r#"{"code":-104030}"#);
        assert_eq!(
            judge(fp("bilibili_tw", 0), &Ok(bili_other)).0,
            FpStatus::Missing
        );
        // Recorded refusals from a refused exit are the other side's answer.
        let openai_refused = Resp::fake(
            403,
            &[],
            r#"{"error":{"code":"unsupported_country_region_territory"}}"#,
        );
        assert_eq!(
            judge(fp("openai_api", 1), &Ok(openai_refused)).0,
            FpStatus::Skipped
        );
        let anthropic_refused = Resp::fake(
            403,
            &[],
            r#"{"type":"error","error":{"type":"forbidden","message":"Request not allowed"}}"#,
        );
        assert_eq!(
            judge(fp("anthropic_api", 1), &Ok(anthropic_refused)).0,
            FpStatus::Skipped
        );
        let served_refusal = Resp::fake(200, &[], "<h1>App unavailable in region</h1>");
        assert_eq!(
            judge(fp("claude", 1), &Ok(served_refusal)).0,
            FpStatus::Skipped
        );
        let mut pv_body = Resp::fake(
            200,
            &[],
            r#""currentTerritory":"HK","isServiceRestricted":true"#,
        );
        pv_body.url = "https://www.primevideo.com/".to_owned();
        assert_eq!(
            judge(fp("prime_video", 0), &Ok(pv_body)).0,
            FpStatus::Skipped
        );
        // A human-verification page is no answer at all.
        let human = Resp::fake(403, &[], "<title>Verify you are human</title>");
        assert_eq!(
            judge(fp("openai_api", 1), &Ok(human)).0,
            FpStatus::Inconclusive
        );
        // A body cut at the cap may hold the shape past the cut.
        let mut cut = Resp::fake(200, &[], "fl=1\nip=203.0.113.7\n");
        cut.truncated = true;
        assert_eq!(
            judge(fp("openai_api", 0), &Ok(cut)).0,
            FpStatus::Inconclusive
        );
        assert_eq!(
            judge(fp("openai_api", 1), &Ok(Resp::fake(408, &[], ""))).0,
            FpStatus::Inconclusive
        );
    }

    #[test]
    fn rule_status_aggregation() {
        let f = |s| FpReport {
            label: "x",
            side: Side::Allowed,
            request: String::new(),
            status: s,
            observed: None,
        };
        assert_eq!(
            rule_status(&[f(FpStatus::Ok), f(FpStatus::Ok)]),
            RuleStatus::Ok
        );
        assert_eq!(
            rule_status(&[f(FpStatus::Ok), f(FpStatus::Missing)]),
            RuleStatus::Stale
        );
        assert_eq!(
            rule_status(&[f(FpStatus::Ok), f(FpStatus::Inconclusive)]),
            RuleStatus::Inconclusive
        );
        assert_eq!(
            rule_status(&[f(FpStatus::Skipped)]),
            RuleStatus::Inconclusive
        );
        // An allowed-side shape skipped: the runner got the refusal, so the
        // allowed shape was never seen.
        assert_eq!(
            rule_status(&[f(FpStatus::Ok), f(FpStatus::Skipped)]),
            RuleStatus::Inconclusive
        );
        let refused_skip = FpReport {
            side: Side::Refused,
            ..f(FpStatus::Skipped)
        };
        assert_eq!(
            rule_status(&[f(FpStatus::Ok), refused_skip]),
            RuleStatus::Ok
        );
    }

    #[test]
    fn a_moved_policy_page_is_told_apart() {
        assert!(!moved(
            "https://docs.github.com/en/site-policy/x",
            "https://docs.github.com/en/site-policy/x/"
        ));
        assert!(!moved(
            "https://support.microsoft.com/en-US/a?b=1",
            "https://support.microsoft.com/en-us/a"
        ));
        assert!(moved(
            "https://support.microsoft.com/en-US/a",
            "https://support.microsoft.com/en-us/help"
        ));
        assert!(moved("https://docs.github.com/a", "https://github.com/a"));
        // Another scheme or port is another origin.
        assert!(moved(
            "https://docs.github.com/a",
            "http://docs.github.com/a"
        ));
        assert!(moved(
            "https://docs.github.com/a",
            "https://docs.github.com:8443/a"
        ));
        assert!(!moved(
            "https://docs.github.com/a",
            "https://docs.github.com:443/a"
        ));
    }

    #[test]
    fn report_summary_and_markdown() {
        let today = rules::parse_date("2026-12-17").unwrap();
        let mut changed = ListReport::new("openai", "https://example.test/list", 3);
        changed.status = ListStatus::Changed;
        changed.added = vec!["BN".into()];
        let mut inconclusive = ListReport::new("anthropic", "https://example.test/a", 3);
        inconclusive.detail = Some("403 WAF or bot challenge".into());
        let rule = RuleReport {
            id: "openai_api",
            verification: Verification::Verified,
            verified_at: "2026-12-15",
            age_days: Some(2),
            overdue: false,
            status: RuleStatus::Stale,
            fingerprints: vec![FpReport {
                label: "401 shape",
                side: Side::Allowed,
                request: "GET api.openai.com/v1/models".into(),
                status: FpStatus::Missing,
                observed: Some("401 {\"x\"|1}".into()),
            }],
        };
        let r = Report::assemble(
            today,
            Some(Runner {
                ip: "203.0.113.9".into(),
                loc: "US".into(),
            }),
            vec![changed, inconclusive],
            vec![rule],
        );
        assert!(r.drift);
        assert_eq!(
            (
                r.summary.lists_changed,
                r.summary.lists_inconclusive,
                r.summary.rules_stale
            ),
            (1, 1, 1)
        );
        let md = r.markdown();
        assert!(md.contains("## Unlock rule drift — 2026-12-17"));
        assert!(md.contains("| [openai](https://example.test/list) | changed | 3 → 0 | BN |"));
        assert!(md.contains("`openai_api` | stale"));
        assert!(md.contains("\\|"), "pipes in observed text are escaped");
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["schema"], SCHEMA);
        assert_eq!(json["lists"][0]["status"], "changed");
        assert_eq!(json["rules"][0]["fingerprints"][0]["status"], "missing");
        // Only inconclusive results: no drift, and the summary says the run
        // could not tell rather than that nothing changed.
        let quiet = Report::assemble(today, None, vec![ListReport::new("openai", "", 1)], vec![]);
        assert!(!quiet.drift);
        assert!(!quiet.markdown().contains("No drift found."));
        assert!(quiet.markdown().contains("Drift could not be determined"));
        let mut same = ListReport::new("openai", "", 1);
        same.status = ListStatus::Unchanged;
        let clean = Report::assemble(today, None, vec![same], vec![]);
        assert!(!clean.drift);
        assert!(clean.markdown().contains("No drift found."));
    }

    #[test]
    fn a_recorded_refusal_is_skipped_even_with_an_allowed_field() {
        // grok.com's refusal that also carries countryCode: the refusal.
        let grok = Resp::fake(
            200,
            &[],
            r#"{"countryCode":"RU"} This service is not available in your region"#,
        );
        assert_eq!(judge(fp("grok", 1), &Ok(grok)).0, FpStatus::Skipped);
        let realtime = Resp::fake(403, &[("cf-ray", "1")], "not available in your region");
        assert_eq!(judge(fp("grok", 2), &Ok(realtime)).0, FpStatus::Skipped);
        // Microsoft Copilot's refusal, with or without regionCode.
        for body in [
            r#"{"error":"Copilot isn't available in your region"}"#,
            r#"{"regionCode":"RU","message":"not yet available in your region"}"#,
        ] {
            let r = Resp::fake(200, &[], body);
            assert_eq!(
                judge(fp("copilot", 0), &Ok(r)).0,
                FpStatus::Skipped,
                "{body}"
            );
        }
        // Only a country code is the allowed shape.
        let ok = Resp::fake(200, &[], r#"{"regionCode":"US"}"#);
        assert_eq!(judge(fp("copilot", 0), &Ok(ok)).0, FpStatus::Ok);
        let empty = Resp::fake(200, &[], r#"{"regionCode":""}"#);
        assert_eq!(judge(fp("copilot", 0), &Ok(empty)).0, FpStatus::Missing);
        let placeholder = Resp::fake(200, &[], r#"{"regionCode":"XX"}"#);
        assert_eq!(
            judge(fp("copilot", 0), &Ok(placeholder)).0,
            FpStatus::Missing
        );
        // ChatGPT iOS: the refusal text at a listed status.
        let ios = Resp::fake(
            200,
            &[],
            r#"{"error":"unsupported_country_region_territory"}"#,
        );
        assert_eq!(judge(fp("chatgpt_ios", 0), &Ok(ios)).0, FpStatus::Skipped);
    }

    #[test]
    fn phrases_read_only_visible_text() {
        let old = "regions like China (excluding Hong Kong SAR) and embargoed markets, where Copilot is either not available or not supported.";
        // The visible wording changed; the old one survives only in a script
        // and a comment.
        let page = format!(
            "<p>Copilot is available everywhere.</p><script>var t = \"{old}\";</script><!-- {old} --><style>p{{}}</style>"
        );
        let rep = compare_list("copilot_microsoft", "", &set(&["CN"]), &page);
        assert_eq!(rep.status, ListStatus::Changed, "{rep:?}");
        assert_eq!(
            text_of("<p>a</p><script>b</script><!-- c --><p>d</p>"),
            "a d"
        );
    }

    #[test]
    fn lists_read_only_visible_markup() {
        let page = "<ul><li>Canada</li><li>Japan</li></ul><!-- <ul><li>France</li></ul> --><template><ul><li>Taiwan</li></ul></template><script>x='<li>Germany</li>'</script>";
        let parsed = parse_names(page);
        assert_eq!(parsed.codes, set(&["CA", "JP"]), "{parsed:?}");
    }

    #[test]
    fn name_lists_only_count_on_their_policy_page() {
        let src = "https://www.anthropic.com/supported-countries";
        assert!(lands_on_policy("anthropic", src, src));
        assert!(lands_on_policy(
            "anthropic",
            src,
            "https://www.anthropic.com/legal/supported-regions/"
        ));
        assert!(!lands_on_policy(
            "anthropic",
            src,
            "https://www.anthropic.com/news"
        ));
        // A move recorded for one list does not cover another.
        assert!(!lands_on_policy(
            "openai",
            "https://platform.openai.com/docs/supported-countries",
            "https://www.anthropic.com/legal/supported-regions"
        ));
    }

    #[test]
    fn lists_skip_navigation_and_pickers() {
        let page = include_str!("../tests/fixtures/drift/list-with-nav.html");
        let parsed = parse_names(page);
        assert_eq!(parsed.codes, set(&["CA", "JP"]), "{parsed:?}");
        assert!(parsed.unrecognised.is_empty(), "{parsed:?}");
    }
}
