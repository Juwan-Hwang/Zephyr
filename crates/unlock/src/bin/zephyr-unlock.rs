//! Command-line runner, for testing the checks outside the app and for the
//! scheduled drift check.
//!
//! ```text
//! zephyr-unlock [--proxy URL] [--only id,id] [--json] [--list]
//! zephyr-unlock drift [--proxy URL] [--only id,id] [--json] [--skip-lists] [--skip-rules]
//!                     [--report-json FILE] [--report-md FILE] [--regions-out FILE]
//! ```
//!
//! `drift` prints the Markdown report (or the JSON with `--json`) and exits 0
//! whether or not it found drift; read `drift` in the JSON to decide.

use std::time::Duration;

use zephyr_unlock::{drift, rules, run, Probe, Verdict};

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

fn val(args: &mut impl Iterator<Item = String>) -> String {
    args.next().unwrap_or_else(|| usage())
}

fn parse() -> Args {
    let mut a = Args::default();
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("drift") {
        a.drift = true;
        args.next();
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--proxy" => a.proxy = Some(val(&mut args)),
            "--only" => a.only = val(&mut args).split(',').map(str::to_owned).collect(),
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
    a
}

fn write(path: &str, text: &str) {
    if let Err(e) = std::fs::write(path, text) {
        eprintln!("write {path}: {e}");
        std::process::exit(1);
    }
}

// One thread is enough: the checks are I/O and run as concurrent futures.
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a = parse();
    if a.list {
        for s in zephyr_unlock::catalog() {
            println!("{:16} {}", s.id, s.name);
        }
        return;
    }
    let route = match a.proxy.as_deref().map(reqwest::Proxy::all).transpose() {
        Ok(route) => route,
        Err(e) => {
            eprintln!("bad --proxy: {e}");
            std::process::exit(2);
        }
    };
    let probe = match Probe::new(|| match &route {
        Some(p) => reqwest::Client::builder().proxy(p.clone()),
        None => reqwest::Client::builder(),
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
        let report = drift::run(&probe, &opts).await;
        let json = serde_json::to_string_pretty(&report).unwrap_or_default();
        let md = report.markdown();
        if let Some(p) = &a.report_json {
            write(p, &json);
        }
        if let Some(p) = &a.report_md {
            write(p, &md);
        }
        if let Some(p) = &a.regions_out {
            if let Some(patched) = drift::regions_patch(&report.lists, &report.generated_at) {
                write(p, &patched);
            }
        }
        println!("{}", if a.json { json } else { md });
        return;
    }
    let results = run(&probe, &a.only, Duration::from_secs(45)).await;
    if a.json {
        println!(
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
        println!(
            "{:22} {:12} {:4} {:16} {}{}",
            r.name,
            v,
            r.region.as_deref().unwrap_or("-"),
            format!("{:?}", r.basis),
            r.reason.as_deref().unwrap_or(""),
            if r.rule_stale {
                format!(" [rule older than {} days]", rules::STALE_AFTER_DAYS)
            } else {
                String::new()
            }
        );
    }
}
