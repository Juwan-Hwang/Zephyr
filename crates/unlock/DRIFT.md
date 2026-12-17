# Unlock rule drift

The unlock checks read each service's own answer: an error code, a redirect to
its "not available in your region" page, a field it fills from the caller's
address, or the country its edge reports checked against the service's
published list. Services change those answers without notice. This document
describes how the crate records what each check relies on, and how the
`drift` command and the scheduled workflow notice when that has changed.

## Rule metadata

Every check has a rule in `src/rules.rs` (`RULES`):

| Field | Meaning |
| --- | --- |
| `signal` | The service's own signal the check reads, in one sentence. |
| `verification` | How much of it was seen from real exits: `verified` (allowed and refused answers both captured), `partial` (the allowed answer, or one branch, captured; the refusal not yet), `list_only` (no region answer exists without signing in, so the verdict is the published list against the edge country), `unverified` (no reliable answer captured yet). |
| `verified_at` | `YYYY-MM-DD` the rule was last confirmed against real answers. |
| `lists` | The lists in `data/regions.json` the verdict relies on. |
| `refusal` | Fragments of the service's refusal wording, kept for reference and review. |
| `fingerprints` | Requests whose answers have a known shape (status, body text or pattern, header, final URL). `drift` replays them. |

Each `CheckResult` carries `verification`, `verified_at` and `rule_stale`.
`rule_stale` is true when `verified_at` is older than
`rules::STALE_AFTER_DAYS` (90 days); the app then shows "Rule may be outdated"
next to the service and in its details. A stale rule does not change the
verdict.

Notes attached to a result have a stable `note_key` (translated by the app as
`unlockNote_<key>`) and English text in `note` for the CLI and as a fallback.
The frontend contract test fails if a key has no translation.

## The `drift` command

```
cargo run -p zephyr-unlock -- drift \
  [--proxy URL] [--only id,id] [--skip-lists] [--skip-rules] [--json] \
  [--report-json FILE] [--report-md FILE] [--regions-out FILE]
```

Run directly (no `--proxy`, and neither `HTTPS_PROXY` nor `ALL_PROXY` set in
either case; `HTTP_PROXY` alone is not read, and `NO_PROXY` is not honoured
when a proxy is set), it connects
only to public addresses, whatever a name resolves to, with one exception:
a DNS answer in `198.18.0.0/15` is accepted, because a Clash or mihomo
fake-IP DNS answers every name from that range and routes it itself. It
does not check that such a router owns the address. A redirect is followed
only to a public host (a redirect to a literal address in that range is
refused).

It does not change the repository. On the service side, the Disney+
fingerprint registers an anonymous device session (the same request the
Disney+ check sends), and sends it again when the first answer does not
match. Otherwise it only reads. It does two things:

1. **Lists.** Each official supported-region page recorded in
   `data/regions.json` is fetched again, its country names are turned back
   into ISO codes and compared with the bundled list. Pages that carry
   wording instead of a list (Microsoft Copilot, GitHub Copilot) are checked
   for that wording.
2. **Rules.** Each rule's fingerprints are replayed. A shape that is gone
   means the rule may be out of date.

It prints the Markdown report (or JSON with `--json`). Finding drift never
changes the exit status: read `drift` in the JSON report to decide whether
anything needs attention. The exit status is non-zero only when the run itself
fails: 2 for bad arguments (an unknown `--only` id, a flag missing its value,
an invalid `--proxy` URL or environment proxy: only `http://`, `https://`,
`socks5h://` and `socks4a://` are taken (`socks5://` and `socks4://` resolve
names locally, and another scheme would let requests go out directly), one file named by two output
flags, `--regions-out` naming the bundled `data/regions.json` itself, an output path that names a directory such as `out/` or an existing
directory, or leads to a device, pipe or socket such as `/dev/null`), 1 when the HTTP client cannot be built, an output file cannot be
written, a patch an earlier run left at `--regions-out` cannot be removed, or
the report cannot be written to standard output (a pipe whose reader went
away; the files already written are complete). `--only` takes rule ids (`zephyr-unlock --list` shows
the check ids; a rule has the id of its check). It filters the rules only:
every list is still read, and with `--regions-out` can still propose a patch.
To replay one rule alone, add `--skip-lists`
(`zephyr-unlock drift --skip-lists --only disney`), which also leaves an
earlier patch as it is.

`--regions-out` writes a proposed `data/regions.json` with the changed lists
applied, for review. It is never applied automatically. After a run that
exits 0, the file exists only when this run proposes a patch: a run with
nothing to propose removes a file an earlier run left at that path; a run
with `--skip-lists` leaves that file as it is. A run that
fails (exit 1 or 2) may leave an earlier patch in place: never apply a patch
left by a failed run. On Unix, new output files are readable by their owner
only (a report can hold the exit address) and a replaced file keeps its
permissions; on Windows, output files take the directory's access rules, so
write them to a directory only you can read. No patch is proposed for a list with an
entry that could not be read as a country (anywhere in the list, first and
last entries included, however long the entry). A patch only adds countries:
a country the page no longer seems to list is reported as removed for
someone to confirm on the page, and stays in the patch, since it may sit in
a block the parser cannot tell from navigation. A page cut at the 16 MiB size
cap is `inconclusive`: what follows the cut is unknown.

### Five list outcomes

| Status | Meaning | Counts as drift |
| --- | --- | --- |
| `unchanged` | Same codes as the bundled list. | no |
| `changed` | Countries were added or removed, or the wording of an exception handled in code changed (Gemini's "Mainland China (Workspace only)"; Anthropic's sentence that territories and dependencies of a listed country are also supported, which the bundled list relies on). The report names them. | yes |
| `review` | Same codes, but some entries could not be read as a country (a new spelling, a footnote). | yes |
| `parse_failed` | The page no longer yields a plausible list (layout change, moved page, script-rendered content). The parser, not the list, needs attention. | yes |
| `inconclusive` | The page could not be read: network error, WAF page, bot challenge, rate limit or server error; or the source redirected to a page outside its own URL and its recorded policy moves (for name lists and wording lists alike, even when the new page repeats the wording: someone confirms the new source first). | no |

A list is read from its own block on the page (a `<ul>`/`<ol>`, a table, a
run of Markdown bullets); blocks with no country in them, such as navigation
and footers, are left out, and so are elements marked `hidden`. The policy
list is the blocks that name at least three bundled countries (all of them,
for a shorter list); a list grouped by region in nested lists is one block. A
bundled country named only in another list on the page (an example, related
links) is reported as removed, with a note to confirm on the page whether the
policy still includes it. Entries marked suspended or paused read as not
listed; "no longer suspended" or "suspension lifted" read as listed.

Rules are `ok`, `stale` (a fingerprint the service used to answer with is
missing from a normal answer, twice in a row) or `inconclusive`. A rule older
than 90 days is reported as `overdue`. `stale` and `overdue` count as drift.
A fingerprint is `skipped`, not missing, when the service answers with the
other side's recorded shape (an allowed-side fingerprint getting Claude's
redirect to `app-unavailable-in-region`, Windsurf's `/restricted` or Prime
Video's `/servicerestricted`): the runner sits on that side. A rule with a
skipped allowed-side fingerprint is `inconclusive`, not `ok`, unless another
of its fingerprints is missing (then it is `stale`): its allowed shape was
not seen. The refusal shapes are read with the checks' own
parsers too (Claude's redirect on Claude's own site, Prime Video's
`/servicerestricted` route rather than the words anywhere in the URL,
Bilibili's top-level `code`, BBC's `result` from JSON or JSONP). Fingerprints read
answers with the checks' own parsers: a placeholder country (XX) is no
country, and a followed request that ended off the service's own site
(Netflix, YouTube, Prime Video, Windsurf) is no answer from it. A request error
that says nothing about the region (a Disney+ GraphQL error, an Abema device
error) and a body cut at the size cap are `inconclusive`.

### Access failures are undetermined, never drift

A failed request says nothing about the service's rules. Connection errors,
timeouts, WAF and bot-challenge pages, HTTP 408, 429 and 5xx are reported as
`inconclusive`, exactly as a check reports them as "undetermined" rather than
as a refusal, even when the page happens to carry a refusal phrase. A run where every list and fingerprint is inconclusive opens no
tracking report, unless a rule is overdue: overdue is date-based and counts as drift
regardless of access failures.

### What CI cannot check

GitHub-hosted runners exit from the United States. From there a service
shows only its allowed answer, so:

- **Only the US refusals are replayed.** Refused-side fingerprints were
  recorded from a US exit, for the services that refuse the US: BBC iPlayer,
  Bilibili HK/MO/TW and Taiwan, and Viu. `drift` replays them only when the
  exit trace reports `US`, in CI as locally; from any other exit they are
  `skipped`. A US exit whose request to the service is routed elsewhere gets
  the allowed answer (Bilibili `code` 0, a BBC media list): that is the other
  side's answer, so the shape is `skipped` there too. The `refusal` fragments of every other service (ChatGPT,
  Claude, Gemini, Copilot, Netflix, Disney+, ...) are kept for manual review
  and are never replayed.
- A rule whose allowed answer still holds may still have changed its refusal.
  Re-verify a rule from a refused region before updating `verified_at`.

Running `drift` through a proxy in another refused region does not check
those refusals: its refused-side fingerprints are skipped, and the
allowed-side ones that get the recorded refusal are skipped too. Check them
by hand instead: run the check itself through that proxy
(`zephyr-unlock --proxy socks5h://127.0.0.1:7890 --only claude,chatgpt --json`)
and compare its verdict, reason and evidence with the rule's `refusal`. Only
the JSON output carries the evidence, which includes the exit's address and
country; do not paste one from a personal
line anywhere public.

## Scheduled workflow

`.github/workflows/unlock-drift.yml` runs daily and on demand
(`workflow_dispatch`). It builds the CLI, runs `drift`, adds the Markdown
report to the job summary and uploads the report (JSON and Markdown) and any
proposed `regions.json` as an artifact (one per run attempt). When the report
has `drift: true` it opens a tracking report labelled `unlock-drift` in the
repository, or updates the open one, so repeated runs do not pile up reports.
The open report records what it reports (each list and rule, in a hidden
marker on its last line, the only place the marker is read from; a report
whose last line is not a well-formed marker (an empty set, or only
`list:<id>` and `rule:<id>` tokens), such as one with a note added below it,
is left untouched until the marker is restored, and while an open report of
the same title and label has lost its marker no second report is opened), carried
over from run to run until each one is read again conclusively; a run that
reads some of them clean rewrites the marker even when it finds no new
drift, and lists the items still carried over in a visible section, their
earlier finding kept in the report's edit history. It is closed only by a run that finds no drift,
reads at least one list and one rule conclusively,
and reads every recorded item clean (a list `unchanged`, a rule `ok`, not
overdue, with every fingerprint `ok`: a refused-side one skipped because the
run's exit could not replay it keeps a recorded rule open); then it gets that report
as its body, with an empty marker so a report reopened by hand is still the
workflow's own, and is closed in the same request. A run that leaves a recorded
item inconclusive leaves it open, and so does one no longer in the
catalogue (a list or rule renamed or removed): the report is rewritten to
mark it, even on an otherwise clean run, and a
maintainer drops it from the marker once the change is confirmed. Only runs of the default branch's current
tip (checked again just before each write) touch the tracking report (a re-run or an older revision may lack a rule
it tracks; such a run still uploads its report), and only the workflow's own
report (its title, the `unlock-drift` label and the hidden marker), re-read just before it is changed:
an edit since the run read it (a note above the marker included) leaves it
untouched, and a failed re-read fails the job without writing. This is a
best-effort check: GitHub offers no conditional write for a report body, so
an edit saved between the last re-read and the write itself can still be
replaced; it stays in the report's edit history. When the artifact upload
fails, the report (also the closing one) says so instead of naming an
artifact that does not exist. The
job only reads the repository contents (`contents: read`) and needs write
access for the tracking report.

## Updating a rule

1. Confirm the new answer from real exits (an allowed and, where possible, a
   refused region). Keep evidence free of personal addresses and tokens.
2. Update the check, its rule's fingerprints and `refusal`, and set
   `verification` and `verified_at`.
3. For list changes, review the proposed `regions.json` against the official
   page before committing it, and update `fetched_at`.
4. A changed `verification` or `verified_at` also changes the shared contract
   fixture when the rule has a row there: update that row in
   `tests/fixtures/contract/check-results.json` (read by the Rust and the
   frontend contract tests). Update the pinned metadata assertions in
   `src/lib.rs` tests if the rule is one of them.
5. Run `cargo test -p zephyr-unlock` and the frontend tests. Saved policy
   pages for the list and wording tests are under `tests/fixtures/drift/`;
   the fingerprint replay tests build their answers inline in `src/drift.rs`
   (its `judge` tests): update those for a changed response.
