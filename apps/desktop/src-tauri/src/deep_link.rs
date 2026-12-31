use serde::Serialize;
use zephyr_kernel::KernelKind;

use crate::backend_event::BackendEvent;

/// Payload sent to the frontend when a deep link is received.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum DeepLinkPayload {
    InstallConfig(SubscriptionLink),
    KernelSwitch { kind: KernelKind },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubscriptionLink {
    pub url: String,
    pub name: String,
}

/// Maximum length for the `name` parameter in deep links.
const MAX_NAME_LEN: usize = 128;

/// Longest subscription URL (in bytes, after decoding) a deep link may carry.
/// Longer links are rejected whole; this only bounds memory, real subscription
/// links are far shorter.
const MAX_URL_LEN: usize = 8192;

/// Characters that could enable path traversal, injection, or invalid filenames.
const DANGEROUS_CHARS: &[char] = &[
    '.', '/', '\\', '\0', '\n', '\r',
    // Windows reserved filename characters (cross-platform safety)
    '<', '>', ':', '"', '|', '?', '*',
];

/// Sanitize the `name` parameter: replace dangerous characters, strip trailing
/// whitespace, prefix Windows reserved device names, and truncate.
fn sanitize_name(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| if DANGEROUS_CHARS.contains(&c) { '_' } else { c })
        .collect();
    // Remove trailing whitespace (invalid in Windows filenames)
    let trimmed = sanitized.trim_end();
    // Prefix underscore if result is a Windows reserved device name
    let result = match trimmed.to_ascii_uppercase().as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6"
        | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6"
        | "LPT7" | "LPT8" | "LPT9" => format!("_{trimmed}"),
        _ => trimmed.to_owned(),
    };
    // Truncate to MAX_NAME_LEN characters
    if result.chars().count() > MAX_NAME_LEN {
        result.chars().take(MAX_NAME_LEN).collect()
    } else {
        result
    }
}

/// Accept only the canonical family intent, before URL normalization can
/// hide extra path segments or control characters.
fn parse_deep_link(raw: &str) -> Result<DeepLinkPayload, DeepLinkRejection> {
    if let Some(id) = raw.strip_prefix("zephyr://kernel/switch?kind=") {
        let kind = KernelKind::ALL
            .into_iter()
            .find(|kind| kind.id() == id)
            .ok_or(DeepLinkRejection::Malformed)?;
        return Ok(DeepLinkPayload::KernelSwitch { kind });
    }
    parse_subscription(raw).map(DeepLinkPayload::InstallConfig)
}

/// Why a `clash://` link was not imported. Reported in the log so a click
/// that does nothing can be diagnosed; never carries the link itself, which
/// may hold a subscription token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeepLinkRejection {
    /// Not a parseable `clash://<action>` link.
    Malformed,
    /// The link has no `url` parameter.
    MissingUrl,
    /// The `url` parameter is longer than [`MAX_URL_LEN`] bytes.
    UrlTooLong,
    /// The `url` parameter is not an `http(s)://` address with a host.
    UrlNotHttp,
    /// The `url` parameter carries a user name or password before the host
    /// (`https://trusted.example@other.example/`), which lets a link show one
    /// site at the start of the import prompt while downloading from another.
    UrlHasUserInfo,
}

impl std::fmt::Display for DeepLinkRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed => f.write_str("not a valid clash://<action> link"),
            Self::MissingUrl => f.write_str("no url parameter"),
            Self::UrlTooLong => write!(f, "subscription url longer than {MAX_URL_LEN} bytes"),
            Self::UrlNotHttp => f.write_str("subscription url is not an http(s) address"),
            Self::UrlHasUserInfo => {
                f.write_str("subscription url has a user name or password before the host")
            }
        }
    }
}

/// Parse a `clash://install-config?url=<encoded>&name=<encoded>` deep link.
///
/// Rejects the link if it is malformed, has no `url` parameter, or that
/// parameter is longer than [`MAX_URL_LEN`] bytes, not `http://` /
/// `https://`, or carries user info (`user:pass@`) before the host.
///
/// S6: Uses `url::Url::parse()` for protocol validation instead of `starts_with`.
/// S3: Sanitizes the `name` parameter to prevent path traversal attacks.
///
/// # Errors
///
/// Returns why the link was rejected.
fn parse_subscription(raw: &str) -> Result<SubscriptionLink, DeepLinkRejection> {
    let Ok(parsed) = url::Url::parse(raw) else {
        return Err(DeepLinkRejection::Malformed);
    };

    // S6: Only accept clash:// scheme (validated via url crate)
    if parsed.scheme() != "clash" || parsed.host_str() != Some("install-config") {
        return Err(DeepLinkRejection::Malformed);
    }

    let params = parsed.query_pairs();

    let mut url_val = None;
    let mut name_val = String::new();

    for (key, value) in params {
        match key.as_ref() {
            "url" => url_val = Some(value.into_owned()),
            "name" => name_val = value.into_owned(),
            _ => {}
        }
    }

    let url = url_val.ok_or(DeepLinkRejection::MissingUrl)?;

    // Reject oversized links rather than truncating them: a shortened URL is
    // a different destination (a signed link can lose its signature yet still
    // parse), so the dialog and the download would use the wrong address.
    if url.len() > MAX_URL_LEN {
        return Err(DeepLinkRejection::UrlTooLong);
    }

    // Security: only allow http:// or https:// via proper URL parsing.
    let Ok(target) = url::Url::parse(&url) else {
        return Err(DeepLinkRejection::UrlNotHttp);
    };
    // Additional validation: ensure the URL has a valid host
    if (target.scheme() != "http" && target.scheme() != "https") || target.host().is_none() {
        return Err(DeepLinkRejection::UrlNotHttp);
    }
    // The import prompt shows the raw address and the downloader connects to
    // the host after `@`: `https://trusted.example@other.example/sub` reads
    // as trusted.example yet fetches from other.example, and a long user
    // name pushes the real host out of view. Clicked links get no user info.
    if !target.username().is_empty() || target.password().is_some() {
        return Err(DeepLinkRejection::UrlHasUserInfo);
    }

    // S3: Sanitize name parameter
    let name = sanitize_name(&name_val);

    Ok(SubscriptionLink { url, name })
}

/// Links waiting for the main page. The queue keeps every link until the
/// page takes it: an event dispatched into a page that is loading, reloading
/// or tearing down its listener would otherwise be dropped, and an event
/// carries no acknowledgement. The event only tells the page to come and
/// take what is waiting; a new page takes it once its listener is up.
///
/// Rejection warnings wait here too: a link that opens Zephyr is rejected
/// during setup, before the page listens for log events, and the Logs page
/// would never see why the click did nothing. The page gets them when it
/// next takes links.
#[derive(Debug, Default)]
struct DeepLinkQueue {
    pending: Vec<DeepLinkPayload>,
    rejections: Vec<BackendEvent>,
}

/// At most this many links (and, separately, rejection warnings) wait for the
/// page; older ones are dropped first.
const MAX_PENDING: usize = 8;

fn push_bounded<T>(list: &mut Vec<T>, item: T) {
    if list.len() >= MAX_PENDING {
        list.remove(0);
    }
    list.push(item);
}

impl DeepLinkQueue {
    fn push(&mut self, payload: DeepLinkPayload) {
        push_bounded(&mut self.pending, payload);
    }

    fn push_rejection(&mut self, warning: BackendEvent) {
        push_bounded(&mut self.rejections, warning);
    }

    /// Hands out every waiting rejection warning, oldest first.
    fn take_rejections(&mut self) -> Vec<BackendEvent> {
        std::mem::take(&mut self.rejections)
    }

    /// Hands out the oldest link only: the rest stay here while the page
    /// asks about this one, so a page that closes or reloads mid-prompt
    /// leaves them for the next page. The link being asked about is not
    /// offered again after such a reload; the user opens it once more.
    fn take(&mut self) -> Vec<DeepLinkPayload> {
        if self.pending.is_empty() {
            Vec::new()
        } else {
            vec![self.pending.remove(0)]
        }
    }
}

static QUEUE: std::sync::Mutex<DeepLinkQueue> = std::sync::Mutex::new(DeepLinkQueue {
    pending: Vec::new(),
    rejections: Vec::new(),
});

fn queue() -> std::sync::MutexGuard<'static, DeepLinkQueue> {
    QUEUE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Called by the page when its `deep-link` listener is registered, on every
/// `deep-link` event, and after handling each link; returns the oldest link
/// waiting (at most one), or nothing once the queue is empty. Waiting
/// rejection warnings go to the page's log listener first.
#[tauri::command]
#[must_use]
#[allow(clippy::needless_pass_by_value)] // Tauri hands commands the handle by value
pub fn take_pending_deep_links(app: tauri::AppHandle) -> Vec<DeepLinkPayload> {
    let (rejections, links) = {
        let mut queue = queue();
        (queue.take_rejections(), queue.take())
    };
    for warning in &rejections {
        crate::backend_event::emit_to_main(&app, "backend-event", warning);
    }
    links
}

pub(crate) fn deliver(app: &tauri::AppHandle, payload: DeepLinkPayload) {
    queue().push(payload);
    crate::backend_event::emit_to_main(app, "deep-link", ());
}

/// Whether a command-line argument is a `clash://` link. Schemes are
/// case-insensitive, so `CLASH://` from a launcher counts too.
#[must_use]
pub fn is_deep_link(arg: &str) -> bool {
    const PREFIX: &str = "clash://";
    arg.starts_with("zephyr://")
        || arg
            .get(..PREFIX.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(PREFIX))
}

/// Check command-line arguments for deep link URLs.
///
/// The installers register `clash://` (see `plugins.deep-link` in
/// `tauri.conf.json`): Windows and Linux start Zephyr with the link as an
/// argument, and a second launch hands its arguments to the running one
/// through the single-instance plugin. macOS delivers links as
/// `RunEvent::Opened` instead.
pub fn handle_cli_deep_links(app: &tauri::AppHandle) {
    // `args_os`: `args` panics on an argument that is not valid Unicode.
    for arg in std::env::args_os().filter_map(|arg| arg.into_string().ok()) {
        if is_deep_link(&arg) {
            emit_deep_link(app, &arg);
        }
    }
}

/// Queue a deep link for the main page and tell the page to take it, or log
/// why it was rejected so the click is not silently lost: the warning goes to
/// stderr and the app log at once, and waits for the page's Logs view like a
/// link would.
/// Can be called from any context where we have an `AppHandle`.
pub fn emit_deep_link(app: &tauri::AppHandle, raw_url: &str) {
    match parse_deep_link(raw_url) {
        Ok(payload) => deliver(app, payload),
        Err(reason) => {
            let warning = rejection(reason);
            crate::backend_event::record_backend_event(&warning);
            queue().push_rejection(warning);
            crate::backend_event::emit_to_main(app, "deep-link", ());
        }
    }
}

fn rejection(reason: DeepLinkRejection) -> BackendEvent {
    use crate::backend_event::{codes, BackendModule};
    let code = match reason {
        DeepLinkRejection::Malformed => codes::SYS_DEEP_LINK_REJECTED,
        DeepLinkRejection::MissingUrl => codes::SYS_LINK_MISSING_URL,
        DeepLinkRejection::UrlTooLong => codes::SYS_LINK_TOO_LONG,
        DeepLinkRejection::UrlNotHttp => codes::SYS_LINK_NOT_HTTP,
        DeepLinkRejection::UrlHasUserInfo => codes::SYS_LINK_USER_INFO,
    };
    BackendEvent::warn(BackendModule::System, code, reason)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn oversized_subscription_url_is_rejected_not_truncated() {
        let base = "https://example.com/sub?token=";
        let fits = format!("{base}{}", "a".repeat(MAX_URL_LEN - base.len()));
        let raw = format!("clash://install-config?url={fits}&name=x");
        let payload = parse_subscription(&raw).unwrap();
        assert_eq!(payload.url, fits);

        let too_long = format!("{fits}b");
        let raw = format!("clash://install-config?url={too_long}&name=x");
        assert_eq!(
            parse_subscription(&raw).map(|p| p.url),
            Err(DeepLinkRejection::UrlTooLong)
        );
        // The logged reason names the limit, never the link (it may hold a token).
        assert_eq!(
            DeepLinkRejection::UrlTooLong.to_string(),
            "subscription url longer than 8192 bytes"
        );

        // Percent-encoded input counts after decoding: `%61` is one byte.
        let encoded = format!("{base}{}", "%61".repeat(MAX_URL_LEN - base.len()));
        let raw = format!("clash://install-config?url={encoded}");
        assert_eq!(parse_subscription(&raw).map(|p| p.url), Ok(fits));
    }

    fn link(name: &str) -> DeepLinkPayload {
        DeepLinkPayload::InstallConfig(SubscriptionLink {
            url: "https://example.com/sub".to_owned(),
            name: name.to_owned(),
        })
    }

    #[test]
    fn links_wait_until_taken_and_come_out_in_order() {
        let mut q = DeepLinkQueue::default();
        q.push(link("a"));
        q.push(link("b"));
        assert_eq!(q.take(), [link("a")]);
        assert_eq!(q.take(), [link("b")]);
        assert!(q.take().is_empty());
        q.push(link("c"));
        assert_eq!(q.take().len(), 1);
    }

    #[test]
    fn rejection_warnings_wait_for_the_page_apart_from_links() {
        let mut q = DeepLinkQueue::default();
        q.push_rejection(rejection(DeepLinkRejection::MissingUrl));
        q.push(link("a"));
        q.push_rejection(rejection(DeepLinkRejection::UrlNotHttp));
        let messages: Vec<_> = q
            .take_rejections()
            .into_iter()
            .map(|w| serde_json::to_value(w).unwrap()["message"].clone())
            .collect();
        assert_eq!(
            messages,
            [
                "Subscription link has no URL.",
                "Subscription URL must use HTTP or HTTPS.",
            ]
        );
        // Each warning reaches the page once; links are not consumed with them.
        assert!(q.take_rejections().is_empty());
        assert_eq!(q.take().len(), 1);

        for _ in 0..(MAX_PENDING + 2) {
            q.push_rejection(rejection(DeepLinkRejection::Malformed));
        }
        assert_eq!(q.take_rejections().len(), MAX_PENDING);
    }

    #[test]
    fn only_the_newest_links_are_kept() {
        let mut q = DeepLinkQueue::default();
        for i in 0..(MAX_PENDING + 2) {
            q.push(link(&i.to_string()));
        }
        assert_eq!(q.pending.len(), MAX_PENDING);
        assert_eq!(q.take(), [link("2")]);
        assert_eq!(q.pending.len(), MAX_PENDING - 1);
    }

    #[test]
    fn only_a_family_can_cross_the_switch_link_boundary() {
        for kind in KernelKind::ALL {
            let raw = format!("zephyr://kernel/switch?kind={}", kind.id());
            let request = parse_deep_link(&raw).unwrap();
            assert_eq!(
                serde_json::to_value(request).unwrap(),
                serde_json::json!({
                    "action": "kernel-switch", "kind": kind.id()
                })
            );
            for extra in [
                "&kind=xray",
                "&path=/tmp",
                "&args=1",
                "&url=x",
                "&grant=1",
                "#a",
                "\n",
            ] {
                assert!(parse_deep_link(&format!("{raw}{extra}")).is_err());
            }
        }
        for raw in [
            "zephyr://kernel/switch?kind=other",
            "zephyr://kernel/switch?kind=",
            "zephyr://a@kernel/switch?kind=xray",
            "zephyr://kernel/a/../switch?kind=xray",
            "clash://kernel-switch?url=https://example.com&kind=xray",
        ] {
            assert!(parse_deep_link(raw).is_err());
        }
    }

    #[test]
    fn deep_link_arguments_are_recognised_in_any_case() {
        assert!(is_deep_link(
            "clash://install-config?url=https%3A%2F%2Fa.example%2Fs"
        ));
        assert!(is_deep_link(
            "CLASH://install-config?url=https%3A%2F%2Fa.example%2Fs"
        ));
        assert!(!is_deep_link("clash:/install-config"));
        assert!(!is_deep_link("--minimized"));
        assert!(!is_deep_link("cl"));
        assert!(!is_deep_link("é".repeat(8).as_str()));
        let upper =
            parse_subscription("CLASH://install-config?url=https%3A%2F%2Fa.example%2Fs").unwrap();
        assert_eq!(upper.url, "https://a.example/s");
    }

    #[test]
    fn test_parse_valid_deep_link() {
        let url = "clash://install-config?url=https%3A%2F%2Fexample.com%2Fsub&name=MySub";
        let payload = parse_deep_link(url).unwrap();
        assert_eq!(payload, link("MySub"));
        assert_eq!(
            serde_json::to_value(payload).unwrap(),
            serde_json::json!({
                "action": "install-config", "url": "https://example.com/sub", "name": "MySub"
            })
        );
    }

    #[test]
    fn test_parse_rejects_non_http() {
        let url = "clash://install-config?url=ftp%3A%2F%2Fevil.com&name=Bad";
        assert_eq!(
            parse_subscription(url).map(|p| p.url),
            Err(DeepLinkRejection::UrlNotHttp)
        );
    }

    #[test]
    fn test_parse_rejects_user_info() {
        for target in [
            "https%3A%2F%2Ftrusted.example%40other.example%2Fsub",
            "https%3A%2F%2Fuser%3Apass%40example.com%2Fsub",
            "https%3A%2F%2F%3Apass%40example.com%2Fsub",
            "http%3A%2F%2Fuser%40example.com",
        ] {
            let link = format!("clash://install-config?url={target}");
            assert_eq!(
                parse_subscription(&link).map(|p| p.url),
                Err(DeepLinkRejection::UrlHasUserInfo),
                "{target}"
            );
        }
        // An `@` in the path or query is not user info.
        let link = "clash://install-config?url=https%3A%2F%2Fexample.com%2Fsub%3Fmail%3Da%40b.c";
        assert_eq!(
            parse_subscription(link).map(|p| p.url),
            Ok("https://example.com/sub?mail=a@b.c".to_owned())
        );
    }

    #[test]
    fn test_parse_rejects_wrong_scheme() {
        let url = "http://install-config?url=https://example.com&name=Bad";
        assert_eq!(
            parse_subscription(url).map(|p| p.url),
            Err(DeepLinkRejection::Malformed)
        );
    }

    #[test]
    fn test_parse_missing_url_param() {
        let url = "clash://install-config?name=NoUrl";
        assert_eq!(
            parse_subscription(url).map(|p| p.url),
            Err(DeepLinkRejection::MissingUrl)
        );
    }

    #[test]
    fn test_sanitize_name_path_traversal() {
        assert_eq!(sanitize_name("../../../etc/passwd"), "_________etc_passwd");
    }

    #[test]
    fn test_sanitize_name_null_and_newlines() {
        assert_eq!(sanitize_name("foo\0bar\nbaz\rcar"), "foo_bar_baz_car");
    }

    #[test]
    fn test_sanitize_name_truncation() {
        let long_name = "a".repeat(200);
        let sanitized = sanitize_name(&long_name);
        assert_eq!(sanitized.chars().count(), 128);
    }

    #[test]
    fn test_sanitize_name_backslash() {
        assert_eq!(sanitize_name("foo\\bar"), "foo_bar");
    }

    // ── parse_deep_link tests (migrated from lib_test.rs) ──────────────────

    #[test]
    fn test_parse_deep_link_basic() {
        let result = parse_subscription(
            "clash://install-config?url=https://example.com/config.yaml&name=test",
        )
        .unwrap();
        assert_eq!(result.url, "https://example.com/config.yaml");
        assert_eq!(result.name, "test");
    }

    #[test]
    fn test_parse_deep_link_url_only() {
        let result =
            parse_subscription("clash://install-config?url=https://example.com/config.yaml")
                .unwrap();
        assert_eq!(result.url, "https://example.com/config.yaml");
        assert!(result.name.is_empty());
    }

    #[test]
    fn test_parse_deep_link_with_encoded_chars() {
        let result = parse_subscription(
            "clash://install-config?url=https%3A%2F%2Fexample.com%2Fconfig.yaml&name=my%20config",
        )
        .unwrap();
        assert_eq!(result.url, "https://example.com/config.yaml");
        assert_eq!(result.name, "my config");
    }

    #[test]
    fn test_parse_deep_link_missing_url() {
        let result = parse_deep_link("clash://install-config?name=test");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_deep_link_empty() {
        let result = parse_deep_link("");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_deep_link_invalid_scheme() {
        let result = parse_deep_link("https://example.com");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_deep_link_multiple_params() {
        let result = parse_subscription(
            "clash://install-config?url=https://example.com/config.yaml&name=test&extra=value",
        )
        .unwrap();
        assert_eq!(result.url, "https://example.com/config.yaml");
        assert_eq!(result.name, "test");
    }

    // -- Snapshot tests for name sanitization ------------------------------

    #[test]
    fn snapshot_sanitize_name_normal() {
        insta::assert_snapshot!(sanitize_name("My Subscription"));
    }

    #[test]
    fn snapshot_sanitize_name_path_traversal() {
        insta::assert_snapshot!(sanitize_name("../../../etc/passwd"));
    }

    #[test]
    fn snapshot_sanitize_name_dangerous_chars() {
        insta::assert_snapshot!(sanitize_name("test<>:\"|?*\0"));
    }

    #[test]
    fn snapshot_sanitize_name_long_name() {
        insta::assert_snapshot!(sanitize_name(&"A".repeat(200)));
    }

    #[test]
    fn snapshot_sanitize_name_reserved_con() {
        insta::assert_snapshot!(sanitize_name("CON"));
    }

    #[test]
    fn snapshot_sanitize_name_reserved_nul_lower() {
        insta::assert_snapshot!(sanitize_name("nul"));
    }

    #[test]
    fn snapshot_sanitize_name_trailing_spaces() {
        insta::assert_snapshot!(sanitize_name("test  "));
    }
}
