//! Command-line runner, for testing the checks outside the app and for the
//! scheduled drift check.
//!
//! ```text
//! zephyr-unlock [--proxy URL] [--only id,id] [--json] [--list]
//! zephyr-unlock drift [--proxy URL] [--only id,id] [--json] [--skip-lists] [--skip-rules]
//!                     [--report-json FILE] [--report-md FILE] [--regions-out FILE]
//! ```
//!
//! `drift` prints the Markdown report (or the JSON with `--json`). Finding
//! drift never changes the exit status; read `drift` in the JSON to decide.
//! Exit 2: bad arguments (an unknown `--only` id, also with `--list`, a
//! missing value, an invalid `--proxy` or environment proxy). Exit 1: the HTTP client could not be built, an output file
//! could not be written or a stale `--regions-out` removed, or standard
//! output could not be written (a reader that went away).
//! `--regions-out` holds a file only when this run proposes a patch, except
//! with `--skip-lists`, where a successful run keeps an earlier patch.
//! An output that leads to a directory or a non-regular file (`/dev/null`)
//! is refused with exit 2.
//! The proxy is `--proxy`, else `HTTPS_PROXY` / `ALL_PROXY`; `NO_PROXY` is
//! not honoured. `--list` only prints the catalog: it sends nothing, so a
//! proxy is neither read nor checked.

use std::time::Duration;

use zephyr_unlock::{drift, rules, run, Probe, Verdict};

/// `println!`, except that a standard output that cannot be written (a pipe
/// whose reader went away) ends the run with exit 1 instead of a panic.
/// Files already written stay.
macro_rules! out {
    ($($arg:tt)*) => {
        write_line(format_args!($($arg)*))
    };
}

fn write_line(line: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    if let Err(e) = writeln!(std::io::stdout().lock(), "{line}") {
        eprintln!("stdout: {e}");
        std::process::exit(1);
    }
}

const USAGE: &str = "usage: zephyr-unlock [--proxy URL] [--only id,id] [--json] [--list]\n       zephyr-unlock drift [--proxy URL] [--only id,id] [--json] [--skip-lists] [--skip-rules] [--report-json FILE] [--report-md FILE] [--regions-out FILE]";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

#[derive(Default)]
struct Args {
    drift: bool,
    proxy: Option<String>,
    only: Vec<String>,
    json: bool,
    list: bool,
    skip_lists: bool,
    skip_rules: bool,
    report_json: Option<String>,
    report_md: Option<String>,
    regions_out: Option<String>,
}

/// The value after a flag; another flag in its place is a missing value.
fn val(args: &mut impl Iterator<Item = String>) -> String {
    match args.next() {
        Some(v) if !v.starts_with("--") => v,
        _ => usage(),
    }
}

/// Every `--only` id must name something the command runs.
fn check_only(only: &[String], known: &[&str], what: &str) {
    let unknown: Vec<&str> = only
        .iter()
        .map(String::as_str)
        .filter(|id| !known.contains(id))
        .collect();
    if !unknown.is_empty() {
        eprintln!(
            "unknown {what} for --only: {} (known: {})",
            unknown.join(", "),
            known.join(", ")
        );
        std::process::exit(2);
    }
}

fn parse() -> Args {
    let mut a = Args::default();
    // `args()` panics on an argument that is not UTF-8 (a file name on
    // Unix can be any bytes): that is a usage error, exit 2.
    let mut args = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string().unwrap_or_else(|bad| {
                eprintln!("argument is not valid UTF-8: {}", bad.to_string_lossy());
                std::process::exit(2)
            })
        })
        .peekable();
    if args.peek().map(String::as_str) == Some("drift") {
        a.drift = true;
        args.next();
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--proxy" => a.proxy = Some(val(&mut args)),
            "--only" => {
                // Repeated flags add up: every id named is checked.
                let ids: Vec<String> = val(&mut args)
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if ids.is_empty() {
                    usage();
                }
                a.only.extend(ids);
            }
            "--json" => a.json = true,
            "--list" if !a.drift => a.list = true,
            "--skip-lists" if a.drift => a.skip_lists = true,
            "--skip-rules" if a.drift => a.skip_rules = true,
            "--report-json" if a.drift => a.report_json = Some(val(&mut args)),
            "--report-md" if a.drift => a.report_md = Some(val(&mut args)),
            "--regions-out" if a.drift => a.regions_out = Some(val(&mut args)),
            _ => usage(),
        }
    }
    if a.skip_lists && a.skip_rules {
        // Nothing would run, and the report would read as if every check
        // had been tried and come back inconclusive.
        eprintln!("--skip-lists and --skip-rules together leave nothing to check");
        std::process::exit(2);
    }
    a
}

/// The HTTPS proxy the environment names (`HTTPS_PROXY`, then `ALL_PROXY`,
/// either case), if any. A variable that is set but not valid UTF-8 is an
/// error, never read as unset: the run would otherwise go direct.
fn env_proxy() -> Result<Option<String>, String> {
    for k in ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        match std::env::var(k) {
            Ok(v) if !v.trim().is_empty() => return Ok(Some(v)),
            Ok(_) | Err(std::env::VarError::NotPresent) => {}
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(format!("{k} is not valid UTF-8"));
            }
        }
    }
    Ok(None)
}

/// Write `text` to `path` whole or not at all; exits on failure.
fn write(path: &str, text: &str) {
    if let Err(e) = replace_file(path, text) {
        eprintln!("write {path}: {e}");
        std::process::exit(1);
    }
}

/// Write the temporary file, give it the replaced file's permissions and
/// rename it over the target.
fn fill_and_rename(
    mut file: std::fs::File,
    text: &str,
    tmp: &std::path::Path,
    target: &std::path::Path,
) -> std::io::Result<()> {
    use std::io::Write as _;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    // On Unix a new file stays owner-only (a report can hold the exit
    // address); on Windows it takes the directory's access rules.
    match std::fs::metadata(target) {
        Ok(old) => std::fs::set_permissions(tmp, old.permissions())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => owner_only(tmp)?,
        Err(e) => return Err(e),
    }
    std::fs::rename(tmp, target)
}

/// Give a new Unix report mode 0600 whatever the umask did to its creation
/// mode (a umask of 0777 would leave it unreadable to its owner).
#[cfg(unix)]
fn owner_only(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// On Windows a new report takes the directory's access rules.
#[cfg(not(unix))]
fn owner_only(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// Write `text` to `path` whole or not at all: into a temporary file created
/// new beside the target (never an entry already there, so a planted link
/// cannot redirect the write), then renamed over it. A failed write leaves
/// no partial file at the path, and the target is replaced as a new file,
/// never rewritten in place, so another name for the same file (a hard
/// link) keeps its content. A symbolic link at the path is followed and its
/// target replaced. The temporary file is owner-only while it is written;
/// it then takes the replaced file's permissions (a new one stays
/// owner-only). Its short name does not grow with the target's.
fn replace_file(path: &str, text: &str) -> std::io::Result<()> {
    let target = resolved(path);
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let mut created = None;
    for n in 0..100u32 {
        let tmp = dir.join(format!(".zu{}-{n}.tmp", std::process::id()));
        if tmp == target {
            // Creating the output itself would show it before it is whole.
            continue;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&tmp) {
            Ok(f) => {
                created = Some((tmp, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let Some((tmp, file)) = created else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free temporary name beside the target",
        ));
    };
    let done = fill_and_rename(file, text, &tmp, &target);
    if done.is_err() {
        // Only the file this call created is cleaned up.
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

fn main() {
    let a = parse();
    if a.list {
        // `--only` with `--list` is still checked: an unknown id is a bad
        // argument whatever else was asked.
        let catalog = zephyr_unlock::catalog();
        let ids: Vec<&str> = catalog.iter().map(|s| s.id).collect();
        check_only(&a.only, &ids, "check");
        for s in zephyr_unlock::catalog() {
            out!("{:16} {}", s.id, s.name);
        }
        return;
    }
    if let Some(p) = [&a.report_json, &a.report_md, &a.regions_out]
        .into_iter()
        .flatten()
        .find(|p| !usable_output(p))
    {
        // A path that needs a directory (`out/`, `.`) is never resolved to
        // a file of a similar name, to write or to remove; one that names an
        // existing directory (`.github`) or another non-regular file
        // (`/dev/null`, a pipe) is refused before any request.
        eprintln!("{p} does not name a file");
        std::process::exit(2);
    }
    if let Some(p) = overlapping_output(&a) {
        // One file named twice would be written over (or removed as a stale
        // patch) by the other output.
        eprintln!("{p} is named by more than one of --report-json, --report-md, --regions-out");
        std::process::exit(2);
    }
    if let Some(p) = a.regions_out.as_deref().filter(|p| is_bundled_regions(p)) {
        // A run with no patch removes the file at --regions-out: the bundled
        // list it reads from is never that file.
        eprintln!("{p} is the bundled region list; write the patch to another file");
        std::process::exit(2);
    }
    if a.drift {
        let ids: Vec<&str> = rules::RULES.iter().map(|r| r.id).collect();
        check_only(&a.only, &ids, "rule");
    } else {
        let catalog = zephyr_unlock::catalog();
        let ids: Vec<&str> = catalog.iter().map(|s| s.id).collect();
        check_only(&a.only, &ids, "check");
    }
    // The proxy: --proxy, or else the one the environment names for HTTPS
    // (every check is HTTPS, so HTTP_PROXY alone leaves the run direct).
    // It is applied to every request: NO_PROXY is not honoured, since a name
    // it exempts would be connected to directly through the system resolver,
    // which the public-address filter does not cover.
    let (raw_proxy, from) = match a.proxy.clone() {
        Some(p) => (Some(p), "--proxy"),
        None => match env_proxy() {
            Ok(p) => (p, "proxy in the environment"),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
        },
    };
    // Parsed once: the scheme checked is the one the client gets, whatever
    // padding or case the value was written with.
    let route = match raw_proxy.as_deref().map(proxy_route).transpose() {
        Ok(route) => route,
        Err(e) => {
            eprintln!("bad {from}: {e}");
            std::process::exit(2);
        }
    };
    // One thread is enough: the checks are I/O and run as concurrent futures.
    // Files are written after the runtime has finished, never from it.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("runtime: {e}");
            std::process::exit(1);
        }
    };
    // Run directly, the client connects only to public addresses, whatever
    // a name resolves to. Through a proxy, every request goes to the proxy,
    // which resolves names on its side.
    let probe = match Probe::new(|| match &route {
        Some(p) => reqwest::Client::builder().no_proxy().proxy(p.clone()),
        None => reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(zephyr_unlock::PublicDns),
    }) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("client: {e}");
            std::process::exit(1);
        }
    };
    if a.drift {
        let opts = drift::Options {
            skip_lists: a.skip_lists,
            skip_rules: a.skip_rules,
            only: a.only,
        };
        let report = runtime.block_on(drift::run(&probe, &opts));
        let json = serde_json::to_string_pretty(&report).unwrap_or_default();
        let md = report.markdown();
        // Whether this run proposes a patch is known before anything is
        // written: with none, a patch left at the path by an earlier run is
        // removed first, so a report write that fails cannot leave it to
        // pass for this run's.
        // A run that skipped the lists has nothing to say about a patch:
        // one an earlier run left is kept as it is.
        let patch = a
            .regions_out
            .as_ref()
            .filter(|_| !a.skip_lists)
            .map(|p| (p, drift::regions_patch(&report.lists, &report.generated_at)));
        if let Some((p, None)) = &patch {
            // The file a new patch would be written to (a link at the path
            // is followed, as `write` does), so the link itself stays.
            match std::fs::remove_file(resolved(p)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    eprintln!("remove stale {p}: {e}");
                    std::process::exit(1);
                }
            }
        }
        if let Some(p) = &a.report_json {
            write(p, &json);
        }
        if let Some(p) = &a.report_md {
            write(p, &md);
        }
        if let Some((p, Some(patched))) = &patch {
            write(p, patched);
        }
        out!("{}", if a.json { json } else { md });
        return;
    }
    let results = runtime.block_on(run(&probe, &a.only, Duration::from_secs(45)));
    if a.json {
        out!(
            "{}",
            serde_json::to_string_pretty(&results).unwrap_or_default()
        );
        return;
    }
    for r in &results {
        let v = match r.verdict {
            Verdict::Available => "available",
            Verdict::Restricted => "restricted",
            Verdict::Partial => "partial",
            Verdict::Undetermined => "undetermined",
        };
        out!(
            "{:22} {:12} {:4} {:16} {}{}",
            r.name,
            v,
            r.region.as_deref().unwrap_or("-"),
            format!("{:?}", r.basis),
            one_line(r.reason.as_deref().unwrap_or("")),
            if r.rule_stale {
                format!(" [rule older than {} days]", rules::STALE_AFTER_DAYS)
            } else {
                String::new()
            }
        );
        if let Some(note) = r.note.filter(|n| !n.trim().is_empty()) {
            out!("{:22} note: {}", "", one_line(note));
        }
    }
}

/// `text` on one line for the plain-text listing: a reason can quote a
/// service's own message, whose line breaks or terminal controls would
/// otherwise add lines or change how the listing shows. JSON keeps it as is.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The proxy a `--proxy` value or proxy variable names; `host:port` alone
/// is an HTTP proxy. Only schemes the client sends every request through
/// are taken: another scheme would be dropped by the client, which would
/// then connect directly, to whatever this machine resolves. `socks5` and
/// `socks4` are refused too: they resolve service names on this machine,
/// outside the route, and that answer would pick the server the check
/// reaches; `socks5h` and `socks4a` have the proxy resolve them.
fn proxy_route(p: &str) -> Result<reqwest::Proxy, String> {
    let written = if p.contains("://") {
        p.to_owned()
    } else {
        format!("http://{}", p.trim())
    };
    let url = reqwest::Url::parse(&written).map_err(|e| e.to_string())?;
    match url.scheme() {
        "http" | "https" | "socks5h" | "socks4a" => {}
        "socks5" => {
            return Err(
                "this scheme resolves names locally; use socks5h:// so the proxy resolves them"
                    .into(),
            );
        }
        "socks4" => {
            return Err(
                "this scheme resolves names locally; use socks4a:// so the proxy resolves them"
                    .into(),
            );
        }
        other => return Err(format!("unsupported proxy scheme {other}://")),
    }
    reqwest::Proxy::all(url).map_err(|e| e.to_string())
}

/// Whether `p` can name a file: not empty, not ending in a path separator,
/// and with a final name that is not `.` or `..`. The last component is read
/// as written, before any normalisation: `report.json/.` names the directory
/// `report.json`, not that file.
fn names_a_file(p: &str) -> bool {
    let sep = |c: char| c == '/' || c == std::path::MAIN_SEPARATOR;
    let last = p.rsplit(sep).next().unwrap_or(p);
    !p.is_empty()
        && !p.ends_with(sep)
        && last != "."
        && last != ".."
        && std::path::Path::new(p)
            .file_name()
            .is_some_and(|n| n != "." && n != "..")
}

/// Whether `p` may be written (or removed) as an output: it names a file,
/// and what it leads to, after following links, is a regular file or does
/// not exist yet. A device, pipe, socket or directory there is refused, so
/// it is never replaced by a report or removed as a stale patch. Only a
/// path that does not exist counts as new: one that cannot be looked up for
/// another reason (a link to `report.json/`, which names no regular file) is
/// refused too, and so is a dangling link whose chain names a directory
/// (`missing.json/` or `missing.json/.`), which no write could create.
fn usable_output(p: &str) -> bool {
    names_a_file(p)
        && match std::fs::metadata(p) {
            Ok(m) => m.is_file(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound && link_targets_name_files(p),
        }
}

/// Whether every hop of the link chain starting at `p` names a file as
/// written (see `names_a_file`); a chain longer than the system's own limit
/// does not.
fn link_targets_name_files(p: &str) -> bool {
    let mut hop = std::path::PathBuf::from(p);
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&hop) else {
            return true;
        };
        if !target.to_str().is_some_and(names_a_file) {
            return false;
        }
        hop = match hop.parent() {
            Some(dir) if target.is_relative() => dir.join(target),
            _ => target,
        };
    }
    false
}

/// An output path named by more than one drift output flag.
fn overlapping_output(a: &Args) -> Option<String> {
    let named: Vec<&String> = [&a.report_json, &a.report_md, &a.regions_out]
        .into_iter()
        .flatten()
        .collect();
    named.iter().enumerate().find_map(|(i, p)| {
        named
            .iter()
            .skip(i + 1)
            .any(|q| same_file(p, q))
            .then(|| (*p).clone())
    })
}

/// The path as the filesystem resolves it: the file itself when it exists,
/// else its existing parent directory joined with its name, so `sub/..`
/// and symbolic links name what they lead to. A symbolic link whose target
/// does not exist yet names that target, which the write would create.
fn resolved(p: &str) -> std::path::PathBuf {
    let mut hop = std::path::PathBuf::from(p);
    // Follow dangling links by hand (canonicalize fails on them); a bounded
    // number of hops, like the system's own limit on link chains.
    for _ in 0..40 {
        if std::fs::canonicalize(&hop).is_ok() {
            break;
        }
        let Ok(target) = std::fs::read_link(&hop) else {
            break;
        };
        hop = match hop.parent() {
            Some(dir) if target.is_relative() => dir.join(target),
            _ => target,
        };
    }
    let path = hop.as_path();
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    let parent = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => std::path::Path::new("."),
    };
    match (std::fs::canonicalize(parent), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
    }
}

/// Two output paths that write the same file: the same resolved path, the
/// same name up to case in the same directory (one file on a case-
/// insensitive file system, and too close to tell apart anywhere), or (for
/// files that exist) the same file under two names, such as a hard link.
/// The crate's own `data/regions.json`, which drift compares the pages with.
const BUNDLED_REGIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/data/regions.json");

fn is_bundled_regions(path: &str) -> bool {
    // The list of the checkout written to counts too, not only the one this
    // binary was built from: a binary from one checkout run in another
    // would otherwise take that checkout's list for a patch destination.
    same_file(path, BUNDLED_REGIONS) || {
        let tail: Vec<String> = resolved(path)
            .components()
            .rev()
            .take(4)
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        tail == ["regions.json", "data", "unlock", "crates"]
    }
}

fn same_file(a: &str, b: &str) -> bool {
    let (x, y) = (resolved(a), resolved(b));
    if x == y {
        return true;
    }
    let folded = |p: &std::path::Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    if x.parent() == y.parent() && folded(&x).is_some() && folded(&x) == folded(&y) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return x.dev() == y.dev() && x.ino() == y.ino();
        }
    }
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{
        is_bundled_regions, names_a_file, one_line, proxy_route, replace_file, same_file,
        usable_output,
    };

    #[test]
    fn the_bundled_region_list_is_not_a_patch_destination() {
        // Tests run from the crate directory.
        assert!(is_bundled_regions("data/regions.json"));
        assert!(is_bundled_regions("./data/../data/regions.json"));
        assert!(!is_bundled_regions("data/regions.patch.json"));
        // Another checkout's bundled list, as a binary built here would see it.
        let other = std::env::temp_dir().join(format!("zu-co-{}", std::process::id()));
        let data = other.join("crates/unlock/data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("regions.json"), "{}").unwrap();
        let target = data.join("regions.json");
        assert!(is_bundled_regions(target.to_str().unwrap()));
        assert!(!is_bundled_regions(
            data.join("regions.patch.json").to_str().unwrap()
        ));
        std::fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn plain_text_reasons_stay_on_one_line() {
        assert_eq!(
            one_line("denied\nchatgpt  available\x1b[2K"),
            "denied chatgpt  available [2K"
        );
        assert_eq!(one_line("無法使用"), "無法使用");
    }

    #[test]
    fn proxies_must_route_every_request_and_resolve_remotely() {
        for p in [
            "socks5://127.0.0.1:7890",
            "SOCKS5://127.0.0.1:7890",
            " socks5://127.0.0.1:7890",
            "socks4://127.0.0.1:1080",
            "ftp://127.0.0.1:21",
            "file:///tmp/proxy",
            "",
        ] {
            assert!(proxy_route(p).is_err(), "{p:?}");
        }
        assert!(proxy_route("socks5://127.0.0.1:7890")
            .unwrap_err()
            .contains("socks5h://"));
        for p in [
            "socks5h://127.0.0.1:7890",
            "socks4a://127.0.0.1:1080",
            "http://127.0.0.1:7890",
            "HTTPS://proxy.example:443",
            "127.0.0.1:7890",
            " 127.0.0.1:7890",
        ] {
            assert!(proxy_route(p).is_ok(), "{p:?}");
        }
    }

    #[test]
    fn output_paths_must_name_files() {
        for p in [
            "report.json",
            "out/report.json",
            "./r.md",
            "sub/../report.json",
        ] {
            assert!(names_a_file(p), "{p}");
        }
        for p in [
            "",
            "patch.json/",
            "out/",
            ".",
            "..",
            "out/..",
            "out/.",
            "report.json/.",
        ] {
            assert!(!names_a_file(p), "{p}");
        }
    }

    #[test]
    fn outputs_must_be_regular_files_or_new() {
        let dir = std::env::temp_dir().join(format!("zu-usable-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("r.json");
        std::fs::write(&file, "{}").unwrap();
        assert!(usable_output(file.to_str().unwrap()));
        assert!(usable_output(dir.join("new.json").to_str().unwrap()));
        assert!(!usable_output(dir.to_str().unwrap()));
        #[cfg(unix)]
        {
            assert!(!usable_output("/dev/null"));
            // A link to `r.json/` names no regular file; `r.json` stays.
            let slash = dir.join("slash");
            std::os::unix::fs::symlink(dir.join("r.json/"), &slash).unwrap();
            assert!(!usable_output(slash.to_str().unwrap()));
            // A dangling link to `missing.json/` or `missing.json/.` would
            // otherwise create `missing.json`, which the link never reaches.
            for (name, target) in [
                ("gone_slash", "missing.json/"),
                ("gone_dot", "missing.json/."),
            ] {
                let link = dir.join(name);
                std::os::unix::fs::symlink(dir.join(target), &link).unwrap();
                assert!(!usable_output(link.to_str().unwrap()), "{target}");
            }
            let gone = dir.join("gone");
            std::os::unix::fs::symlink(dir.join("missing.json"), &gone).unwrap();
            assert!(usable_output(gone.to_str().unwrap()));
            let plain = dir.join("plain");
            std::os::unix::fs::symlink(&file, &plain).unwrap();
            assert!(usable_output(plain.to_str().unwrap()));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn replacing_a_file_keeps_other_names_and_permissions() {
        let dir = std::env::temp_dir().join(format!("zephyr-unlock-write-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let report = dir.join("report.json");
        std::fs::write(&report, "old").unwrap();
        // A long name still gets a temporary file beside it.
        let long = dir.join("x".repeat(250));
        replace_file(&s(&long), "long").unwrap();
        assert_eq!(std::fs::read_to_string(&long).unwrap(), "long");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // A new file stays owner-only.
            let mode = std::fs::metadata(&long).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // A hard link keeps the old content; owner-only stays so.
            let other = dir.join("other.json");
            std::fs::hard_link(&report, &other).unwrap();
            std::fs::set_permissions(&report, std::fs::Permissions::from_mode(0o600)).unwrap();
            // An entry planted at a temporary name is never written through.
            let victim = dir.join("victim");
            std::fs::write(&victim, "keep").unwrap();
            std::os::unix::fs::symlink(
                &victim,
                dir.join(format!(".zu{}-0.tmp", std::process::id())),
            )
            .unwrap();
            replace_file(&s(&report), "new").unwrap();
            assert_eq!(std::fs::read_to_string(&report).unwrap(), "new");
            assert_eq!(std::fs::read_to_string(&other).unwrap(), "old");
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
            let mode = std::fs::metadata(&report).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_output_named_like_a_temporary_file_is_still_written_through_one() {
        let dir =
            std::env::temp_dir().join(format!("zephyr-unlock-tmpname-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join(format!(".zu{}-0.tmp", std::process::id()));
        replace_file(&out.to_string_lossy(), "whole").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "whole");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![out.file_name().unwrap().to_owned()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn output_paths_are_compared_as_files() {
        let dir = std::env::temp_dir().join(format!("zephyr-unlock-paths-{}", std::process::id()));
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let report = dir.join("report.json");
        let detour = sub.join("..").join("report.json");
        // Neither exists yet: `sub/..` still names the same file.
        assert!(same_file(&s(&report), &s(&detour)));
        assert!(!same_file(&s(&report), &s(&dir.join("report.md"))));
        // Names that differ only in case are one file on Windows and macOS.
        assert!(same_file(&s(&report), &s(&dir.join("Report.JSON"))));
        std::fs::write(&report, "{}").unwrap();
        assert!(same_file(&s(&report), &s(&detour)));
        #[cfg(unix)]
        {
            let link = dir.join("hard.json");
            std::fs::hard_link(&report, &link).unwrap();
            assert!(same_file(&s(&report), &s(&link)));
            // A dangling link names its (missing) target.
            let dangling = dir.join("b.md");
            std::os::unix::fs::symlink("a.json", &dangling).unwrap();
            assert!(same_file(&s(&dir.join("a.json")), &s(&dangling)));
            assert!(!same_file(&s(&report), &s(&dangling)));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
