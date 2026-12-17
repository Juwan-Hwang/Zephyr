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

It does not change the repository or any service, and does two things:

1. **Lists.** Each official supported-region page recorded in
   `data/regions.json` is fetched again, its country names are turned back
   into ISO codes and compared with the bundled list. Pages that carry
   wording instead of a list (Microsoft Copilot, GitHub Copilot) are checked
   for that wording.
2. **Rules.** Each rule's fingerprints are replayed. A shape that is gone
   means the rule may be out of date.

It prints the Markdown report (or JSON with `--json`) and exits 0 whether or
not drift is found (non-zero only when an output file cannot be written);
read `drift` in the JSON report to decide whether anything needs attention.
`--regions-out` writes a proposed `data/regions.json` with the changed lists
applied, for review. It is never applied automatically.

### Five list outcomes

| Status | Meaning | Counts as drift |
| --- | --- | --- |
| `unchanged` | Same codes as the bundled list. | no |
| `changed` | Countries were added or removed. The report names them. | yes |
| `review` | Same codes, but some entries could not be read as a country (a new spelling, a footnote). | yes |
| `parse_failed` | The page no longer yields a plausible list (layout change, moved page, script-rendered content). The parser, not the list, needs attention. | yes |
| `inconclusive` | The page could not be read: network error, WAF page, bot challenge, rate limit or server error. | no |

Rules are `ok`, `stale` (a fingerprint the service used to answer with is
missing from a normal answer) or `inconclusive`. A rule older than 90 days is
reported as `overdue`. `stale` and `overdue` count as drift.

### Access failures are undetermined, never drift

A failed request says nothing about the service's rules. Connection errors,
timeouts, WAF and bot-challenge pages, HTTP 429 and 5xx are reported as
`inconclusive`, exactly as a check reports them as "undetermined" rather than
as a refusal. A run where every list and fingerprint is inconclusive opens no
issue, unless a rule is overdue: overdue is date-based and counts as drift
regardless of access failures.

### What CI cannot check

GitHub-hosted runners exit from the United States. From there a service
shows only its allowed answer, so:

- **Refusal wording cannot be verified in CI.** The `refusal` fragments and
  the refused-side fingerprints were recorded from real exits in refused
  regions and are kept for manual review. Refused-side fingerprints are
  replayed only from a US exit, and only for services that refuse the US
  (BBC iPlayer, Bilibili HK/MO/TW and Taiwan, Viu); elsewhere they are
  reported as `skipped`.
- A rule whose allowed answer still holds may still have changed its refusal.
  Re-verify a rule from a refused region before updating `verified_at`.

To check the refused side, run `drift` locally through a proxy in a refused
region (`--proxy socks5h://127.0.0.1:7890`). The report includes the exit's
address and country; do not paste a report from a personal line into a public
issue.

## Scheduled workflow

`.github/workflows/unlock-drift.yml` runs daily and on demand
(`workflow_dispatch`). It builds the CLI, runs `drift`, adds the Markdown
report to the job summary and uploads the report (JSON and Markdown) and any
proposed `regions.json` as an artifact. When the report has `drift: true` it
opens an issue labelled `unlock-drift`, or updates the open one, so repeated
runs do not pile up issues. When a later run finds no drift and read at least
one list and one rule conclusively, the open issue gets that clean report as
its body and is closed with a link to the run; a run that could read nothing
leaves it as it is. The job only reads the repository (`contents: read`) and
writes issues (`issues: write`).

## Updating a rule

1. Confirm the new answer from real exits (an allowed and, where possible, a
   refused region). Keep evidence free of personal addresses and tokens.
2. Update the check, its rule's fingerprints and `refusal`, and set
   `verification` and `verified_at`.
3. For list changes, review the proposed `regions.json` against the official
   page before committing it, and update `fetched_at`.
4. Run `cargo test -p zephyr-unlock` (fingerprint fixtures under
   `tests/fixtures/drift/`) and the frontend tests.
