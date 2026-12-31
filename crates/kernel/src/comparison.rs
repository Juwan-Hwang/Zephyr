//! One user-requested comparison. Only the report crosses IPC. In particular,
//! the target, node identity, raw version banners and build digests do not.
#[cfg(feature = "singbox")]
pub use crate::singbox::comparison::ProbePath;
use crate::{bridge::SourceId, BuildIdentity, KernelKind};
use serde::Serialize;
use url::Url;

pub(crate) const PROBE_TAG: &str = "zephyr-probe";
pub const MAX_REPLY: usize = 1024;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Delay {
    delay: u32,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Scope {
    pub revision: [u8; 32],
    pub source: SourceId,
    pub network: u64,
    pub target: Url,
    pub timeout_ms: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Cancelled,
    Changed,
    Tun,
    DifferentSemantics,
    Incomplete,
    Comparable,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub kind: KernelKind,
    pub version: String,
    pub attempts: usize,
    pub successes: usize,
    pub median_ms: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub current: Summary,
    pub candidate: Summary,
    pub elapsed_ms: u64,
    pub outcome: Outcome,
    pub faster: Option<KernelKind>,
}

#[derive(Default)]
struct Samples {
    attempts: usize,
    delays: Vec<u32>,
}

// A prerelease can contain private build identifiers. Only expose conventional
// channel names and a short optional sequence number, never the raw token.
fn report_version(v: &semver::Version) -> String {
    let base = format!("{}.{}.{}", v.major, v.minor, v.patch);
    let pre = v.pre.as_str();
    if pre.is_empty() {
        return base;
    }
    let (channel, sequence) = pre.split_once('.').unwrap_or((pre, ""));
    if matches!(channel, "alpha" | "beta" | "rc")
        && sequence.len() <= 4
        && sequence.bytes().all(|b| b.is_ascii_digit())
    {
        format!("{base}-{pre}")
    } else {
        format!("{base}-prerelease")
    }
}

impl Samples {
    fn summary(mut self, build: &BuildIdentity) -> Summary {
        self.delays.sort_unstable();
        let median_ms = match self.delays.as_slice() {
            [only] => Some(*only),
            [a, b] => Some(a.midpoint(*b)),
            [_, middle, _] => Some(*middle),
            _ => None,
        };
        Summary {
            kind: build.kind,
            version: report_version(&build.version.version),
            attempts: self.attempts,
            successes: self.delays.len(),
            median_ms,
        }
    }
}

pub struct Pair<'a> {
    scope: Scope,
    current: &'a BuildIdentity,
    candidate: &'a BuildIdentity,
    left: Samples,
    right: Samples,
    stopped: Option<Outcome>,
}

impl<'a> Pair<'a> {
    /// Both endpoints must support the Clash delay operation. Do not
    /// substitute a direct request or a different protocol for a missing side.
    #[must_use]
    pub fn new(
        scope: Scope,
        current: &'a BuildIdentity,
        candidate: &'a BuildIdentity,
    ) -> Option<Self> {
        let url = &scope.target;
        if scope.revision == [0; 32]
            || !(1..=30_000).contains(&scope.timeout_ms)
            || url.scheme() != "https"
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || current.platform != candidate.platform
            || current.kind == candidate.kind
            || [current, candidate]
                .iter()
                .any(|build| !build.valid() || build.kind == KernelKind::Xray)
        {
            return None;
        }
        Some(Self {
            scope,
            current,
            candidate,
            left: Samples::default(),
            right: Samples::default(),
            stopped: None,
        })
    }

    #[must_use]
    pub const fn next_build(&self) -> Option<&'a BuildIdentity> {
        if self.stopped.is_some() || self.right.attempts == 3 {
            None
        } else if self.left.attempts == self.right.attempts {
            Some(self.current)
        } else {
            Some(self.candidate)
        }
    }

    /// Only a validated, unfinished pair can address the isolated outbound.
    #[must_use]
    pub fn request(&self) -> Option<crate::ClashRequest> {
        self.next_build()?;
        Some(crate::ClashRequest::probe_delay(
            &self.scope.target,
            self.scope.timeout_ms,
        ))
    }

    /// Supply the bounded body only on authenticated HTTP 200, otherwise None.
    /// Deserialize directly so duplicate keys cannot overwrite an earlier delay.
    pub fn record_reply(&mut self, scope: &Scope, build: &BuildIdentity, body: Option<&[u8]>) {
        let ms = body
            .filter(|b| b.len() <= MAX_REPLY && b.first() == Some(&b'{'))
            .and_then(|b| serde_json::from_slice::<Delay>(b).ok())
            .map(|reply| reply.delay);
        self.record(scope, build, ms);
    }

    /// Record an attempted request, including failures. A late result from a
    /// different plan invalidates the comparison instead of filling a slot.
    fn record(&mut self, scope: &Scope, build: &BuildIdentity, delay_ms: Option<u32>) {
        if self.stopped.is_some() {
            return;
        }
        if self.scope != *scope || self.next_build() != Some(build) {
            self.stopped = Some(Outcome::Changed);
            return;
        }
        let side = if build == self.current {
            &mut self.left
        } else {
            &mut self.right
        };
        side.attempts += 1;
        if let Some(ms) = delay_ms.filter(|ms| (1..=scope.timeout_ms).contains(ms)) {
            side.delays.push(ms);
        }
    }

    pub const fn cancel(&mut self) {
        self.stopped = Some(Outcome::Cancelled);
    }

    #[must_use]
    pub fn finish(self, elapsed_ms: u64, tun: bool, same_semantics: bool) -> Report {
        let current = self.left.summary(self.current);
        let candidate = self.right.summary(self.candidate);
        let outcome = self.stopped.unwrap_or(if tun {
            Outcome::Tun
        } else if !same_semantics {
            Outcome::DifferentSemantics
        } else if current.successes != 3 || candidate.successes != 3 {
            Outcome::Incomplete
        } else {
            Outcome::Comparable
        });
        let faster = match (outcome, current.median_ms, candidate.median_ms) {
            (Outcome::Comparable, Some(a), Some(b)) if a != b => {
                Some(if a < b { current.kind } else { candidate.kind })
            }
            _ => None,
        };
        Report {
            current,
            candidate,
            elapsed_ms,
            outcome,
            faster,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KernelVersion, Platform};

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn build(kind: KernelKind) -> Result<BuildIdentity> {
        BuildIdentity::new(
            kind,
            KernelVersion::parse_token("v1.2.3+private")?,
            Platform::Linux,
            "a".repeat(64),
            "b".repeat(64),
        )
        .ok_or_else(|| "invalid fixture build".into())
    }

    fn scope() -> Result<Scope> {
        Ok(Scope {
            revision: [1; 32],
            source: SourceId::new("private").ok_or("source")?,
            network: 5,
            target: Url::parse("https://private.invalid/check")?,
            timeout_ms: 2000,
        })
    }

    #[test]
    fn report_distinguishes_release_channels_without_build_metadata() -> Result {
        let mut current = build(KernelKind::Mihomo)?;
        current.version = KernelVersion::parse_token("1.19.35")?;
        let mut candidate = build(KernelKind::SingBox)?;
        for (token, expected) in [
            ("v1.19.35-alpha.1+private", "1.19.35-alpha.1"),
            ("1.19.35-beta", "1.19.35-beta"),
            ("1.19.35-rc.12", "1.19.35-rc.12"),
            ("1.19.35-private.1", "1.19.35-prerelease"),
            ("1.19.35-alpha.1.private", "1.19.35-prerelease"),
            ("1.19.35-rc.12345", "1.19.35-prerelease"),
        ] {
            candidate.version = KernelVersion::parse_token(token)?;
            let pair = Pair::new(scope()?, &current, &candidate).ok_or("pair")?;
            let report = pair.finish(0, false, true);
            assert_eq!(report.current.version, "1.19.35");
            assert_eq!(report.candidate.version, expected);
            assert!(!serde_json::to_string(&report)?.contains("private"));
        }
        Ok(())
    }

    #[test]
    fn delay_wire_contract_keeps_the_target_in_one_query_value() -> Result {
        let a = build(KernelKind::Mihomo)?;
        let b = build(KernelKind::SingBox)?;
        let inputs = Scope {
            target: Url::parse("https://private.invalid/check?q=a%20b&timeout=1")?,
            ..scope()?
        };
        let mut pair = Pair::new(inputs.clone(), &a, &b).ok_or("pair")?;
        let request = pair.request().ok_or("request")?;
        assert_eq!(request.method, crate::HttpMethod::Get);
        assert!(request.body.is_none());
        assert_eq!(request.path_and_query(), "/proxies/zephyr-probe/delay?url=https%3A%2F%2Fprivate.invalid%2Fcheck%3Fq%3Da%2520b%26timeout%3D1&timeout=2000");
        for body in [
            br#"{"delay":22}"#.as_slice(),
            br#"{"delay":1,"delay":2}"#,
            br#"{"delay":"1"}"#,
            br#"{"delay":2,"message":"failed"}"#,
            b"[12]",
            &[b'x'; MAX_REPLY + 1],
        ] {
            let build = pair.next_build().ok_or("side")?;
            pair.record_reply(&inputs, build, Some(body));
        }
        assert!(pair.request().is_none());
        let report = pair.finish(100, false, true);
        assert_eq!(report.current.median_ms, Some(22));
        assert_eq!(
            (report.current.successes, report.candidate.successes),
            (1, 0)
        );
        assert_eq!(report.outcome, Outcome::Incomplete);
        Ok(())
    }

    #[test]
    fn alternate_three_times_and_release_only_safe_fields() -> Result {
        let a = build(KernelKind::Mihomo)?;
        let b = build(KernelKind::SingBox)?;
        let inputs = scope()?;
        for (tun, same, outcome) in [
            (false, true, Outcome::Comparable),
            (true, true, Outcome::Tun),
            (false, false, Outcome::DifferentSemantics),
        ] {
            let mut pair = Pair::new(inputs.clone(), &a, &b).ok_or("pair")?;
            for (side, ms) in [(&a, 120), (&b, 20), (&a, 12), (&b, 99), (&a, 60), (&b, 2)] {
                assert_eq!(pair.next_build(), Some(side));
                pair.record(&inputs, side, Some(ms));
            }
            assert!(pair.next_build().is_none());
            let report = pair.finish(600, tun, same);
            assert_eq!(report.outcome, outcome);
            assert_eq!(report.current.median_ms, Some(60));
            assert_eq!(report.candidate.median_ms, Some(20));
            assert_eq!(
                report.faster,
                (outcome == Outcome::Comparable).then_some(b.kind)
            );
            let public = serde_json::to_string(&report)?;
            assert!(!public.contains("private") && !public.contains(&a.archive_sha256));
        }
        Ok(())
    }

    #[test]
    fn failed_or_cancelled_samples_never_win() -> Result {
        let a = build(KernelKind::Mihomo)?;
        let b = build(KernelKind::SingBox)?;
        let inputs = scope()?;
        for failure in [None, Some(0), Some(2001)] {
            let mut pair = Pair::new(inputs.clone(), &a, &b).ok_or("pair")?;
            pair.record(&inputs, &a, failure);
            while let Some(side) = pair.next_build() {
                pair.record(&inputs, side, Some(if side == &a { 5 } else { 50 }));
            }
            let report = pair.finish(4000, false, true);
            assert_eq!((report.current.attempts, report.current.successes), (3, 2));
            assert_eq!(report.outcome, Outcome::Incomplete);
            assert_eq!(report.faster, None);
        }
        let mut pair = Pair::new(inputs.clone(), &a, &b).ok_or("pair")?;
        pair.cancel();
        pair.record(&inputs, &a, Some(1));
        assert!(pair.next_build().is_none());
        let report = pair.finish(10, false, true);
        assert_eq!(
            (report.outcome, report.current.attempts),
            (Outcome::Cancelled, 0)
        );
        Ok(())
    }

    #[test]
    fn changed_inputs_stop_sampling_and_unsupported_pairs_cannot_begin() -> Result {
        let a = build(KernelKind::Mihomo)?;
        let b = build(KernelKind::SingBox)?;
        assert!(Pair::new(scope()?, &a, &build(KernelKind::Xray)?).is_none());
        assert!(Pair::new(scope()?, &a, &a).is_none());
        for target in [
            "http://private.invalid",
            "https://user:password@private.invalid",
        ] {
            assert!(Pair::new(
                Scope {
                    target: Url::parse(target)?,
                    ..scope()?
                },
                &a,
                &b
            )
            .is_none());
        }
        for other in [
            Scope {
                network: 6,
                ..scope()?
            },
            Scope {
                timeout_ms: 500,
                ..scope()?
            },
            Scope {
                revision: [2; 32],
                ..scope()?
            },
            Scope {
                source: SourceId::proxy_slot(2).ok_or("slot")?,
                ..scope()?
            },
            Scope {
                target: Url::parse("https://other.invalid")?,
                ..scope()?
            },
        ] {
            let mut pair = Pair::new(scope()?, &a, &b).ok_or("pair")?;
            pair.record(&other, &a, Some(1));
            assert!(pair.next_build().is_none());
            assert_eq!(pair.finish(1, false, true).outcome, Outcome::Changed);
        }
        Ok(())
    }
}
