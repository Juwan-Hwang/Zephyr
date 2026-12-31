use crate::core_manager::core::ProxyEndpoint;
use crate::core_manager::{self, MihomoState};
use flate2::read::GzDecoder;
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::io::Read as _;
use std::time::{Duration, Instant};
use tauri::{command, Manager as _, State, Window};

// ── Pure helper functions ────────────────────────────────────────────────

/// Strip a leading 'v' or 'V' prefix from a version tag.
#[must_use]
fn strip_version_prefix(tag: &str) -> &str {
    tag.strip_prefix('v')
        .or_else(|| tag.strip_prefix('V'))
        .unwrap_or(tag)
}

#[derive(Debug, Deserialize, Serialize)]
pub struct UpdateInfo {
    pub version: String,
    pub download_url: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    assets: Vec<GithubAsset>,
    body: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    digest: Option<String>,
}

/// Extract a valid SHA256 hex hash from a GitHub API digest string (e.g. `"sha256:abc…"`).
/// Returns `None` if the digest is missing, malformed, or not SHA256.
#[must_use]
fn parse_digest(digest: &str) -> Option<String> {
    let hash = digest.strip_prefix("sha256:")?;
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit())).then(|| hash.to_lowercase())
}

/// In-memory cache of asset digests from the last successful REST API fetch.
///
/// Populated by [`fetch_latest_release`] when the API path wins, so that
/// [`get_expected_sha256`] can look up the hash without a second API call
/// (which may be rate-limited at 60 req/hour unauthenticated).
type DigestCache = Option<(String, Vec<(String, String)>)>;
static DIGEST_CACHE: std::sync::Mutex<DigestCache> = std::sync::Mutex::new(None);

/// Store all asset digests from a release into the in-memory cache.
fn cache_digests(release: &GithubRelease) {
    let digests: Vec<(String, String)> = release
        .assets
        .iter()
        .filter_map(|a| {
            a.digest
                .as_ref()
                .and_then(|d| parse_digest(d).map(|h| (a.name.clone(), h)))
        })
        .collect();
    if !digests.is_empty() {
        if let Ok(mut cache) = DIGEST_CACHE.lock() {
            *cache = Some((release.tag_name.clone(), digests));
        }
    }
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpdateComponent {
    /// Mihomo core binary update.
    Core,
    /// `GeoIP` + `GeoSite` database update.
    GeoData,
    /// Zephyr client (app) self-update.
    Client,
}

#[derive(Clone, Serialize)]
struct CoreDownloadStatus {
    /// Which component is being updated.
    #[serde(skip_serializing_if = "Option::is_none")]
    component: Option<UpdateComponent>,
    status_text: String,
    progress: u8,
}

const MIHOMO_RELEASE_API: &str = "https://api.github.com/repos/MetaCubeX/mihomo/releases/latest";
const MIHOMO_ATOM_FEED: &str = "https://github.com/MetaCubeX/mihomo/releases.atom";

/// Trusted hosts for core updates - GitHub only for security
const TRUSTED_HOSTS: [&str; 3] = [
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
];

fn current_platform_tags() -> Result<(&'static str, &'static str), String> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let os_tag = match os {
        "windows" => "windows",
        "macos" => "darwin",
        "linux" => "linux",
        "freebsd" => "freebsd",
        "openbsd" => "openbsd",
        "netbsd" => "netbsd",
        "dragonfly" => "dragonfly",
        _ => return Err(format!("Unsupported OS: {os}")),
    };
    let arch_tag = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "arm" => "armv7",
        "mips" => "mips-softfloat",
        "mips64" => "mips64",
        "mips64el" => "mips64le",
        "mipsel" => "mipsle-hardfloat",
        "riscv64" => "riscv64",
        "s390x" => "s390x",
        "loongarch64" => "loongarch64",
        _ => return Err(format!("Unsupported ARCH: {arch}")),
    };
    Ok((os_tag, arch_tag))
}

/// A reqwest error with its whole source chain.
///
/// reqwest's own message is only the outermost layer ("error sending request
/// for url (...)"), which says nothing about *why*: the DNS failure, refused
/// connection, TLS error or timeout underneath is in `source()`. Update errors
/// are shown to the user verbatim, so they carry the full chain.
fn error_chain(e: &reqwest::Error) -> String {
    core_manager::core::fetch_util::format_error_chain(e)
}

/// The HTTP clients used for update traffic.
///
/// Two routes, tried in order:
///
/// 1. **Direct**, which is what every update request did before the managed
///    proxy was introduced, and which still works whenever the network reaches
///    GitHub on its own.
/// 2. **Via the app's own core**, only when the direct route fails. This is what
///    makes updating possible on a network where only the proxy reaches GitHub.
///    Direct-first matters: routing updates exclusively through the core would
///    mean a dead or blocked node — exactly when a user may need an update —
///    also blocks updating.
///
/// Ambient and environment proxies are never used on either route: an
/// `ALL_PROXY` value can be set by unrelated local software, and the loopback
/// drain request in particular must not be routable through one.
#[derive(Clone)]
pub(crate) struct UpdateClients {
    direct: reqwest::Client,
    via_core: Option<reqwest::Client>,
}

impl UpdateClients {
    /// Issue a GET over the direct route, falling back to the managed core when
    /// the direct route cannot be used.
    ///
    /// Two triggers, matching what the subscription download path already does:
    ///
    /// - The request failed outright (DNS, connect, TLS, timeout).
    /// - The response is a 5xx: middleboxes answer blocked GitHub traffic with
    ///   502/503/504, and the subscription path retries every non-4xx status.
    /// - The response carries a *route-dependent* status. GitHub answers 403/407/
    ///   408/429/451 to some networks for reasons that have nothing to do with
    ///   the resource — a regional block or a CDN policy decision is exactly the
    ///   situation the managed core exists to route around — so retrying through
    ///   it recovers. Deterministic answers (a genuine 404, a 4xx from a bad
    ///   path) are left alone: retrying those would only repeat them.
    ///
    /// The direct response is returned untouched when there is no managed-core
    /// client, so callers still see the real status and can report it.
    async fn get(&self, url: &str) -> Result<reqwest::Response, String> {
        let direct = self.direct.get(url).send().await;
        let Some(core_client) = &self.via_core else {
            return direct.map_err(|e| error_chain(&e));
        };
        let direct_failure = match direct {
            Ok(response)
                if !response.status().is_server_error()
                    && !core_manager::core::fetch_util::is_route_dependent_status(
                        response.status().as_u16(),
                    ) =>
            {
                return Ok(response);
            }
            Ok(response) => format!("direct request returned {}", response.status()),
            Err(e) => format!("direct request failed: {}", error_chain(&e)),
        };
        let response = core_client.get(url).send().await.map_err(|core_err| {
            format!(
                "{direct_failure}; via managed core: {}",
                error_chain(&core_err)
            )
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        // Both routes failed: keep the direct route's cause next to the core's
        // status, or a DNS/TLS failure would surface as a bare "HTTP 403".
        Err(format!(
            "{direct_failure}; via managed core returned {status}"
        ))
    }

    /// Re-issue a request through the managed core after a body transfer failed
    /// partway through.
    ///
    /// Always the core, whichever route served the failed body: a body served
    /// by the core means the direct route had already failed (that is the only
    /// way [`Self::get`] reaches the core), so retrying direct would only repeat
    /// that failure; a body served directly gets the core as its alternative.
    /// The retry starts from zero, so the caller must discard what it wrote.
    async fn retry_via_core(&self, url: &str) -> Result<reqwest::Response, String> {
        let Some(core_client) = &self.via_core else {
            return Err("no managed-core route available".to_owned());
        };
        core_client
            .get(url)
            .send()
            .await
            .map_err(|e| format!("retry via managed core failed: {}", error_chain(&e)))
    }

    /// Fetch a URL and read the whole body, retrying once through the core if
    /// the transfer fails *after* the headers arrived.
    ///
    /// [`Self::get`] only decides once the headers are in, so a body
    /// that resets or stalls between them got no fallback at all: the update check
    /// simply failed, having never tried the route that would have worked. The
    /// streamed asset path got this treatment when the mid-transfer retry was added;
    /// these responses are a few kilobytes rather than tens of megabytes, but the
    /// shape of the failure is the same and the fix is the same.
    ///
    /// One retry, like the asset path — a body that fails on both routes is a real
    /// failure, not a route problem. Bodies are capped at [`METADATA_MAX_BYTES`]
    /// on both routes.
    async fn get_text(&self, url: &str) -> Result<String, String> {
        self.get_text_capped(url, METADATA_MAX_BYTES).await
    }

    /// [`Self::get_text`] with a tighter body cap, so a small document (a
    /// signature) stops reading at its own limit instead of the metadata one.
    pub(crate) async fn get_text_capped(
        &self,
        url: &str,
        max_bytes: usize,
    ) -> Result<String, String> {
        let response = self.get(url).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        match read_text_capped(response, max_bytes).await {
            Ok(body) => Ok(body),
            Err(BodyError::Invalid(msg)) => Err(msg),
            Err(BodyError::Transfer(err)) if self.via_core.is_some() => {
                let retry = self
                    .retry_via_core(url)
                    .await
                    .map_err(|retry_err| format!("{err}; {retry_err}"))?;
                let retry_status = retry.status();
                if !retry_status.is_success() {
                    return Err(format!("{err}; retry returned status {retry_status}"));
                }
                read_text_capped(retry, max_bytes)
                    .await
                    .map_err(|retry_err| {
                        format!("{err}; retry body failed: {}", retry_err.message())
                    })
            }
            Err(BodyError::Transfer(err)) => Err(err),
        }
    }
}

/// Upper bound for an update-metadata body (release JSON, Atom feed, digest
/// files). Real bodies are kilobytes; this only stops a hostile or broken
/// upstream on either route from growing one without limit in memory.
const METADATA_MAX_BYTES: usize = 10 * 1024 * 1024;

enum BodyError {
    /// Too large or not UTF-8: a property of the body, retrying will not help.
    Invalid(String),
    /// The transfer failed after the headers; the other route may succeed.
    Transfer(String),
}

impl BodyError {
    fn message(self) -> String {
        match self {
            Self::Invalid(msg) | Self::Transfer(msg) => msg,
        }
    }
}

async fn read_text_capped(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<String, BodyError> {
    let too_large = || BodyError::Invalid(format!("response exceeds {max_bytes} bytes"));
    if response
        .content_length()
        .is_some_and(|len| usize::try_from(len).map_or(true, |n| n > max_bytes))
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(next) = stream.next().await {
        let chunk = next.map_err(|e| BodyError::Transfer(error_chain(&e)))?;
        if body.len() + chunk.len() > max_bytes {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|e| BodyError::Invalid(format!("invalid UTF-8 body: {e}")))
}

/// Upper bound for one geo database (`geoip.dat` / `geosite.dat`).
///
/// Real files are single-digit to low-double-digit megabytes; this is a backstop
/// against an endless response filling the disk, not a size expectation. It
/// matters because the streamed clients now carry a 30-minute transfer window
/// with a per-read timeout that resets on every successful read, so a server
/// that keeps trickling would otherwise be bounded by nothing at all. Matches
/// the release-asset ceiling, which these files never approach either.
const GEO_DATA_MAX_BYTES: u64 = 100 * 1024 * 1024;

/// Stream a response body into `dest_path` and fsync it, retrying once through
/// the managed core if the transfer fails at any point.
///
/// The retry truncates the partial file and restarts from zero (there is no
/// range resume), so the reported progress restarts too. A transfer that
/// connects, delivers a little and then stalls is exactly the case the
/// managed-core route exists for, so retrying after bytes were written is
/// intended.
///
/// `on_chunk` receives the running byte count, the known content length (0 when
/// unknown) and the computed progress font size.
async fn stream_asset_to_file(
    clients: &UpdateClients,
    url: &str,
    dest_path: &std::path::Path,
    max_size: u64,
    create_error: &str,
    mut on_chunk: impl FnMut(u64, u64, u8),
) -> Result<u64, String> {
    let mut response = clients
        .get(url)
        .await
        .map_err(|e| format!("Failed to download: {e}"))?;
    // Checked here, not only on the retried response: `get` returns a
    // non-success response as `Ok` when there is no managed-core client or when
    // the status is not route-dependent (a plain 404 or 500). Streaming that body
    // would write the error page to disk and let the caller fail later at
    // checksum verification with a misleading "SHA256 mismatch".
    let initial_status = response.status();
    if !initial_status.is_success() {
        return Err(format!("Download failed with status: {initial_status}"));
    }
    let mut attempt = 0;
    loop {
        // Taken per attempt: the retried response comes from another route and
        // carries its own length, which must pass the same ceiling.
        let total_size = response.content_length().unwrap_or(0);
        if total_size > max_size {
            let _ = tokio::fs::remove_file(dest_path).await;
            return Err(format!("Update package too large: {total_size} bytes"));
        }
        let mut downloaded = 0_u64;
        let mut stream = response.bytes_stream();
        // On a retry the first attempt's partial file is still on disk.
        let mut file = match tokio::fs::File::create(dest_path).await {
            Ok(file) => file,
            Err(e) => {
                let _ = tokio::fs::remove_file(dest_path).await;
                return Err(format!("{create_error}: {e}"));
            }
        };
        let mut stream_error: Option<String> = None;

        while let Some(item) = stream.next().await {
            let chunk = match item {
                Ok(c) => c,
                Err(e) => {
                    stream_error = Some(error_chain(&e));
                    break;
                }
            };
            downloaded += chunk.len() as u64;
            if downloaded > max_size {
                discard_partial_download(file, dest_path).await;
                return Err("Update package exceeded size limit".to_owned());
            }
            if let Err(e) = write_download_chunk(&mut file, &chunk).await {
                discard_partial_download(file, dest_path).await;
                return Err(format!("Failed to write chunk: {e}"));
            }
            let progress = if total_size > 0 {
                // Integer-only progress: ratio ∈ [0, 1000] maps to the download's share
                // [24, 80] of the whole step's progress
                let ratio_x1000 = downloaded
                    .checked_mul(1000)
                    .unwrap_or(0)
                    .checked_div(total_size)
                    .unwrap_or(0);
                let font_size = 24 + ((ratio_x1000 * 56) / 1000);
                u8::try_from(font_size).unwrap_or(52)
            } else {
                52
            };
            on_chunk(downloaded, total_size, progress);
        }

        match stream_error {
            None => {
                // fsync through this write handle: Windows' FlushFileBuffers
                // rejects a read-only handle, so callers must not reopen the
                // file just to sync it.
                if let Err(e) = file.sync_all().await {
                    discard_partial_download(file, dest_path).await;
                    return Err(format!("Failed to sync downloaded file: {e}"));
                }
                return Ok(downloaded);
            }
            Some(err) => {
                // Every path below deletes or recreates the file, and Windows
                // cannot delete one that is still open.
                drop(file);
                if attempt > 0 {
                    let _ = tokio::fs::remove_file(dest_path).await;
                    return Err(err);
                }
                // One retry through the managed core; `File::create` above
                // truncates the partial file, so nothing is spliced together.
                attempt += 1;
                match clients.retry_via_core(url).await {
                    Ok(retried) => {
                        let status = retried.status();
                        if !status.is_success() {
                            let _ = tokio::fs::remove_file(dest_path).await;
                            // Both halves: what triggered the fallback and what
                            // the fallback returned. Reporting only the status
                            // loses the reset or stall that caused this at all.
                            return Err(format!("{err}; retry returned status {status}"));
                        }
                        response = retried;
                    }
                    Err(retry_err) => {
                        let _ = tokio::fs::remove_file(dest_path).await;
                        return Err(format!("{err}; {retry_err}"));
                    }
                }
            }
        }
    }
}

/// Write one downloaded chunk and wait until it reached the file.
///
/// `tokio::fs::File` hands each write to a background thread and reports its
/// error on the next operation. The flush waits for that write, so a failure
/// belongs to this chunk, and no write still holds the handle when a caller
/// drops it to delete the file (Windows cannot delete an open file).
async fn write_download_chunk(file: &mut tokio::fs::File, chunk: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    file.write_all(chunk).await?;
    file.flush().await
}

/// Close a partial download and delete it. The handle is closed first:
/// Windows refuses to delete an open file.
async fn discard_partial_download(file: tokio::fs::File, path: &std::path::Path) {
    drop(file);
    let _ = tokio::fs::remove_file(path).await;
}

/// Run blocking file work (hashing, extracting, renaming) on the blocking
/// pool instead of an async worker. `what` names the step if the task dies.
async fn run_blocking<T: Send + 'static>(
    what: &str,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|e| Err(format!("{what} failed: {e}")))
}

/// Pass `result` on, deleting the unverified download at `path` first when it
/// failed.
async fn remove_on_err<T>(result: Result<T, String>, path: &std::path::Path) -> Result<T, String> {
    if result.is_err() {
        let _ = tokio::fs::remove_file(path).await;
    }
    result
}

/// SHA256 check of a downloaded file, off the async workers.
async fn verify_sha256_blocking(
    file_path: &std::path::Path,
    expected_hash: &str,
) -> Result<(), String> {
    let (path, expected) = (file_path.to_path_buf(), expected_hash.to_owned());
    run_blocking("SHA256 verification", move || {
        verify_sha256(&path, &expected)
    })
    .await
}

/// The managed core's configured proxy endpoint (port + scheme), if the core is
/// running and its configuration is readable before a short deadline.
async fn managed_proxy_endpoint(app: &tauri::AppHandle) -> Option<ProxyEndpoint> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    core_manager::core::fetch_util::read_active_runtime_config(Some(app), deadline)
        .await
        .and_then(|(endpoint, _ranges)| endpoint)
}

/// Build the clients used by *streamed* update/asset requests.
async fn build_github_client(app: Option<&tauri::AppHandle>) -> Result<UpdateClients, String> {
    build_update_clients(app, || {
        reqwest::Client::builder()
            .user_agent(format!("Zephyr/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            // These clients stream multi-megabyte assets (`bytes_stream()`), and
            // `timeout` covers the *whole* exchange — including body reads. A
            // short total budget therefore aborted large downloads on slow or
            // proxied links and the partial file was discarded, restarting from
            // zero on the next attempt.
            //
            // Two bounds replace it: a generous ceiling for the entire transfer
            // (long enough for a large core over a slow link, short enough that a
            // genuinely stuck download still ends), and a per-read timeout that
            // resets on every successful read and so catches a stalled transfer
            // without penalising a slow one.
            .timeout(Duration::from_secs(60 * 30))
            .read_timeout(Duration::from_secs(30))
            .no_proxy()
    })
    .await
}

/// Build the clients for release *metadata*: release JSON, digests, shasums.
///
/// Same routing and user agent as [`build_github_client`], but a short total
/// timeout. These responses are a few kilobytes and the caller is waiting on
/// them before it can report anything to the user, so the long budget that
/// streamed assets need would only turn a stalled source into a silent wait: a
/// server that keeps trickling data never trips the per-read timeout, so
/// `get_latest_version` would sit there for the whole asset budget before
/// falling back to another source. A minute is generous for this traffic.
pub(crate) async fn build_metadata_client(
    app: Option<&tauri::AppHandle>,
) -> Result<UpdateClients, String> {
    build_update_clients(app, || {
        reqwest::Client::builder()
            .user_agent(format!("Zephyr/{}", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .no_proxy()
    })
    .await
}

/// Build the update clients: one direct, plus one relaying through the managed
/// core when it exposes a proxy endpoint.
///
/// `base` supplies only what genuinely differs between callers (user agent,
/// overall timeout). Everything else — resolving the endpoint and turning it into
/// a proxied client — is the same for all update traffic and lives here, so the
/// two call sites cannot drift apart on the part that matters for routing.
async fn build_update_clients<F>(
    app: Option<&tauri::AppHandle>,
    base: F,
) -> Result<UpdateClients, String>
where
    F: Fn() -> reqwest::ClientBuilder,
{
    let direct = base().build().map_err(|e| e.to_string())?;
    let via_core = match app {
        Some(app_handle) => match managed_proxy_endpoint(app_handle).await {
            Some(endpoint) => {
                let proxy_url = endpoint.proxy_url();
                // The managed-core route is the *optional* half of a direct-first
                // policy, so failing to build it must not take the direct route
                // down with it: an unusable proxy URL, or a client build error,
                // would otherwise fail every update request before the direct
                // client is ever used.
                let built = reqwest::Proxy::all(&proxy_url)
                    .map_err(|e| e.to_string())
                    .and_then(|proxy| base().proxy(proxy).build().map_err(|e| e.to_string()));
                match built {
                    Ok(client) => Some(client),
                    Err(e) => {
                        crate::emit_warn!(
                            Updater,
                            UPDATE_DOWNLOAD_FAILED,
                            "Managed-core update route unavailable ({proxy_url}): {e}; update traffic will use the direct route only"
                        );
                        None
                    }
                }
            }
            None => None,
        },
        None => None,
    };
    Ok(UpdateClients { direct, via_core })
}

/// Emit a download status event with component identification.
///
/// The frontend uses `component` to route progress to the correct
/// progress bar in the multi-component update UI.
fn emit_download_status_ext(
    window: &Window,
    component: Option<UpdateComponent>,
    status_text: impl Into<String>,
    progress: u8,
) {
    crate::backend_event::emit_to_main(
        window.app_handle(),
        "core-download-status",
        CoreDownloadStatus {
            component,
            status_text: status_text.into(),
            progress,
        },
    );
}

fn build_asset_download_url(version: &str, asset_name: &str) -> String {
    format!("https://github.com/MetaCubeX/mihomo/releases/download/{version}/{asset_name}")
}

/// Latest release tag (without the `v` prefix) of a GitHub repository, or
/// `fallback` when it cannot be fetched or parsed. Goes through `get_text`, so
/// the body is capped and retried on the other route like other metadata.
async fn latest_release_version(client: &UpdateClients, url: &str, fallback: &str) -> String {
    match client.get_text(url).await {
        Ok(body) => serde_json::from_str::<GithubRelease>(&body).map_or_else(
            |_| fallback.to_owned(),
            |release| strip_version_prefix(&release.tag_name).to_owned(),
        ),
        Err(_) => fallback.to_owned(),
    }
}

/// Fetch the latest release info from the GitHub REST API (primary source).
///
/// Returns full release information including the complete asset list.
/// Subject to rate limiting (60 req/hour unauthenticated).
async fn fetch_release_from_api(client: UpdateClients) -> Result<GithubRelease, String> {
    // `get_text` caps the body and retries the other route when it fails after
    // the headers.
    let body = client
        .get_text(MIHOMO_RELEASE_API)
        .await
        .map_err(|e| format!("Failed to fetch release info: {e}"))?;
    serde_json::from_str(&body).map_err(|e| format!("Failed to parse release info: {e}"))
}

/// Returns `true` if the version tag looks like a pre-release
/// (e.g. `v1.19.28-alpha`, `v1.19.28-rc1`, `v1.19.28-beta.2`).
#[must_use]
fn is_prerelease(tag: &str) -> bool {
    let lower = tag.to_lowercase();
    lower.contains("-alpha")
        || lower.contains("-beta")
        || lower.contains("-rc")
        || lower.contains("-pre")
        || lower.contains("-draft")
        || lower.contains("-dev")
}

/// Extract the `<title>` text from a single Atom `<entry>` block.
///
/// Handles `<title>` and `<title type="...">` variants.
fn extract_title_from_entry(entry: &str) -> Result<String, String> {
    let title_start = entry
        .find("<title")
        .ok_or_else(|| "No <title> in Atom entry".to_owned())?;
    let title_content_start = entry[title_start..]
        .find('>')
        .map(|i| title_start + i + 1)
        .ok_or_else(|| "Malformed <title> tag".to_owned())?;
    let title_close = entry[title_content_start..]
        .find("</title>")
        .map(|i| title_content_start + i)
        .ok_or_else(|| "Malformed <title> tag".to_owned())?;
    let tag = entry[title_content_start..title_close].trim();
    if tag.is_empty() {
        return Err("Empty version tag in Atom feed".to_owned());
    }
    Ok(tag.to_owned())
}

/// Parse the latest **stable** release tag from an Atom feed XML string.
///
/// Iterates through `<entry>` blocks (newest first) and returns the first
/// tag that is NOT a pre-release.  This matches the behaviour of the REST
/// API `/releases/latest` endpoint, which also excludes pre-releases.
///
/// Handles `<entry>` and `<entry xmlns="...">` variants, as well as
/// `<title>` and `<title type="...">` variants.
fn parse_tag_from_atom_feed(xml: &str) -> Result<String, String> {
    let mut search_from = 0;
    loop {
        // Find the next <entry ...> tag.
        let rel_start = xml[search_from..]
            .find("<entry")
            .ok_or_else(|| "No stable release found in Atom feed".to_owned())?;
        let entry_start = search_from + rel_start;

        // Skip to the end of the <entry ...> opening tag.
        let entry_tag_end = xml[entry_start..]
            .find('>')
            .map(|i| entry_start + i + 1)
            .ok_or_else(|| "Malformed Atom feed: unclosed <entry> tag".to_owned())?;
        let entry_end = xml[entry_tag_end..]
            .find("</entry>")
            .map(|i| entry_tag_end + i)
            .ok_or_else(|| "Malformed Atom feed: missing </entry>".to_owned())?;
        let entry = &xml[entry_tag_end..entry_end];

        // Skip malformed entries instead of failing — a single bad entry
        // should not prevent finding a valid stable release.
        let tag = if let Ok(t) = extract_title_from_entry(entry) {
            t
        } else {
            search_from = entry_end + "</entry>".len();
            continue;
        };

        // Return the first non-pre-release tag.
        if !is_prerelease(&tag) {
            return Ok(tag);
        }

        // Advance past this entry to search for the next one.
        search_from = entry_end + "</entry>".len();
    }
}

/// Fetch the latest release tag from the GitHub Atom feed (secondary source).
///
/// The Atom feed (`/releases.atom`) is served from the web frontend and
/// is **not** subject to the REST API rate limit.  It returns XML; we
/// extract the first `<entry>`'s `<title>` which is the latest release tag.
async fn fetch_tag_from_atom_feed(client: UpdateClients) -> Result<String, String> {
    // `get_text` also retries the other route when the body fails after the
    // headers, which a bare `get` + `.text()` could not.
    let text = client
        .get_text(MIHOMO_ATOM_FEED)
        .await
        .map_err(|e| format!("Failed to fetch Atom feed: {e}"))?;

    parse_tag_from_atom_feed(&text)
}

/// Construct a `GithubRelease` from a tag when only the Atom feed is available.
///
/// Generates all plausible asset names (v3, compatible, plain) so that
/// `select_release_asset` can pick the right one using its existing logic.
fn construct_release_from_tag(tag: &str) -> Result<GithubRelease, String> {
    let (os_tag, arch_tag) = current_platform_tags()?;
    // Windows uses .zip; all other platforms (including macOS) use .gz.
    // Verified against actual MetaCubeX/mihomo release assets.
    let ext = if os_tag == "windows" { "zip" } else { "gz" };

    let mut assets = Vec::new();

    // v3/compatible variants exist for all amd64 platforms
    // (Linux, Windows, and macOS — verified against actual releases).
    if arch_tag == "amd64" {
        assets.push(GithubAsset {
            name: format!("mihomo-{os_tag}-{arch_tag}-v3-{tag}.{ext}"),
            digest: None,
        });
        assets.push(GithubAsset {
            name: format!("mihomo-{os_tag}-{arch_tag}-compatible-{tag}.{ext}"),
            digest: None,
        });
    }
    // Always include the plain variant (common to all arches).
    assets.push(GithubAsset {
        name: format!("mihomo-{os_tag}-{arch_tag}-{tag}.{ext}"),
        digest: None,
    });

    Ok(GithubRelease {
        tag_name: tag.to_owned(),
        assets,
        body: None,
    })
}

async fn fetch_latest_release(app: Option<&tauri::AppHandle>) -> Result<GithubRelease, String> {
    let client = build_metadata_client(app).await?;

    // ── Dual-source racing: REST API vs Atom Feed ──
    //
    // The REST API is rate-limited (60 req/hour unauthenticated).
    // The Atom Feed (`/releases.atom`) is served from the web frontend
    // and has no such limit.  We race both; first success wins.
    //
    // If the API wins, we get the full release incl. asset list.
    // If the Atom Feed wins, we get just the tag and construct the
    // expected asset names from the known naming pattern.

    // Spawn both fetches as independent tasks so we can race their
    // `JoinHandle`s.  Unlike `tokio::select!` on pinned async-fn futures,
    // awaiting a completed `JoinHandle` is safe (it simply returns the
    // stored result) — no risk of "polled after completion" panics.
    let mut api_handle = tokio::spawn(fetch_release_from_api(client.clone()));
    let mut atom_handle = tokio::spawn(fetch_tag_from_atom_feed(client));

    tokio::select! {
        result = &mut api_handle => {
            match result {
                Ok(Ok(release)) => {
                    // Cache digests so get_expected_sha256 can skip the
                    // rate-limited API call during the actual update.
                    cache_digests(&release);
                    Ok(release)
                }
                Ok(Err(_)) => {
                    // API failed — fall back to Atom Feed.
                    atom_handle.await
                        .map_err(|e| format!("Atom task failed: {e}"))
                        .and_then(|r| r)
                        .and_then(|tag| construct_release_from_tag(&tag))
                }
                Err(e) => Err(format!("API task panicked: {e}")),
            }
        }
        result = &mut atom_handle => {
            match result {
                Ok(Ok(tag)) => {
                    // Atom Feed won — construct release from tag.
                    construct_release_from_tag(&tag)
                }
                Ok(Err(_)) => {
                    // Atom failed — fall back to API.
                    api_handle.await
                        .map_err(|e| format!("API task failed: {e}"))
                        .and_then(|r| r)
                        .inspect(|release| {
                            cache_digests(release);
                        })
                }
                Err(e) => Err(format!("Atom task panicked: {e}")),
            }
        }
    }
}

fn is_trusted_update_url(url: &str) -> bool {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        // Enforce HTTPS scheme, mirroring the core check: this is the gate
        // that actually guards binary downloads, so it must reject plaintext
        // URLs even though its host check was already dot-safe.
        if parsed.scheme() != "https" {
            return false;
        }
        if let Some(host) = parsed.host_str() {
            return TRUSTED_HOSTS
                .iter()
                .any(|&h| host == h || host.ends_with(&format!(".{h}")));
        }
    }
    false
}

fn verify_sha256(file_path: &std::path::Path, expected_hash: &str) -> Result<(), String> {
    let mut file = std::fs::File::open(file_path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];
    loop {
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(buffer.get(..n).unwrap_or(&[]));
    }
    let result = hasher.finalize();
    let hex_result = hex::encode(result);
    if hex_result.to_lowercase() == expected_hash.to_lowercase() {
        Ok(())
    } else {
        Err(format!(
            "SHA256 mismatch: expected {expected_hash}, got {hex_result}"
        ))
    }
}

/// Resolve the expected SHA256 hash for a release asset.
///
/// Strategy (fastest → slowest):
/// 1. **In-memory cache** — populated during `fetch_latest_release` when the
///    REST API path succeeds.  Zero network I/O; bypasses rate limiting.
/// 2. **REST API fallback** — fetches `/releases/tags/{version}` and extracts
///    the `digest` field.  Subject to 60 req/hour unauthenticated rate limit.
async fn get_expected_sha256(
    app: Option<&tauri::AppHandle>,
    version: &str,
    asset_name: &str,
) -> Result<String, String> {
    // ── 1. Check digest cache ──
    if let Ok(cache) = DIGEST_CACHE.lock() {
        if let Some((cached_tag, digests)) = &*cache {
            if cached_tag == version {
                for (name, hash) in digests {
                    if name == asset_name {
                        return Ok(hash.clone());
                    }
                }
            }
        }
    }

    // ── 2. Fall back to REST API ──
    let client = build_metadata_client(app).await?;
    let api_url = format!("https://api.github.com/repos/MetaCubeX/mihomo/releases/tags/{version}");

    // `get_text` retries the other route when the body fails after the headers.
    let body = client
        .get_text(&api_url)
        .await
        .map_err(|e| format!("Failed to fetch release info: {e}"))?;

    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("Failed to parse JSON: {e}"))?;

    let assets = json
        .get("assets")
        .unwrap_or(&serde_json::Value::Null)
        .as_array()
        .ok_or_else(|| "No assets found in release".to_owned())?;

    for asset in assets {
        if asset["name"].as_str() == Some(asset_name) {
            if let Some(digest) = asset["digest"].as_str() {
                if let Some(hash) = parse_digest(digest) {
                    return Ok(hash);
                }
            }
        }
    }

    Err(format!(
        "Could not find SHA256 hash for {asset_name}. Verification is required for security."
    ))
}

async fn download_release_asset(
    window: &Window,
    url: &str,
    dest_path: &std::path::Path,
    component: UpdateComponent,
) -> Result<(), String> {
    if !is_trusted_update_url(url) {
        return Err("Untrusted download URL: only github.com is allowed".to_owned());
    }

    let clients = build_github_client(Some(window.app_handle())).await?;
    emit_download_status_ext(window, Some(component), "Downloading from GitHub...", 24);

    stream_asset_to_file(
        &clients,
        url,
        dest_path,
        100 * 1024 * 1024,
        "Failed to create temp file",
        |_downloaded, _total_size, progress| {
            emit_download_status_ext(
                window,
                Some(component),
                format!("Downloading... {progress}%"),
                progress,
            );
        },
    )
    .await?;
    Ok(())
}

/// Detect x86_64-v3 microarchitecture-level support at runtime.
///
/// The v3 feature set requires: AVX, AVX2, BMI1, BMI2, F16C, FMA,
/// LZCNT, MOVBE, OSXSAVE.  `is_x86_feature_detected!` checks both
/// CPUID flags *and* OS/hypervisor XSAVE enablement, so a bare-metal
/// CPU that supports AVX but runs under an OS that hasn't enabled
/// XSAVE will correctly return `false`.
#[cfg(target_arch = "x86_64")]
fn supports_x86_64_v3() -> bool {
    std::is_x86_feature_detected!("avx")
        && std::is_x86_feature_detected!("avx2")
        && std::is_x86_feature_detected!("bmi1")
        && std::is_x86_feature_detected!("bmi2")
        && std::is_x86_feature_detected!("f16c")
        && std::is_x86_feature_detected!("fma")
        && std::is_x86_feature_detected!("lzcnt")
        && std::is_x86_feature_detected!("movbe")
}

/// Pure selection logic — separated from runtime detection for testability.
///
/// # Three-branch asset selection
///
/// | # | Condition | Target asset |
/// |---|-----------|--------------|
/// | 1 | `x86_64` + v3 supported + v3 asset present | `mihomo-{os}-amd64-v3-{ver}.{ext}` |
/// | 2 | `x86_64` + (v3 unsupported **or** v3 asset absent) | `mihomo-{os}-amd64-compatible-{ver}.{ext}` |
/// | 3 | ARM64 / other arch | `mihomo-{os}-{arch}-{ver}.{ext}` (plain) |
///
/// Go-version variants (`go120`, `go121`, …) are always excluded so
/// we pick the canonical build.
fn select_release_asset_inner<'a>(
    assets: &'a [GithubAsset],
    os_tag: &str,
    arch_tag: &str,
    supports_v3: bool,
) -> Result<&'a GithubAsset, String> {
    let prefix = format!("mihomo-{os_tag}-{arch_tag}");

    // Candidate filter: correct prefix, correct extension, no go-version variant.
    let candidates: Vec<&GithubAsset> = assets
        .iter()
        .filter(|a| {
            a.name.starts_with(&prefix)
                && (a.name.ends_with(".zip") || a.name.ends_with(".gz"))
                && !a.name.contains("-go")
        })
        .collect();

    // ARM64 / non-amd64: no v3 or compatible variants exist.
    if arch_tag != "amd64" {
        return candidates
            .into_iter()
            .next()
            .ok_or_else(|| format!("Could not find release asset for {os_tag}-{arch_tag}"));
    }

    // ── x86_64 branch 1: v3 (preferred) ──
    if supports_v3 {
        if let Some(v3) = candidates.iter().find(|a| a.name.contains("-v3-")) {
            return Ok(v3);
        }
        // v3 asset missing — fall through to compatible.
    }

    // ── x86_64 branch 2: compatible (fallback) ──
    if let Some(compat) = candidates.iter().find(|a| a.name.contains("-compatible-")) {
        return Ok(compat);
    }

    // ── x86_64 branch 3: plain (no variant suffix) ──
    // Filter out -v3- assets: running a v3 binary on a non-v3 CPU causes SIGILL.
    candidates
        .into_iter()
        .find(|a| !a.name.contains("-v3-") && !a.name.contains("-compatible-"))
        .ok_or_else(|| format!("Could not find release asset for {os_tag}-{arch_tag}"))
}

/// Select the best mihomo release asset for the current platform.
///
/// On `x86_64`, performs runtime v3 feature detection and prefers the
/// v3 build when available, falling back to `compatible` if the CPU
/// lacks v3 features **or** the v3 asset is absent from the release.
fn select_release_asset(assets: &[GithubAsset]) -> Result<&GithubAsset, String> {
    let (os_tag, arch_tag) = current_platform_tags()?;

    #[cfg(target_arch = "x86_64")]
    let supports_v3 = supports_x86_64_v3();
    #[cfg(not(target_arch = "x86_64"))]
    let supports_v3 = false;

    select_release_asset_inner(assets, os_tag, arch_tag, supports_v3)
}

fn extract_from_zip(
    archive_path: &std::path::Path,
    exe_path: &std::path::Path,
) -> Result<(), String> {
    let file = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Failed to read ZIP: {e}"))?;
    let expected = core_manager::core_binary_name();

    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
        // Reject symlinks outright — not silently skip
        if file.is_symlink() {
            return Err("Refusing to extract symlink from ZIP".to_owned());
        }
        let name = file
            .name()
            .map_err(|e| format!("Invalid ZIP entry name: {e}"))?;
        if name.contains("..") || name.starts_with('/') || name.starts_with('\\') {
            return Err(format!("Malicious ZIP path detected: {name}"));
        }
        let lower = name.to_lowercase();
        #[cfg(target_os = "windows")]
        let matched = lower.ends_with(".exe");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let matched = lower.ends_with("/mihomo") || lower == "mihomo";
        if matched || lower.ends_with(expected) {
            // Zip bomb detection: check uncompressed size and compression ratio
            let uncompressed = file.size();
            let compressed = file.compressed_size();
            if uncompressed > 200 * 1024 * 1024 {
                return Err("ZIP entry uncompressed size exceeds 200 MB limit".to_owned());
            }
            if compressed > 0 && uncompressed > compressed.saturating_mul(200) {
                return Err(
                    "Suspicious ZIP compression ratio detected (possible zip bomb)".to_owned(),
                );
            }
            let mut out_file = std::fs::File::create(exe_path).map_err(|e| e.to_string())?;
            let written = std::io::copy(&mut file, &mut out_file).map_err(|e| e.to_string())?;
            if written == 0 {
                return Err("Extracted core binary is empty".to_owned());
            }
            return Ok(());
        }
    }
    Err("No executable found in ZIP".to_owned())
}

fn extract_from_gz(
    archive_path: &std::path::Path,
    exe_path: &std::path::Path,
) -> Result<(), String> {
    let file = std::fs::File::open(archive_path).map_err(|e| e.to_string())?;
    let compressed_size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut decoder = GzDecoder::new(file);

    let temp_tar_path = archive_path.with_extension("tar");
    let mut temp_decompressed = std::fs::File::create(&temp_tar_path).map_err(|e| e.to_string())?;
    let mut total_decompressed = 0_u64;
    let mut buffer = [0u8; 8192];
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    loop {
        let n = decoder.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        total_decompressed += n as u64;
        if total_decompressed > 200 * 1024 * 1024 {
            let _ = std::fs::remove_file(&temp_tar_path);
            return Err("Decompressed gz too large".to_owned());
        }
        // Bomb ratio check: use multiplication to avoid integer division edge cases
        if total_decompressed > 64 * 1024
            && compressed_size > 0
            && total_decompressed > compressed_size.saturating_mul(200)
        {
            let _ = std::fs::remove_file(&temp_tar_path);
            return Err("Suspicious compression ratio detected (possible zip bomb)".to_owned());
        }
        temp_decompressed
            .write_all(buffer.get(..n).unwrap_or(&[]))
            .map_err(|e| e.to_string())?;
    }
    temp_decompressed.sync_all().map_err(|e| e.to_string())?;

    let mut decomp_file = std::fs::File::open(&temp_tar_path).map_err(|e| e.to_string())?;
    let mut magic = [0u8; 265];
    let n = decomp_file.read(&mut magic).unwrap_or(0);
    decomp_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| e.to_string())?;

    if n >= 262 && &magic[257..262] == b"ustar" {
        let mut archive = tar::Archive::new(decomp_file);
        let expected = core_manager::core_binary_name();
        for entry in archive
            .entries()
            .map_err(|e| format!("Failed to parse tar entries: {e}"))?
        {
            let mut entry_inner = entry.map_err(|e| e.to_string())?;
            // Reject symlinks and hard links outright
            let entry_type = entry_inner.header().entry_type();
            if entry_type.is_symlink() || entry_type.is_hard_link() {
                let _ = std::fs::remove_file(&temp_tar_path);
                return Err("Refusing to extract linked TAR entry".to_owned());
            }
            let path = entry_inner.path().map_err(|e| e.to_string())?;
            let path_str = path.to_string_lossy().replace('\\', "/");
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if path_str.contains("..") || path_str.starts_with('/') {
                let _ = std::fs::remove_file(&temp_tar_path);
                return Err(format!("Malicious TAR path detected: {path_str}"));
            }
            #[cfg(target_os = "windows")]
            let matched = file_name.eq_ignore_ascii_case(expected);
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            let matched = file_name == expected;
            if matched {
                let mut out_file = std::fs::File::create(exe_path).map_err(|e| e.to_string())?;
                let written =
                    std::io::copy(&mut entry_inner, &mut out_file).map_err(|e| e.to_string())?;
                let _ = std::fs::remove_file(&temp_tar_path);
                if written == 0 {
                    return Err("Extracted core binary is empty".to_owned());
                }
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(&temp_tar_path);
        Err("No executable found in tar.gz".to_owned())
    } else {
        let mut out_file = std::fs::File::create(exe_path).map_err(|e| e.to_string())?;
        std::io::copy(&mut decomp_file, &mut out_file).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&temp_tar_path);
        Ok(())
    }
}

fn extract_core_binary(
    archive_path: &std::path::Path,
    exe_path: &std::path::Path,
    url: &str,
) -> Result<(), String> {
    if url.ends_with(".zip") {
        return extract_from_zip(archive_path, exe_path);
    }
    if url.ends_with(".gz") {
        return extract_from_gz(archive_path, exe_path);
    }
    Err("Unsupported asset format, expected .zip or .gz".to_owned())
}

#[allow(clippy::missing_const_for_fn, clippy::unnecessary_wraps)]
fn install_core_binary(app: &tauri::AppHandle) -> Result<(), String> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let paths = core_manager::ensure_app_storage(app)?;
        let core_path = paths.core_dir.join(core_manager::core_binary_name());
        core_manager::ensure_executable(&core_path)?;
    }
    #[cfg(target_os = "windows")]
    let _ = app;
    Ok(())
}

#[derive(Serialize)]
pub struct ClientVersions {
    pub verge: String,
    pub mihomo_party: String,
    pub flclash: String,
}

#[command]
pub async fn get_latest_client_versions(app: tauri::AppHandle) -> Result<ClientVersions, String> {
    // Same policy as the other update traffic: direct first, then the app's own
    // managed core when the direct route fails. No ambient proxies on either.
    // Only the user agent and the (much shorter, metadata-only) timeout differ.
    let client = build_update_clients(Some(&app), || {
        reqwest::Client::builder()
            .user_agent("Zephyr/Update-Checker")
            .timeout(Duration::from_secs(10))
            .no_proxy()
    })
    .await?;

    // Independent lookups: concurrent, so a network that blocks GitHub waits
    // for one direct-then-core round trip instead of three in a row.
    let (verge_res, party_res, flclash_res) = tokio::join!(
        latest_release_version(
            &client,
            "https://api.github.com/repos/clash-verge-rev/clash-verge-rev/releases/latest",
            "1.7.5",
        ),
        latest_release_version(
            &client,
            "https://api.github.com/repos/mihomo-party-org/mihomo-party/releases/latest",
            "1.0.0",
        ),
        latest_release_version(
            &client,
            "https://api.github.com/repos/chen08209/Flclash/releases/latest",
            "0.8.92",
        ),
    );

    Ok(ClientVersions {
        verge: format!("clash-verge/{verge_res}"),
        mihomo_party: format!("mihomo-party/{party_res}"),
        flclash: format!("Flclash/{flclash_res}"),
    })
}

#[command]
pub async fn get_latest_version(app: tauri::AppHandle) -> Result<UpdateInfo, String> {
    let release = fetch_latest_release(Some(&app)).await?;
    let asset = select_release_asset(&release.assets)?;
    let version = release.tag_name;

    Ok(UpdateInfo {
        download_url: build_asset_download_url(&version, &asset.name),
        version,
    })
}

/// Validates that a version string follows the semantic versioning pattern
fn validate_version_format(version: &str) -> bool {
    if !version.starts_with('v') {
        return false;
    }

    if version.len() < 3 || version.len() > 25 {
        return false;
    }

    // Security: reject path traversal and special characters
    if version.contains("..")
        || version.contains('/')
        || version.contains('\\')
        || version.contains('\0')
        || version.contains('<')
        || version.contains('>')
        || version.contains('|')
        || version.contains('&')
        || version.contains(';')
        || version.contains('$')
        || version.contains('`')
        || version.contains('\n')
        || version.contains('\r')
    {
        return false;
    }

    let version_part = &version[1..];
    let (main_version, _pre_release) = if let Some(idx) = version_part.find('-') {
        (&version_part[..idx], Some(&version_part[idx + 1..]))
    } else {
        (version_part, None)
    };

    let parts: Vec<&str> = main_version.split('.').collect();
    if parts.len() != 3 {
        return false;
    }

    for part in parts {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
    }

    true
}

fn parse_github_release_info(url: &str) -> Option<(String, String)> {
    if let Ok(parsed) = reqwest::Url::parse(url) {
        if parsed.host_str() != Some("github.com") {
            return None; // Only allow direct github.com URLs
        }

        let segments: Vec<&str> = parsed.path_segments()?.collect();

        if segments.len() >= 5
            && segments.first().is_some_and(|s| *s == "MetaCubeX")
            && segments.get(1).is_some_and(|s| *s == "mihomo")
            && segments.get(2).is_some_and(|s| *s == "releases")
            && segments.get(3).is_some_and(|s| *s == "download")
        {
            let version = segments.get(4).map(|s| (*s).to_owned()).unwrap_or_default();
            let asset_name = segments.get(5).map(|s| (*s).to_owned()).unwrap_or_default();

            if !validate_version_format(&version) {
                return None;
            }

            let asset_lower = asset_name.to_lowercase();
            if !asset_lower.starts_with("mihomo-") {
                return None;
            }
            if !asset_lower.ends_with(".zip") && !asset_lower.ends_with(".gz") {
                return None;
            }
            if asset_name.contains("..")
                || asset_name.contains('/')
                || asset_name.contains('\\')
                || asset_name.contains('\0')
                || asset_name.contains('<')
                || asset_name.contains('>')
            {
                return None;
            }

            return Some((version, asset_name));
        }
    }
    None
}

/// Steps 1 and 2 of the update's swap: the current binary moves to the
/// backup, then the new one into place. On failure the extracted binary is
/// removed and the backup put back.
async fn swap_in_new_binary(
    exe_path: &std::path::Path,
    backup_path: &std::path::Path,
    temp_exe_path: &std::path::Path,
) -> Result<(), String> {
    // Step 1: Move old binary to backup (must succeed to guarantee rollback)
    if exe_path.exists() {
        // Clean up stale backup first
        let _ = tokio::fs::remove_file(backup_path).await;
        if let Err(e) = tokio::fs::rename(exe_path, backup_path).await {
            let _ = tokio::fs::remove_file(temp_exe_path).await;
            return Err(format!(
                "Failed to move current binary to backup (update aborted for safety): {e}"
            ));
        }
    }

    // Step 2: Move new binary into place (target no longer exists, so rename will work)
    let mut retries = 5;
    loop {
        match tokio::fs::rename(temp_exe_path, exe_path).await {
            Ok(()) => break,
            Err(e) => {
                retries -= 1;
                if retries == 0 {
                    let _ = tokio::fs::remove_file(temp_exe_path).await;
                    // Restore backup, tried a few times as the rollback is:
                    // a backup left aside leaves no core at its usual path.
                    let mut restored = tokio::fs::rename(backup_path, exe_path).await;
                    for _ in 0..ROLLBACK_RENAME_RETRIES {
                        if restored.is_ok()
                            || !tokio::fs::try_exists(backup_path).await.unwrap_or(true)
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        restored = tokio::fs::rename(backup_path, exe_path).await;
                    }
                    if let Err(restore_err) = restored {
                        if tokio::fs::try_exists(backup_path).await.unwrap_or(true) {
                            return Err(format!(
                                "Failed to install new core binary: {e}. Restoring the previous core also failed ({restore_err}); it is kept at {}.",
                                backup_path.display()
                            ));
                        }
                    }
                    return Err(format!(
                        "Failed to install new core binary: {e}. Please close any running mihomo processes and try again."
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        }
    }

    Ok(())
}

/// Download a core release, check its SHA256 and extract the binary to a
/// temp file in `core_dir`, returning that file. The archive is deleted on
/// every path, and so is the extracted binary when extraction fails.
async fn fetch_core_binary(
    window: &Window,
    url: &str,
    version: &str,
    asset_name: &str,
    core_dir: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    // Use unpredictable temp file names to prevent TOCTOU attacks
    let temp_suffix = uuid::Uuid::new_v4();
    let archive_path = core_dir.join(format!("core_update_{temp_suffix}.tmp"));

    remove_on_err(
        download_release_asset(window, url, &archive_path, UpdateComponent::Core).await,
        &archive_path,
    )
    .await?;

    emit_download_status_ext(
        window,
        Some(UpdateComponent::Core),
        "Verifying file integrity...",
        82,
    );
    let expected_hash = remove_on_err(
        get_expected_sha256(Some(window.app_handle()), version, asset_name).await,
        &archive_path,
    )
    .await?;
    remove_on_err(
        verify_sha256_blocking(&archive_path, &expected_hash).await,
        &archive_path,
    )
    .await?;

    emit_download_status_ext(
        window,
        Some(UpdateComponent::Core),
        "Download complete, extracting core...",
        84,
    );
    let temp_exe_path = core_dir.join(format!(
        "{}_{}.tmp",
        core_manager::core_binary_name(),
        temp_suffix
    ));
    let extracted = run_blocking("Core extraction", {
        let (archive, exe, asset_url) =
            (archive_path.clone(), temp_exe_path.clone(), url.to_owned());
        move || extract_core_binary(&archive, &exe, &asset_url)
    })
    .await;
    let _ = tokio::fs::remove_file(&archive_path).await;
    if let Err(e) = extracted {
        let _ = tokio::fs::remove_file(&temp_exe_path).await;
        return Err(e);
    }
    Ok(temp_exe_path)
}

async fn update_core_inner(
    window: Window,
    state: State<'_, MihomoState>,
    url: String,
) -> Result<core_manager::CoreStartResult, String> {
    let app = window.app_handle();
    // Counted before the download: a Stop the user makes while the update
    // downloads, waits for the start lock or replaces the binary leaves the
    // core stopped instead of being taken as the baseline of the restart.
    let stops_before = core_manager::core::core_process::user_stop_count();
    emit_download_status_ext(
        &window,
        Some(UpdateComponent::Core),
        "Preparing to update Mihomo core...",
        4,
    );

    let (version, asset_name) = parse_github_release_info(&url).ok_or_else(|| {
        "Invalid update URL: only official MetaCubeX/mihomo GitHub releases are supported"
            .to_owned()
    })?;

    let paths = core_manager::ensure_app_storage(app)?;

    let temp_exe_path =
        fetch_core_binary(&window, &url, &version, &asset_name, &paths.core_dir).await?;

    emit_download_status_ext(
        &window,
        Some(UpdateComponent::Core),
        "Writing core files...",
        92,
    );

    // Stop core and wait for it to fully exit. A failed stop must abort the
    // update: replacing the executable underneath a running (on macOS a
    // root-owned) core would leave the old binary executing while the updater
    // reports success, and the subsequent restart would then fail on the ports
    // it still holds. The extracted binary is removed first, so an aborted
    // update does not leave a full core binary behind in the core directory.
    //
    // The stop blocks — on macOS TUN mode it waits up to 30 s for the
    // administrator prompt and then polls for up to 8 s more — so it runs on a
    // blocking task like every other caller (`stop_core`, `start_core_inner`)
    // instead of parking a tokio worker for the whole wait. A panicked blocking
    // task is reported through the same channel as a failed stop, so the
    // extracted binary is cleaned up either way.
    // The start lock is taken first and held until the new binary runs or
    // the old one is back: a start still in progress finishes before the
    // stop, and no start runs between the stop and the restart, when the
    // binary is missing, being replaced, or failed to start. It waits for a
    // start in progress rather than giving up, since the update is already
    // downloaded and checked.
    // A Stop the user made since the update began (counted before the
    // download, see `stops_before`), including while this waits for the
    // lock, does not take the start lock: the restart below then leaves the
    // core stopped.
    // Every way out before the stop removes the extracted binary, as a
    // failed stop does below.
    let Some(start_guard) = core_manager::core::wait_for_start_lock(
        &core_manager::core::CORE_START_LOCK,
        core_manager::core::StartLockWait::UntilFree,
    )
    .await
    else {
        let _ = tokio::fs::remove_file(&temp_exe_path).await;
        return Err(core_manager::CORE_ALREADY_STARTING.to_owned());
    };
    // A stop of the user's still running is tearing the core down: the
    // update's own stop and restart wait for it, as a start does.
    if !core_manager::core::core_process::wait_for_running_stops().await {
        let _ = tokio::fs::remove_file(&temp_exe_path).await;
        return Err(core_manager::core::core_process::CORE_STILL_STOPPING.to_owned());
    }

    let app_for_stop = app.clone();
    let stop_res = tokio::task::spawn_blocking(move || {
        let stop_state = app_for_stop.state::<MihomoState>();
        core_manager::stop_core_inner(&app_for_stop, &stop_state)
    })
    .await
    .unwrap_or_else(|e| Err(format!("Failed to stop core: {e}")));
    if let Err(e) = stop_res {
        let _ = tokio::fs::remove_file(&temp_exe_path).await;
        return Err(e);
    }

    // Wait for the process to fully exit (give it some time)
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let exe_path = paths.core_dir.join(core_manager::core_binary_name());

    // Atomic replace sequence:
    // 1. rename exe_path -> backup_path  (move old binary out of the way)
    // 2. rename temp_exe_path -> exe_path (move new binary in)
    // 3. On success: delete backup
    // 4. On failure: delete exe_path, rename backup_path -> exe_path
    let backup_path = paths
        .core_dir
        .join(format!("{}.backup", core_manager::core_binary_name()));

    swap_in_new_binary(&exe_path, &backup_path, &temp_exe_path).await?;

    // Step 2b: Set executable permissions (may fail on some platforms)
    if let Err(e) = install_core_binary(app) {
        // Rollback: remove failed binary, restore backup
        emit_error!(
            Updater,
            UPDATE_DOWNLOAD_FAILED,
            "install_core_binary failed: {e}, rolling back..."
        );
        // One rename replaces the failed binary with the backup. The failed
        // binary is not removed first: when the backup is missing or the
        // rename fails, removing it would leave no core binary at all.
        return Err(match tokio::fs::rename(&backup_path, &exe_path).await {
            Ok(()) => {
                format!(
                    "Failed to set executable permissions: {e}. Rolled back to previous version."
                )
            }
            Err(rename_err) => {
                emit_error!(
                    Updater,
                    UPDATE_DOWNLOAD_FAILED,
                    "Rollback to the previous core failed: {rename_err}"
                );
                format!(
                    "Failed to set executable permissions: {e}. Rolling back to the previous version also failed: {rename_err}."
                )
            }
        });
    }

    emit_download_status_ext(
        &window,
        Some(UpdateComponent::Core),
        "Update complete, restarting core...",
        98,
    );

    // Still holding the start lock: the profile, arguments and secret are
    // read now, and a failed start is rolled back before any other start can
    // launch the failed binary.
    // Under the same panic guard as every other start: a panic is a failed
    // start, rolled back below, not a crashed updater.
    let result = match core_manager::core::core_process::catch_start_panic(Box::pin(
        core_manager::core::core_process::start_core_holding_lock(
            app.clone(),
            state,
            Some(true),
            None,
            Some(stops_before),
            &start_guard,
        ),
    ))
    .await
    {
        // The user stopped the core before the new binary ran: it stays (the
        // user asked for it), but nothing checked it yet, so the previous
        // version is kept next to it for a manual rollback.
        Err(e) if e == core_manager::core::core_process::CORE_STOPPED_BEFORE_START => Err(
            "Core updated; not restarted because the core was stopped during the update. \
             The new version has not run yet; the previous version is kept next to it"
                .to_owned(),
        ),
        // The new core started and was stopped again for the user's Stop:
        // the new binary stays (it passed its checks), the backup goes.
        Err(e) if e == core_manager::core::core_process::CORE_STOPPED_MEANWHILE => {
            let _ = tokio::fs::remove_file(&backup_path).await;
            Err(
                "Core updated; not restarted because the core was stopped during the update"
                    .to_owned(),
            )
        }
        Ok(r) => {
            // Step 3: New core started — delete the backup while the lock is
            // still held: the next update moves its own binary to the same
            // path once it holds the lock, and needs that file for its
            // rollback.
            let _ = tokio::fs::remove_file(&backup_path).await;
            Ok(r)
        }
        Err(e) => Err(roll_back_core_binary(&exe_path, &backup_path, &e).await),
    };
    drop(start_guard);
    if result.is_ok() {
        emit_download_status_ext(&window, Some(UpdateComponent::Core), "Core ready", 100);
    }
    result
}

/// More tries of the rollback rename after the first, 250 ms apart.
const ROLLBACK_RENAME_RETRIES: u32 = 4;

/// Step 4 of a core update: the new binary at `exe_path` failed to start
/// (`error`), so put the backup back. Called with the start lock held.
/// Returns the error to report.
///
/// Not when the failed start left the new core running (macOS: a root TUN
/// core whose cleanup failed is adopted and tracked): the binary under a
/// running, tracked core stays, and the backup is kept for a manual restore.
async fn roll_back_core_binary(
    exe_path: &std::path::Path,
    backup_path: &std::path::Path,
    error: &str,
) -> String {
    if error.contains(core_manager::core::tun_manager::ROOT_CORE_STILL_RUNNING) {
        emit_error!(
            Updater,
            UPDATE_DOWNLOAD_FAILED,
            "New core failed its start checks but is still running: {error}; not rolling back"
        );
        return format!(
            "New core failed its start checks but is still running: {error}. \
             The previous version was not restored under the running core; \
             its backup is kept next to it."
        );
    }
    emit_error!(
        Updater,
        UPDATE_DOWNLOAD_FAILED,
        "New core failed to start: {error}, attempting rollback..."
    );
    // Give the failed process a moment to let go of its binary first.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // The backup is renamed over the failed binary in one step, which
    // replaces it (atomically on Unix). No separate existence check: one
    // that errors would skip a rollback that can work, and a missing backup
    // fails the rename and leaves the failed binary in place to report.
    // On Windows the exiting process, an antivirus scan or the indexer can
    // hold the binary a little longer, so the rename is tried a few times.
    let mut renamed = tokio::fs::rename(backup_path, exe_path).await;
    for _ in 0..ROLLBACK_RENAME_RETRIES {
        if renamed.is_ok() || !tokio::fs::try_exists(backup_path).await.unwrap_or(true) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        renamed = tokio::fs::rename(backup_path, exe_path).await;
    }
    let rollback_ok = match renamed {
        Ok(()) => true,
        Err(e) => {
            emit_error!(
                Updater,
                UPDATE_DOWNLOAD_FAILED,
                "Rollback to the previous core failed: {e}"
            );
            false
        }
    };
    if rollback_ok {
        format!(
            "New core failed to start: {error}. Rolled back to previous version. Please restart the application."
        )
    } else {
        format!("New core failed to start: {error}. Rollback not available — manual repair may be needed.")
    }
}

/// The page hold. While it lasts, closing the main window hides it instead of
/// destroying the `WebView` in lightweight mode. An update runs from the page:
/// it holds the network lock, runs the app installer after a core update and
/// reports the outcome; destroying the page meanwhile would drop all of that.
/// One lock covers every field, so a step starting while another ends, or a
/// close arriving meanwhile, always sees a consistent hold.
struct HoldState {
    /// Update steps running now; the hold stays unbounded until the last ends.
    steps: usize,
    /// Until when (seconds on a monotonic clock, see `now_secs`) the hold
    /// lasts. 0 means not held.
    until: u64,
    /// The bound a finished step left (a core update's wait for the page)
    /// when another step started; the hold never ends before it.
    floor: u64,
    /// A lightweight-mode close was turned into a hide by the hold; the page
    /// is destroyed once the hold lapses (see `release_hidden_webview`).
    hidden: bool,
    /// The page runs network work of its own (a subscription switch, a TUN
    /// toggle, recovery after a restart; see `set_page_busy`). It holds the
    /// page like an update step, so a lapsing update hold cannot destroy it
    /// midway.
    page_busy: bool,
}

static HOLD: std::sync::Mutex<HoldState> = std::sync::Mutex::new(HoldState {
    steps: 0,
    until: 0,
    floor: 0,
    hidden: false,
    page_busy: false,
});

fn hold_state() -> std::sync::MutexGuard<'static, HoldState> {
    HOLD.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// After an update step ends, time for the page to report the outcome.
const KEEP_WEBVIEW_AFTER_SECS: u64 = 30;

/// After a core update the page re-applies patches and overrides, restores
/// the proxy selection, reports the outcome and, with both updates, starts the
/// app installer; it then ends the hold with `end_update_hold`. Waiting for the
/// core and its providers can take minutes, so no fixed grace period fits:
/// this only bounds the hold when the page never ends it.
const KEEP_WEBVIEW_FOR_PAGE_SECS: u64 = 1800;

/// Seconds since the first call, on a clock that system time changes do not
/// move, so a clock change cannot end or extend the hold.
fn now_secs() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs()
}

/// Keeps the page alive while an update step runs, including when the step
/// panics or its future is dropped. When the last running step ends, the
/// hold lasts `after_secs` more and a hidden page is then released.
struct WebviewHold {
    app: tauri::AppHandle,
    after_secs: u64,
}

impl WebviewHold {
    fn new(app: tauri::AppHandle) -> Self {
        begin_update_step();
        Self {
            app,
            after_secs: KEEP_WEBVIEW_AFTER_SECS,
        }
    }
}

impl Drop for WebviewHold {
    fn drop(&mut self) {
        if end_update_step(self.after_secs) {
            schedule_release(self.app.clone(), self.after_secs);
        }
    }
}

/// Once `after_secs` have passed, destroy the page if the hold has lapsed by
/// then and a lightweight-mode close only hid it.
fn schedule_release(app: tauri::AppHandle, after_secs: u64) {
    let until = hold_state().until;
    let wait =
        Duration::from_secs(release_wait_secs(until, now_secs(), after_secs).saturating_add(1));
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(wait).await;
        // On the main thread, where the tray and single-instance handlers show
        // the window: a reopen cannot land between the visibility check and
        // the destroy.
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || release_hidden_webview(&handle));
    });
}

/// How long to wait before checking whether a hidden page can be released:
/// `after_secs`, or until a longer hold ends (a core update's wait for the
/// page, which only one check would otherwise miss). A running step
/// (`u64::MAX`) schedules its own check when it ends.
const fn release_wait_secs(until: u64, now: u64, after_secs: u64) -> u64 {
    if until == u64::MAX {
        return after_secs;
    }
    let remaining = until.saturating_sub(now);
    if remaining > after_secs {
        remaining
    } else {
        after_secs
    }
}

/// The page finished what follows an update step. With no step running, the
/// hold now lasts at most `after_secs` more; returns whether it was shortened.
fn shorten_hold(after_secs: u64) -> bool {
    let mut hold = hold_state();
    if hold.steps > 0 {
        return false;
    }
    let cap = now_secs().saturating_add(after_secs);
    if hold.until <= cap {
        return false;
    }
    hold.until = cap;
    true
}

/// Called by the page once it has finished an update: recovered after a core
/// update, reported the outcome and started any app installer. Ends the hold
/// a core update left open for it.
#[command]
pub fn end_update_hold(app: tauri::AppHandle) {
    if shorten_hold(KEEP_WEBVIEW_AFTER_SECS) {
        schedule_release(app, KEEP_WEBVIEW_AFTER_SECS);
    }
}

/// The page started or finished network work. Returns whether a hidden page
/// should now be released once `after_secs` pass.
fn mark_page_busy(busy: bool, after_secs: u64) -> bool {
    let mut hold = hold_state();
    hold.page_busy = busy;
    if busy || !hold.hidden {
        return false;
    }
    // A page hidden meanwhile lives `after_secs` more, unless an update
    // hold already lasts longer.
    hold.until = hold.until.max(now_secs().saturating_add(after_secs));
    true
}

/// Called by the page whenever its network lock is taken or released. While
/// busy, a lightweight-mode close only hides the page; once the work ends, a
/// page hidden meanwhile is destroyed as that close would have done.
#[command]
pub fn set_page_busy(app: tauri::AppHandle, busy: bool) {
    if mark_page_busy(busy, KEEP_WEBVIEW_AFTER_SECS) {
        schedule_release(app, KEEP_WEBVIEW_AFTER_SECS);
    }
}

/// An update step starts: the hold is unbounded until the last one ends.
fn begin_update_step() {
    let mut hold = hold_state();
    hold.steps = hold.steps.saturating_add(1);
    if hold.until != u64::MAX {
        hold.floor = hold.floor.max(hold.until);
    }
    hold.until = u64::MAX;
}

/// One update step ended. Returns whether it was the last one running, in
/// which case the hold now lasts `after_secs` more, or until the bound an
/// earlier step left (the app installer after a core update must not cut
/// the page's wait short). A step ending while another runs leaves its bound
/// for the last one the same way.
fn end_update_step(after_secs: u64) -> bool {
    let mut hold = hold_state();
    hold.steps = hold.steps.saturating_sub(1);
    let bound = now_secs().saturating_add(after_secs);
    let last = hold.steps == 0;
    if last {
        let floor = std::mem::take(&mut hold.floor);
        hold.until = bound.max(floor);
    } else {
        hold.floor = hold.floor.max(bound);
    }
    last
}

/// Whether a close in lightweight mode should hide the window rather than
/// destroy its `WebView`, because an update step still runs in the page.
/// A `true` answer marks the page for release once the hold lapses.
#[must_use]
pub fn keep_webview_on_close() -> bool {
    let mut hold = hold_state();
    let keep = hold.page_busy || now_secs() < hold.until;
    if keep {
        hold.hidden = true;
    }
    keep
}

/// The main window was shown and focused again: the close the hold turned
/// into a hide no longer stands, so the page is not released for it.
pub fn window_reopened() {
    hold_state().hidden = false;
}

/// Whether a page hidden by the hold should now be destroyed: the hold has
/// lapsed, the page runs no network work, and a close was turned into a hide.
/// Clears the mark either way once that is so.
fn take_release_due() -> bool {
    let mut hold = hold_state();
    if hold.page_busy || now_secs() < hold.until {
        return false;
    }
    std::mem::take(&mut hold.hidden)
}

/// The hold lapsed: destroy the page a lightweight-mode close only hid, as
/// that close would have done. A window the user reopened stays.
fn release_hidden_webview(app: &tauri::AppHandle) {
    if !take_release_due() {
        return;
    }
    let lightweight = app
        .state::<crate::SettingsState>()
        .0
        .lock()
        .map(|s| s.close_to_tray && s.lightweight_mode)
        .unwrap_or(false);
    if !lightweight {
        return;
    }
    if let Some(window) = app.get_webview_window("main") {
        if !window.is_visible().unwrap_or(true) {
            let _ = window.destroy();
        }
    }
}

/// Tauri command wrapper for `update_core_inner` with `catch_unwind` guard.
///
/// Every core update keeps the page alive while it runs; after a successful
/// one, until the page ends the hold (see `KEEP_WEBVIEW_FOR_PAGE_SECS`).
#[command]
pub async fn update_core(
    window: Window,
    state: State<'_, MihomoState>,
    url: String,
) -> Result<core_manager::CoreStartResult, String> {
    use futures_util::future::FutureExt as _;
    use std::panic::AssertUnwindSafe;

    let mut hold = WebviewHold::new(window.app_handle().clone());
    let result = AssertUnwindSafe(update_core_inner(window, state, url))
        .catch_unwind()
        .await
        .map_err(|payload| {
            let msg = crate::backend_event::panic_to_string(payload);
            crate::emit_error!(Updater, UPDATE_PANIC_GUARD, "Panic in update_core: {msg}");
            format!("Internal error in update_core: {msg}")
        })
        .and_then(std::convert::identity);
    if result.is_ok() {
        hold.after_secs = KEEP_WEBVIEW_FOR_PAGE_SECS;
    }
    drop(hold);
    result
}

/// Removes the listed files when dropped; missing files are ignored.
struct TempFileGuard(Vec<std::path::PathBuf>);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[command]
pub async fn update_geo_data(window: Window) -> Result<String, String> {
    let app = window.app_handle();
    let paths = core_manager::ensure_app_storage(app)?;
    let client = build_github_client(Some(app)).await?;
    // The checksum files are a few bytes: fetch them with the short-budget
    // metadata client so a trickling server cannot stall the update for the
    // streamed-asset ceiling before either data file starts downloading.
    let meta_client = build_metadata_client(Some(app)).await?;

    let geoip_url =
        "https://github.com/MetaCubeX/meta-rules-dat/releases/latest/download/geoip.dat";
    let geoip_sha_url =
        "https://github.com/MetaCubeX/meta-rules-dat/releases/latest/download/geoip.dat.sha256sum";
    let geosite_url =
        "https://github.com/MetaCubeX/meta-rules-dat/releases/latest/download/geosite.dat";
    let geosite_sha_url = "https://github.com/MetaCubeX/meta-rules-dat/releases/latest/download/geosite.dat.sha256sum";

    // Fetch hashes first
    emit_download_status_ext(
        &window,
        Some(UpdateComponent::GeoData),
        "Fetching verification info...",
        5,
    );

    let geoip_sha_text = meta_client
        .get_text(geoip_sha_url)
        .await
        .map_err(|e| format!("Failed to fetch GeoIP hash: {e}"))?;
    let geoip_expected_hash = geoip_sha_text
        .split_whitespace()
        .next()
        .ok_or("Invalid GeoIP hash format")?
        .to_owned();

    let geosite_sha_text = meta_client
        .get_text(geosite_sha_url)
        .await
        .map_err(|e| format!("Failed to fetch GeoSite hash: {e}"))?;
    let geosite_expected_hash = geosite_sha_text
        .split_whitespace()
        .next()
        .ok_or("Invalid GeoSite hash format")?
        .to_owned();

    // Use unpredictable temp file names to prevent TOCTOU attacks
    let temp_suffix = uuid::Uuid::new_v4();

    // Download GeoIP
    emit_download_status_ext(
        &window,
        Some(UpdateComponent::GeoData),
        "Downloading GeoIP...",
        10,
    );
    let geoip_path = paths.core_dir.join(format!("geoip_{temp_suffix}.dat.tmp"));
    let geosite_path = paths
        .core_dir
        .join(format!("geosite_{temp_suffix}.dat.tmp"));
    // Every early return below (a failed transfer or hash check, a failed
    // backup rename) must not leave a temp file behind: the names are random,
    // so nothing would ever reuse or remove it. Files already renamed into
    // place no longer exist under these names, so the guard is a no-op then.
    let _temp_files = TempFileGuard(vec![geoip_path.clone(), geosite_path.clone()]);
    stream_asset_to_file(
        &client,
        geoip_url,
        &geoip_path,
        GEO_DATA_MAX_BYTES,
        "Failed to create geoip temp file",
        |_, _, _| {},
    )
    .await?;

    emit_download_status_ext(
        &window,
        Some(UpdateComponent::GeoData),
        "Verifying GeoIP...",
        45,
    );
    verify_sha256_blocking(&geoip_path, &geoip_expected_hash).await?;

    // Download GeoSite
    emit_download_status_ext(
        &window,
        Some(UpdateComponent::GeoData),
        "Downloading GeoSite...",
        50,
    );
    stream_asset_to_file(
        &client,
        geosite_url,
        &geosite_path,
        GEO_DATA_MAX_BYTES,
        "Failed to create geosite temp file",
        |_, _, _| {},
    )
    .await?;

    emit_download_status_ext(
        &window,
        Some(UpdateComponent::GeoData),
        "Verifying GeoSite...",
        90,
    );
    verify_sha256_blocking(&geosite_path, &geosite_expected_hash).await?;

    // Apply updates — atomic swap pattern with rollback on failure.
    // Both geo files must succeed or neither is applied.
    emit_download_status_ext(
        &window,
        Some(UpdateComponent::GeoData),
        "Applying updates...",
        95,
    );
    run_blocking("Applying geo databases", {
        let (core_dir, geoip, geosite) = (
            paths.core_dir.clone(),
            geoip_path.clone(),
            geosite_path.clone(),
        );
        move || swap_in_geo_files(&core_dir, &geoip, &geosite)
    })
    .await?;

    emit_download_status_ext(
        &window,
        Some(UpdateComponent::GeoData),
        "Geo database update complete",
        100,
    );
    Ok("Geo databases updated successfully".to_owned())
}

/// Move verified `geoip.dat` / `geosite.dat` downloads into `core_dir`
/// atomically: the current files are renamed aside first, and any failed step
/// puts both back, so either both new files apply or neither does. Blocking
/// renames; run it through [`run_blocking`].
fn swap_in_geo_files(
    core_dir: &std::path::Path,
    geoip_path: &std::path::Path,
    geosite_path: &std::path::Path,
) -> Result<(), String> {
    let final_geoip = core_dir.join("geoip.dat");
    let final_geosite = core_dir.join("geosite.dat");

    // Use timestamped backup names to avoid stale backup conflicts
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let old_geoip = core_dir.join(format!("geoip.dat.bak.{ts}"));
    let old_geosite = core_dir.join(format!("geosite.dat.bak.{ts}"));

    // Move current files out of the way via rename (not copy).
    // This ensures the target path is free for the new file's rename.
    // Abort if rename fails — without backup, rollback is impossible.
    if final_geoip.exists() {
        std::fs::rename(&final_geoip, &old_geoip)
            .map_err(|e| format!("Failed to backup geoip.dat (update aborted for safety): {e}"))?;
    }
    if final_geosite.exists() {
        std::fs::rename(&final_geosite, &old_geosite).map_err(|e| {
            // geoip.dat was already moved aside: put it back before aborting.
            if old_geoip.exists() {
                let _ = std::fs::rename(&old_geoip, &final_geoip);
            }
            format!("Failed to backup geosite.dat (update aborted for safety): {e}")
        })?;
    }

    // Apply geoip (target path is now free)
    if let Err(e) = std::fs::rename(geoip_path, &final_geoip) {
        // Restore both backups: geosite.dat was already moved aside, and
        // deleting that backup here would lose the user's working file.
        if old_geoip.exists() {
            let _ = std::fs::rename(&old_geoip, &final_geoip);
        }
        if old_geosite.exists() {
            let _ = std::fs::rename(&old_geosite, &final_geosite);
        }
        return Err(format!("Failed to apply geoip: {e}"));
    }

    // Apply geosite (target path is now free)
    if let Err(e) = std::fs::rename(geosite_path, &final_geosite) {
        // geosite failed — rollback geoip too (both must succeed together)
        // Remove new geoip first so rename back won't hit "target exists"
        let _ = std::fs::remove_file(&final_geoip);
        if old_geoip.exists() {
            let _ = std::fs::rename(&old_geoip, &final_geoip);
        }
        if old_geosite.exists() {
            let _ = std::fs::rename(&old_geosite, &final_geosite);
        }
        // No backup cleanup here: a restored backup no longer exists, and one
        // whose restore failed is the only copy of the user's working file.
        return Err(format!(
            "Failed to apply geosite: {e}. Both geo files rolled back."
        ));
    }

    // Clean up backups
    let _ = std::fs::remove_file(&old_geoip);
    let _ = std::fs::remove_file(&old_geosite);
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════════
//  Client (Zephyr) self-update
// ═══════════════════════════════════════════════════════════════════════════════

const ZEPHYR_RELEASE_API: &str = "https://api.github.com/repos/Juwan-Hwang/Zephyr/releases/latest";

/// Release info returned to the frontend for Zephyr client updates.
#[derive(Debug, Serialize)]
pub struct ClientUpdateInfo {
    pub version: String,
    pub download_url: String,
    pub release_notes: String,
    pub download_digest: Option<String>,
}

/// Determine the expected asset extension for the current platform.
/// Lowercase only: asset names are lowercased before they are compared.
const fn platform_asset_extensions() -> &'static [&'static str] {
    if cfg!(target_os = "windows") {
        &[".exe", ".msi"]
    } else if cfg!(target_os = "macos") {
        &[".dmg"]
    } else {
        &[".appimage", ".deb"]
    }
}

/// Which installer variant a client release asset is: the Full package
/// bundles the core and geo data, the Lite package is the smaller
/// client-only download for a machine whose core is already in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientVariant {
    Full,
    Lite,
}

impl ClientVariant {
    /// The fragment marking this variant in an asset name, right before the
    /// extension (the `-full` in `Zephyr_2.5.0_linux-x86_64-full.deb`).
    const fn name_marker(self) -> &'static str {
        match self {
            Self::Full => "-full",
            Self::Lite => "-lite",
        }
    }

    /// Parse the variant the frontend passes to `update_client`.
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "full" => Some(Self::Full),
            "lite" => Some(Self::Lite),
            _ => None,
        }
    }
}

/// Whether a lowercased asset name carries the variant's marker.
fn asset_matches_variant(lower_name: &str, variant: ClientVariant) -> bool {
    let marker = variant.name_marker();
    lower_name.contains(&format!("{marker}."))
        || lower_name.ends_with(marker)
        || lower_name.contains(&format!("{marker}-"))
}

/// The platform's `os-arch` string as it appears in client asset names.
fn client_target_triple() -> String {
    format!(
        "{}-{}",
        std::env::consts::OS,
        if std::env::consts::ARCH == "x86_64" {
            "x86_64"
        } else if std::env::consts::ARCH == "aarch64" {
            "aarch64"
        } else {
            std::env::consts::ARCH
        }
    )
}

/// Select the best installer asset from a GitHub release for the current platform.
fn select_client_asset(assets: &[GithubAsset]) -> Result<&GithubAsset, String> {
    select_client_asset_inner(
        assets,
        platform_asset_extensions(),
        &client_target_triple(),
        None,
    )
}

/// Select the installer asset for one platform. A variant preference only
/// ranks the platform's own assets; when none of them carries it — or none
/// matches the platform at all — the unpreferred order decides, so an
/// update never fails just because a variant is missing from the release.
fn select_client_asset_inner<'a>(
    assets: &'a [GithubAsset],
    extensions: &[&str],
    target_triple: &str,
    variant: Option<ClientVariant>,
) -> Result<&'a GithubAsset, String> {
    let lower_extensions: Vec<String> = extensions.iter().map(|ext| ext.to_lowercase()).collect();
    // (needs the target triple, needs the variant marker), strictest first.
    let mut passes: Vec<(bool, bool)> = Vec::new();
    if variant.is_some() {
        passes.push((true, true));
    }
    passes.push((true, false));
    passes.push((false, false));

    for (need_triple, need_variant) in passes {
        for asset in assets {
            let lower = asset.name.to_lowercase();
            if !lower_extensions.iter().any(|ext| lower.ends_with(ext)) {
                continue;
            }
            if need_triple && !lower.contains(target_triple) {
                continue;
            }
            if need_variant && !variant.is_some_and(|v| asset_matches_variant(&lower, v)) {
                continue;
            }
            return Ok(asset);
        }
    }

    Err("No suitable installer asset found for this platform".to_owned())
}

/// Whether `remote` is a newer dotted version than `local`
/// ("v1.19.8" against "1.19.7"): numeric components compare in order; with
/// equal numbers, a stable release is newer than a pre-release of it.
fn version_is_newer(remote: &str, local: &str) -> bool {
    fn parse(version: &str) -> (Vec<u64>, bool) {
        let stripped = strip_version_prefix(version);
        let (main, pre_release) = match stripped.split_once('-') {
            Some((main, _)) => (main, true),
            None => (stripped, false),
        };
        let parts = main
            .split('.')
            .map(|part| {
                part.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect();
        (parts, pre_release)
    }
    let (remote_parts, remote_pre) = parse(remote);
    let (local_parts, local_pre) = parse(local);
    let len = remote_parts.len().max(local_parts.len());
    for i in 0..len {
        let remote_part = remote_parts.get(i).copied().unwrap_or(0);
        let local_part = local_parts.get(i).copied().unwrap_or(0);
        if remote_part != local_part {
            return remote_part > local_part;
        }
    }
    local_pre && !remote_pre
}

/// Whether a newer core release exists than the core installed here.
/// `None` when that cannot be determined: no core installed, its version
/// unreadable, or the release lookup failed.
async fn core_update_available(app: &tauri::AppHandle) -> Option<bool> {
    let latest = fetch_latest_release(Some(app)).await.ok()?;
    let current = crate::core_manager::core::core_process::get_core_version(app.clone())
        .await
        .ok()?;
    Some(version_is_newer(&latest.tag_name, &current))
}

/// Which installer variant a client update downloads when the caller did
/// not choose one. The Full package carries the core, so it is the pick
/// whenever the core also has an update — and the safe fallback when the
/// core state is unknown. With the installed core already current, the
/// Lite package is enough and much smaller.
async fn preferred_client_variant(app: &tauri::AppHandle) -> ClientVariant {
    match core_update_available(app).await {
        Some(false) => ClientVariant::Lite,
        _ => ClientVariant::Full,
    }
}

/// Fetch the latest Zephyr release info, picking the installer to download.
/// A `variant` steers the pick; `None` keeps the unpreferred order, which is
/// what a plain version check wants.
async fn fetch_client_update_info(
    app: &tauri::AppHandle,
    variant: Option<ClientVariant>,
) -> Result<ClientUpdateInfo, String> {
    let client = build_metadata_client(Some(app)).await?;

    let body = client
        .get_text(ZEPHYR_RELEASE_API)
        .await
        .map_err(|e| format!("Failed to fetch Zephyr release info: {e}"))?;

    let release: GithubRelease = serde_json::from_str(&body)
        .map_err(|e| format!("Failed to parse Zephyr release info: {e}"))?;

    let asset = match variant {
        Some(preferred) => select_client_asset_inner(
            &release.assets,
            platform_asset_extensions(),
            &client_target_triple(),
            Some(preferred),
        )?,
        None => select_client_asset(&release.assets)?,
    };
    let download_url = format!(
        "https://github.com/Juwan-Hwang/Zephyr/releases/download/{}/{}",
        release.tag_name, asset.name
    );

    let version = strip_version_prefix(&release.tag_name).to_owned();

    Ok(ClientUpdateInfo {
        version,
        download_url,
        release_notes: release.body.unwrap_or_default(),
        download_digest: asset.digest.clone(),
    })
}

/// Why a Flatpak build refuses every client self-update step (#1449).
const FLATPAK_SELF_UPDATE_DISABLED: &str =
    "The Flatpak version is updated by Flatpak. Check for updates in your software center.";

/// Check for the latest Zephyr client version.
#[command]
pub async fn get_latest_client_version(app: tauri::AppHandle) -> Result<ClientUpdateInfo, String> {
    // A Flatpak build never updates itself, so it does not look either.
    if crate::core_manager::core::core_process::is_flatpak() {
        return Err(FLATPAK_SELF_UPDATE_DISABLED.to_owned());
    }
    fetch_client_update_info(&app, None).await
}

/// Download and open the Zephyr client installer. `variant` is the
/// installer's explicit choice ("full" / "lite") when the page offered one;
/// without it, the download follows `preferred_client_variant`.
#[command]
pub async fn update_client(window: Window, variant: Option<String>) -> Result<String, String> {
    // The page awaits this step to report its outcome.
    let _hold = WebviewHold::new(window.app_handle().clone());
    let parsed_variant = variant.and_then(|value| ClientVariant::parse(&value));
    update_client_inner(&window, parsed_variant).await
}

async fn update_client_inner(
    window: &Window,
    variant: Option<ClientVariant>,
) -> Result<String, String> {
    // Portable mode: cannot self-update (exe is locked while running)
    if crate::core_manager::core::core_process::is_portable_mode() {
        return Err("Portable version does not support self-update. Please download the latest release manually.".to_owned());
    }
    // Flatpak: the sandbox's app files are read-only and Flatpak owns updates.
    if crate::core_manager::core::core_process::is_flatpak() {
        return Err(FLATPAK_SELF_UPDATE_DISABLED.to_owned());
    }

    emit_download_status_ext(
        window,
        Some(UpdateComponent::Client),
        "Checking for Zephyr updates...",
        5,
    );

    // An explicit choice from the page wins; otherwise the Full package is
    // the pick when the core also has an update, the Lite one when the
    // installed core is already current.
    let chosen_variant = match variant {
        Some(explicit) => explicit,
        None => preferred_client_variant(window.app_handle()).await,
    };
    let info = fetch_client_update_info(window.app_handle(), Some(chosen_variant)).await?;

    // Compare with current version
    let current = env!("CARGO_PKG_VERSION");
    if info.version == current {
        return Ok("Already up to date".to_owned());
    }

    emit_download_status_ext(
        window,
        Some(UpdateComponent::Client),
        "Downloading Zephyr update...",
        10,
    );

    // Create temp directory for the installer
    let temp_dir = std::env::temp_dir().join(format!("zephyr_update_{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&temp_dir)
        .await
        .map_err(|e| format!("Failed to create temp dir: {e}"))?;

    // Determine file extension from download URL
    let asset_name = info
        .download_url
        .rsplit('/')
        .next()
        .unwrap_or("Zephyr-installer");
    let dest_path = temp_dir.join(asset_name);

    // Download the installer
    download_release_asset(
        window,
        &info.download_url,
        &dest_path,
        UpdateComponent::Client,
    )
    .await?;

    // The release must carry a well-formed SHA256 digest: a missing or
    // unparseable one means the installer cannot be checked, so it is refused.
    let Some(hash) = info.download_digest.as_deref().and_then(|digest| {
        digest
            .strip_prefix("sha256:")
            .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
    }) else {
        let _ = tokio::fs::remove_file(&dest_path).await;
        return Err(
            "No valid integrity digest available for this release. Installer was deleted for security."
                .to_owned(),
        );
    };
    emit_download_status_ext(
        window,
        Some(UpdateComponent::Client),
        "Verifying installer integrity...",
        93,
    );
    remove_on_err(
        verify_sha256_blocking(&dest_path, hash).await.map_err(|e| {
            format!("SHA256 verification failed: {e}. Installer deleted for security.")
        }),
        &dest_path,
    )
    .await?;

    // Verify Minisign Ed25519 signature
    let minisig_url = format!("{}.minisig", info.download_url);
    emit_download_status_ext(
        window,
        Some(UpdateComponent::Client),
        "Downloading signature...",
        94,
    );

    // A signature is metadata: the short metadata budget, not the 30-minute
    // asset window, so a trickling server cannot stall the update here.
    let sig_client = remove_on_err(
        build_metadata_client(Some(window.app_handle()))
            .await
            .map_err(|e| {
                format!(
                    "Failed to prepare signature download: {e}. Installer deleted for security."
                )
            }),
        &dest_path,
    )
    .await?;
    // 4 KB is more than enough for a Minisign signature. The cap is enforced
    // while reading, so an oversized body stops at 4 KB instead of buffering
    // the full metadata budget first. `get_text_capped` retries once through
    // the managed core when the body fails after the headers arrived.
    const MAX_SIG_SIZE: usize = 4096;
    let signature_content = remove_on_err(
        sig_client
            .get_text_capped(&minisig_url, MAX_SIG_SIZE)
            .await
            .map_err(|e| {
                format!("Failed to download signature: {e}. Installer deleted for security.")
            }),
        &dest_path,
    )
    .await?;

    emit_download_status_ext(
        window,
        Some(UpdateComponent::Client),
        "Verifying signature...",
        95,
    );
    let signature_check = run_blocking("Signature verification", {
        let installer = dest_path.clone();
        move || crate::minisign_verify::verify_minisign_signature(&installer, &signature_content)
    })
    .await;
    remove_on_err(
        signature_check.map_err(|e| format!("{e}. Installer deleted for security.")),
        &dest_path,
    )
    .await?;

    // An AppImage is launched as a program, and a freshly written download
    // carries no executable bit — set it, or opening the file would fail.
    if dest_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("appimage"))
    {
        core_manager::ensure_executable(&dest_path)?;
    }

    emit_download_status_ext(
        window,
        Some(UpdateComponent::Client),
        "Opening installer...",
        96,
    );

    // Open the installer with the system default application
    tauri_plugin_opener::open_path(&dest_path, None::<&str>)
        .map_err(|e| format!("Failed to open installer: {e}"))?;

    emit_download_status_ext(
        window,
        Some(UpdateComponent::Client),
        "Installer launched",
        100,
    );

    Ok(format!(
        "Zephyr {} installer downloaded and opened",
        info.version
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn geo_backups(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.contains(".bak."))
            .collect()
    }

    #[test]
    fn geo_swap_applies_both_files_and_drops_backups() {
        let dir = tempfile::tempdir().unwrap();
        let (geoip_tmp, geosite_tmp) = (dir.path().join("ip.tmp"), dir.path().join("site.tmp"));
        std::fs::write(dir.path().join("geoip.dat"), b"old ip").unwrap();
        std::fs::write(dir.path().join("geosite.dat"), b"old site").unwrap();
        std::fs::write(&geoip_tmp, b"new ip").unwrap();
        std::fs::write(&geosite_tmp, b"new site").unwrap();

        swap_in_geo_files(dir.path(), &geoip_tmp, &geosite_tmp).unwrap();

        assert_eq!(
            std::fs::read(dir.path().join("geoip.dat")).unwrap(),
            b"new ip"
        );
        assert_eq!(
            std::fs::read(dir.path().join("geosite.dat")).unwrap(),
            b"new site"
        );
        assert!(!geoip_tmp.exists() && !geosite_tmp.exists());
        assert!(geo_backups(dir.path()).is_empty());
    }

    #[test]
    fn geo_swap_failure_restores_both_previous_files() {
        let dir = tempfile::tempdir().unwrap();
        let geoip_tmp = dir.path().join("ip.tmp");
        std::fs::write(dir.path().join("geoip.dat"), b"old ip").unwrap();
        std::fs::write(dir.path().join("geosite.dat"), b"old site").unwrap();
        std::fs::write(&geoip_tmp, b"new ip").unwrap();

        // The geosite download is missing, so its rename fails after geoip applied.
        let err =
            swap_in_geo_files(dir.path(), &geoip_tmp, &dir.path().join("missing.tmp")).unwrap_err();

        assert!(err.contains("Both geo files rolled back"), "{err}");
        assert_eq!(
            std::fs::read(dir.path().join("geoip.dat")).unwrap(),
            b"old ip"
        );
        assert_eq!(
            std::fs::read(dir.path().join("geosite.dat")).unwrap(),
            b"old site"
        );
        assert!(geo_backups(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn discarded_partial_download_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial.tmp");
        let mut file = tokio::fs::File::create(&path).await.unwrap();
        write_download_chunk(&mut file, b"chunk").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"chunk");

        discard_partial_download(file, &path).await;
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn rollback_puts_the_backup_binary_back() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("core-bin");
        let backup = dir.path().join("core-bin.backup");
        std::fs::write(&exe, b"new").unwrap();
        std::fs::write(&backup, b"old").unwrap();
        let message = roll_back_core_binary(&exe, &backup, "exited").await;
        assert!(
            message.contains("Rolled back to previous version"),
            "{message}"
        );
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        assert!(!backup.exists());

        // Nothing to put back: the failed binary stays and the report says so.
        std::fs::write(&exe, b"newer").unwrap();
        let message = roll_back_core_binary(&exe, &backup, "exited").await;
        assert!(message.contains("Rollback not available"), "{message}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"newer");
    }

    #[tokio::test]
    async fn rollback_leaves_a_still_running_new_core_alone() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("core-bin");
        let backup = dir.path().join("core-bin.backup");
        std::fs::write(&exe, b"new").unwrap();
        std::fs::write(&backup, b"old").unwrap();
        let error = format!(
            "health check failed ({}; stopping the core will clean it up)",
            core_manager::core::tun_manager::ROOT_CORE_STILL_RUNNING
        );
        let message = roll_back_core_binary(&exe, &backup, &error).await;
        assert!(message.contains("still running"), "{message}");
        assert!(!message.contains("Rolled back"), "{message}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(std::fs::read(&backup).unwrap(), b"old");
    }

    #[test]
    fn test_strip_lowercase_v() {
        assert_eq!(strip_version_prefix("v1.18.0"), "1.18.0");
    }

    #[test]
    fn test_strip_uppercase_v() {
        assert_eq!(strip_version_prefix("V1.18.0"), "1.18.0");
    }

    #[test]
    fn test_no_prefix() {
        assert_eq!(strip_version_prefix("1.18.0"), "1.18.0");
    }

    #[test]
    fn test_empty() {
        assert_eq!(strip_version_prefix(""), "");
    }

    #[test]
    fn test_only_v() {
        assert_eq!(strip_version_prefix("v"), "");
    }

    #[test]
    fn test_only_uppercase_v() {
        assert_eq!(strip_version_prefix("V"), "");
    }

    #[test]
    fn test_lowercase_v_priority_over_uppercase() {
        assert_eq!(strip_version_prefix("vV1.0"), "V1.0");
    }

    /// The hold is one process-wide state: its tests take turns.
    static HOLD_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn set_hold(steps: usize, until: u64, hidden: bool) {
        let mut hold = hold_state();
        hold.steps = steps;
        hold.until = until;
        hold.floor = 0;
        hold.hidden = hidden;
        hold.page_busy = false;
    }

    #[test]
    fn test_keep_webview_hold_expires() {
        let _turn = HOLD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let set = set_hold;
        set(2, u64::MAX, false);
        // A step ending while another runs keeps the hold unbounded.
        assert!(!end_update_step(KEEP_WEBVIEW_AFTER_SECS));
        assert_eq!(hold_state().until, u64::MAX);
        assert!(keep_webview_on_close());
        assert!(!take_release_due());
        // While a step runs, the page cannot end the hold early.
        assert!(!shorten_hold(KEEP_WEBVIEW_AFTER_SECS));
        assert_eq!(hold_state().until, u64::MAX);
        assert!(end_update_step(KEEP_WEBVIEW_FOR_PAGE_SECS));
        assert!(keep_webview_on_close());
        assert!(!take_release_due());
        // The page ends the long hold once; a later call changes nothing.
        assert!(shorten_hold(KEEP_WEBVIEW_AFTER_SECS));
        assert!(hold_state().until <= now_secs() + KEEP_WEBVIEW_AFTER_SECS);
        assert!(!shorten_hold(KEEP_WEBVIEW_AFTER_SECS));
        assert!(keep_webview_on_close());
        // Lapsed: the hidden page is due for release once.
        hold_state().until = 0;
        assert!(take_release_due());
        assert!(!take_release_due());
        assert!(!keep_webview_on_close());
        assert!(!take_release_due());
        // An unbalanced end never underflows.
        assert!(end_update_step(KEEP_WEBVIEW_AFTER_SECS));
        assert_eq!(hold_state().steps, 0);
        set(0, 0, false);
    }

    #[test]
    fn test_later_step_keeps_the_core_update_bound() {
        let _turn = HOLD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set_hold(1, u64::MAX, false);
        // The core update ends and leaves the page its long wait.
        assert!(end_update_step(KEEP_WEBVIEW_FOR_PAGE_SECS));
        let bound = hold_state().until;
        assert!(bound >= now_secs() + KEEP_WEBVIEW_FOR_PAGE_SECS - 1);
        // The app installer runs and ends: the long wait still stands.
        begin_update_step();
        assert_eq!(hold_state().until, u64::MAX);
        assert!(end_update_step(KEEP_WEBVIEW_AFTER_SECS));
        assert_eq!(hold_state().until, bound);
        assert_eq!(hold_state().floor, 0);
        // The page then ends it itself.
        assert!(shorten_hold(KEEP_WEBVIEW_AFTER_SECS));
        assert!(hold_state().until <= now_secs() + KEEP_WEBVIEW_AFTER_SECS);
        set_hold(0, 0, false);
    }

    #[test]
    fn test_overlapping_step_keeps_the_core_update_bound() {
        let _turn = HOLD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The core update ends while the app installer still runs.
        set_hold(2, u64::MAX, false);
        assert!(!end_update_step(KEEP_WEBVIEW_FOR_PAGE_SECS));
        assert_eq!(hold_state().until, u64::MAX);
        // The installer ends last with the short bound: the long one stands.
        assert!(end_update_step(KEEP_WEBVIEW_AFTER_SECS));
        assert!(hold_state().until >= now_secs() + KEEP_WEBVIEW_FOR_PAGE_SECS - 1);
        assert_eq!(hold_state().floor, 0);
        set_hold(0, 0, false);
    }

    #[test]
    fn test_reopen_cancels_pending_release() {
        let _turn = HOLD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A close during the hold hid the page; the user then reopened it
        // and hid it with the shortcut: the lapsed hold must not destroy it.
        set_hold(0, u64::MAX, false);
        assert!(keep_webview_on_close());
        window_reopened();
        hold_state().until = 0;
        assert!(!take_release_due());
        set_hold(0, 0, false);
    }

    #[test]
    fn test_release_wait_covers_a_longer_hold() {
        assert_eq!(release_wait_secs(0, 100, 30), 30);
        assert_eq!(release_wait_secs(110, 100, 30), 30);
        assert_eq!(release_wait_secs(1900, 100, 30), 1800);
        assert_eq!(release_wait_secs(u64::MAX, 100, 30), 30);
    }

    #[test]
    fn test_page_busy_holds_the_page() {
        let _turn = HOLD_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let set = set_hold;
        // Network work in the page outlasts a lapsed update hold.
        set(0, 0, true);
        assert!(!mark_page_busy(true, KEEP_WEBVIEW_AFTER_SECS));
        assert!(!take_release_due());
        assert!(keep_webview_on_close());
        // Once it ends, the hidden page gets the grace period, then is due.
        assert!(mark_page_busy(false, KEEP_WEBVIEW_AFTER_SECS));
        assert!(!take_release_due());
        hold_state().until = 0;
        assert!(take_release_due());
        // Work that ends with no page hidden schedules nothing.
        assert!(!mark_page_busy(true, KEEP_WEBVIEW_AFTER_SECS));
        hold_state().hidden = false;
        assert!(!mark_page_busy(false, KEEP_WEBVIEW_AFTER_SECS));
        // An update hold that lasts longer is not shortened.
        set(1, u64::MAX, true);
        assert!(mark_page_busy(false, KEEP_WEBVIEW_AFTER_SECS));
        assert_eq!(hold_state().until, u64::MAX);
        set(0, 0, false);
    }

    // ── select_release_asset_inner tests ──

    fn make_asset(name: &str) -> GithubAsset {
        GithubAsset {
            name: name.to_owned(),
            digest: None,
        }
    }

    /// Path 1: v3-capable CPU + v3 asset present → selects v3.
    #[test]
    fn test_select_asset_v3_on_v3_cpu() {
        let assets = vec![
            make_asset("mihomo-windows-amd64-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-compatible-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v3-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v3-go120-v1.19.28.zip"),
        ];
        let sel = select_release_asset_inner(&assets, "windows", "amd64", true).unwrap();
        assert_eq!(sel.name, "mihomo-windows-amd64-v3-v1.19.28.zip");
    }

    /// Path 2: non-v3 CPU → selects compatible.
    #[test]
    fn test_select_asset_compatible_on_old_cpu() {
        let assets = vec![
            make_asset("mihomo-windows-amd64-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-compatible-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v3-v1.19.28.zip"),
        ];
        let sel = select_release_asset_inner(&assets, "windows", "amd64", false).unwrap();
        assert_eq!(sel.name, "mihomo-windows-amd64-compatible-v1.19.28.zip");
    }

    /// Path 3: ARM64 → selects plain arm64 asset (no variant logic).
    #[test]
    fn test_select_asset_arm64() {
        let assets = vec![
            make_asset("mihomo-linux-arm64-v1.19.28.gz"),
            make_asset("mihomo-windows-arm64-v1.19.28.zip"),
        ];
        let sel = select_release_asset_inner(&assets, "windows", "arm64", false).unwrap();
        assert_eq!(sel.name, "mihomo-windows-arm64-v1.19.28.zip");
    }

    /// Path 4: v3 CPU but v3 asset missing → falls back to compatible.
    #[test]
    fn test_select_asset_v3_missing_fallback() {
        let assets = vec![
            make_asset("mihomo-linux-amd64-v1.19.28.gz"),
            make_asset("mihomo-linux-amd64-compatible-v1.19.28.gz"),
            // No -v3- asset!
        ];
        let sel = select_release_asset_inner(&assets, "linux", "amd64", true).unwrap();
        assert_eq!(sel.name, "mihomo-linux-amd64-compatible-v1.19.28.gz");
    }

    /// Go-version variants (go120, go121, …) must never be selected.
    #[test]
    fn test_select_asset_excludes_go_variants() {
        let assets = vec![
            make_asset("mihomo-windows-amd64-v3-go120-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v3-go124-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-compatible-v1.19.28.zip"),
        ];
        // v3 is "supported" but only go-variants exist → should fall back to compatible.
        let sel = select_release_asset_inner(&assets, "windows", "amd64", true).unwrap();
        assert_eq!(sel.name, "mihomo-windows-amd64-compatible-v1.19.28.zip");
    }

    /// No matching asset at all → error.
    #[test]
    fn test_select_asset_not_found() {
        let assets = vec![make_asset("mihomo-darwin-arm64-v1.19.28.gz")];
        let result = select_release_asset_inner(&assets, "windows", "amd64", true);
        assert!(result.is_err());
    }

    /// Branch 3 safety: non-v3 CPU, no compatible asset, v3 asset present →
    /// must select the plain asset, never the v3 asset (would cause SIGILL).
    #[test]
    fn test_select_asset_branch3_never_v3_on_old_cpu() {
        let assets = vec![
            make_asset("mihomo-windows-amd64-v3-v1.19.28.zip"),
            make_asset("mihomo-windows-amd64-v1.19.28.zip"),
        ];
        let sel = select_release_asset_inner(&assets, "windows", "amd64", false).unwrap();
        assert_eq!(sel.name, "mihomo-windows-amd64-v1.19.28.zip");
    }

    /// Branch 3 safety: v3 CPU but no v3/compatible assets, only plain →
    /// should select the plain asset.
    #[test]
    fn test_select_asset_branch3_plain_only() {
        let assets = vec![make_asset("mihomo-linux-amd64-v1.19.28.gz")];
        let sel = select_release_asset_inner(&assets, "linux", "amd64", true).unwrap();
        assert_eq!(sel.name, "mihomo-linux-amd64-v1.19.28.gz");
    }

    // ── select_client_asset_inner tests ──

    /// A Linux `x86_64` release listing, Lite listed before Full on purpose:
    /// the variant preference, not the listing order, must decide.
    fn client_assets() -> Vec<GithubAsset> {
        vec![
            make_asset("Zephyr_2.5.0_linux-x86_64-lite.deb"),
            make_asset("Zephyr_2.5.0_linux-x86_64-full.deb"),
            make_asset("Zephyr_2.5.0_linux-aarch64-full.deb"),
            make_asset("Zephyr_2.5.0_windows-x86_64-setup-full.exe"),
        ]
    }

    #[test]
    fn test_client_asset_full_preference_picks_full() {
        let assets = client_assets();
        let sel = select_client_asset_inner(
            &assets,
            &[".appimage", ".deb"],
            "linux-x86_64",
            Some(ClientVariant::Full),
        )
        .unwrap();
        assert_eq!(sel.name, "Zephyr_2.5.0_linux-x86_64-full.deb");
    }

    #[test]
    fn test_client_asset_lite_preference_picks_lite() {
        let assets = client_assets();
        let sel = select_client_asset_inner(
            &assets,
            &[".appimage", ".deb"],
            "linux-x86_64",
            Some(ClientVariant::Lite),
        )
        .unwrap();
        assert_eq!(sel.name, "Zephyr_2.5.0_linux-x86_64-lite.deb");
    }

    #[test]
    fn test_client_asset_missing_variant_falls_back() {
        // No Lite asset in the release: a Lite preference still gets the
        // platform's Full asset instead of failing the update.
        let assets = vec![
            make_asset("Zephyr_2.5.0_linux-x86_64-full.deb"),
            make_asset("Zephyr_2.5.0_linux-aarch64-full.deb"),
        ];
        let sel = select_client_asset_inner(
            &assets,
            &[".appimage", ".deb"],
            "linux-x86_64",
            Some(ClientVariant::Lite),
        )
        .unwrap();
        assert_eq!(sel.name, "Zephyr_2.5.0_linux-x86_64-full.deb");
    }

    #[test]
    fn test_client_asset_no_preference_keeps_listing_order() {
        let assets = client_assets();
        let sel = select_client_asset_inner(&assets, &[".appimage", ".deb"], "linux-x86_64", None)
            .unwrap();
        assert_eq!(sel.name, "Zephyr_2.5.0_linux-x86_64-lite.deb");
    }

    #[test]
    fn test_client_asset_appimage_matches_any_name_case() {
        // Release assets carry ".AppImage"; the lowercase extension entry
        // must still match once the name is lowercased for comparison.
        let assets = vec![
            make_asset("Zephyr_2.5.0_linux-x86_64-full.AppImage"),
            make_asset("Zephyr_2.5.0_linux-x86_64-full.deb"),
        ];
        let sel = select_client_asset_inner(&assets, &[".appimage"], "linux-x86_64", None).unwrap();
        assert_eq!(sel.name, "Zephyr_2.5.0_linux-x86_64-full.AppImage");
    }

    #[test]
    fn test_client_asset_variant_never_reorders_the_fallback() {
        // Nothing matches the platform triple: the variant preference must
        // not reorder the legacy fallback — the first extension match wins.
        let assets = vec![
            make_asset("Zephyr_2.5.0_linux-aarch64-lite.deb"),
            make_asset("Zephyr_2.5.0_linux-aarch64-full.deb"),
        ];
        let sel = select_client_asset_inner(
            &assets,
            &[".appimage", ".deb"],
            "linux-x86_64",
            Some(ClientVariant::Full),
        )
        .unwrap();
        assert_eq!(sel.name, "Zephyr_2.5.0_linux-aarch64-lite.deb");
    }

    #[test]
    fn test_client_variant_parse() {
        assert_eq!(ClientVariant::parse("full"), Some(ClientVariant::Full));
        assert_eq!(ClientVariant::parse(" Lite "), Some(ClientVariant::Lite));
        assert_eq!(ClientVariant::parse("portable"), None);
        assert_eq!(ClientVariant::parse(""), None);
    }

    #[test]
    fn test_version_is_newer() {
        assert!(version_is_newer("v1.19.8", "v1.19.7"));
        assert!(version_is_newer("1.19.8", "1.19.7"));
        assert!(version_is_newer("v1.20.0", "v1.19.9"));
        assert!(!version_is_newer("v1.19.8", "v1.19.8"));
        assert!(!version_is_newer("v1.19.7", "v1.19.8"));
        // Same numbers: the stable release is newer than its pre-release.
        assert!(version_is_newer("v1.19.8", "v1.19.8-alpha.1"));
        assert!(!version_is_newer("v1.19.8-alpha.1", "v1.19.8"));
        assert!(!version_is_newer("v1.19.8-alpha.1", "v1.19.8-alpha.1"));
    }

    // ── construct_release_from_tag tests ──

    /// Constructing from a tag produces assets that `select_release_asset_inner` can resolve.
    #[test]
    fn test_construct_release_amd64_v3() {
        let release = construct_release_from_tag("v1.19.28").unwrap();
        assert_eq!(release.tag_name, "v1.19.28");
        let (os_tag, arch_tag) = current_platform_tags().unwrap();
        // v3/compatible variants are generated for all amd64 platforms
        // (Linux, Windows, macOS — verified against actual releases).
        if arch_tag == "amd64" {
            assert!(release.assets.len() >= 3); // v3 + compatible + plain
            let sel = select_release_asset_inner(&release.assets, os_tag, arch_tag, true).unwrap();
            assert!(sel.name.contains("-v3-"));
        }
    }

    /// Atom feed XML parsing: extract tag from a minimal valid feed.
    #[test]
    fn test_atom_feed_parsing() {
        let xml = r#"<?xml version="1.0"?>
<feed>
  <entry>
    <id>tag:github.com,2008:repository/123</id>
    <title>v1.19.28</title>
  </entry>
  <entry>
    <title>v1.19.27</title>
  </entry>
</feed>"#;
        let tag = parse_tag_from_atom_feed(xml).unwrap();
        assert_eq!(tag, "v1.19.28");
    }

    /// Atom feed with `<title type="text">` attribute (GitHub uses this).
    #[test]
    fn test_atom_feed_parsing_with_attributes() {
        let xml = r#"<?xml version="1.0"?>
<feed>
  <entry>
    <title type="text">v1.19.28</title>
  </entry>
</feed>"#;
        let tag = parse_tag_from_atom_feed(xml).unwrap();
        assert_eq!(tag, "v1.19.28");
    }

    /// Atom feed with `<entry xmlns="...">` attribute (namespace declarations).
    #[test]
    fn test_atom_feed_parsing_with_entry_attributes() {
        let xml = r#"<?xml version="1.0"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <title>v1.19.28</title>
  </entry>
</feed>"#;
        let tag = parse_tag_from_atom_feed(xml).unwrap();
        assert_eq!(tag, "v1.19.28");
    }

    /// Malformed feed with no entries.
    #[test]
    fn test_atom_feed_no_entries() {
        let xml = r#"<?xml version="1.0"?><feed></feed>"#;
        assert!(parse_tag_from_atom_feed(xml).is_err());
    }

    /// Atom feed with pre-release as the first entry → should skip it
    /// and return the first stable release.
    #[test]
    fn test_atom_feed_skips_prereleases() {
        let xml = r#"<?xml version="1.0"?>
<feed>
  <entry>
    <title>v1.19.29-alpha1</title>
  </entry>
  <entry>
    <title>v1.19.28</title>
  </entry>
  <entry>
    <title>v1.19.27</title>
  </entry>
</feed>"#;
        let tag = parse_tag_from_atom_feed(xml).unwrap();
        assert_eq!(tag, "v1.19.28");
    }

    /// All entries are pre-releases → error.
    #[test]
    fn test_atom_feed_all_prereleases() {
        let xml = r#"<?xml version="1.0"?>
<feed>
  <entry>
    <title>v1.19.29-alpha1</title>
  </entry>
  <entry>
    <title>v1.19.29-beta1</title>
  </entry>
</feed>"#;
        assert!(parse_tag_from_atom_feed(xml).is_err());
    }

    // ── is_prerelease tests ──

    #[test]
    fn test_is_prerelease_alpha() {
        assert!(is_prerelease("v1.19.29-alpha1"));
    }

    #[test]
    fn test_is_prerelease_beta() {
        assert!(is_prerelease("v1.19.29-beta2"));
    }

    #[test]
    fn test_is_prerelease_rc() {
        assert!(is_prerelease("v1.19.29-rc1"));
    }

    #[test]
    fn test_is_prerelease_stable() {
        assert!(!is_prerelease("v1.19.28"));
    }

    // ── parse_digest tests ──

    #[test]
    fn test_parse_digest_valid() {
        let hash = "a".repeat(64);
        let digest = format!("sha256:{hash}");
        assert_eq!(parse_digest(&digest).as_deref(), Some(&hash[..]));
    }

    #[test]
    fn test_parse_digest_uppercase_normalised() {
        let hash = "A".repeat(64);
        let digest = format!("sha256:{hash}");
        assert_eq!(parse_digest(&digest).as_deref(), Some(&"a".repeat(64)[..]));
    }

    #[test]
    fn test_parse_digest_wrong_prefix() {
        assert_eq!(parse_digest("md5:abc"), None);
    }

    #[test]
    fn test_parse_digest_too_short() {
        assert_eq!(parse_digest("sha256:abc"), None);
    }

    #[test]
    fn test_parse_digest_non_hex() {
        let digest = format!("sha256:{}", "g".repeat(64));
        assert_eq!(parse_digest(&digest), None);
    }

    // ── cache_digests + get_expected_sha256 cache lookup tests ──

    #[test]
    fn test_cache_digests_populates_cache() {
        let release = GithubRelease {
            tag_name: "v1.19.28".to_owned(),
            assets: vec![
                GithubAsset {
                    name: "mihomo-windows-amd64-v3-v1.19.28.zip".to_owned(),
                    digest: Some(format!("sha256:{}", "a".repeat(64))),
                },
                GithubAsset {
                    name: "mihomo-linux-arm64-v1.19.28.gz".to_owned(),
                    digest: None,
                },
            ],
            body: None,
        };
        cache_digests(&release);

        // Clone out of the lock to avoid holding the MutexGuard.
        let (tag, digests) = DIGEST_CACHE.lock().unwrap().clone().unwrap();
        assert_eq!(tag, "v1.19.28");
        assert_eq!(digests.len(), 1); // Only the asset with a digest
        let first = digests.first().unwrap();
        assert_eq!(first.0, "mihomo-windows-amd64-v3-v1.19.28.zip");
    }

    // -- Snapshot tests for URL formatting ---------------------------------

    #[test]
    fn snapshot_build_asset_download_url() {
        insta::assert_snapshot!(build_asset_download_url(
            "v1.18.0",
            "mihomo-linux-amd64-v1.18.0.gz"
        ));
    }

    #[test]
    fn snapshot_build_asset_download_url_windows() {
        insta::assert_snapshot!(build_asset_download_url(
            "v1.19.28",
            "mihomo-windows-amd64-v3-v1.19.28.zip"
        ));
    }

    #[test]
    fn test_is_trusted_update_url_requires_https() {
        assert!(is_trusted_update_url(
            "https://github.com/MetaCubeX/mihomo/releases/download/v1.18.0/mihomo-linux-amd64.gz"
        ));
        assert!(is_trusted_update_url(
            "https://objects.githubusercontent.com/asset.zip"
        ));
        assert!(is_trusted_update_url("https://sub.github.com/test"));
        assert!(!is_trusted_update_url("http://github.com/release.zip"));
        assert!(!is_trusted_update_url("ftp://github.com/release.zip"));
        assert!(!is_trusted_update_url("https://evilgithub.com/malware"));
        assert!(!is_trusted_update_url("https://not-github.com/malware"));
    }
}
