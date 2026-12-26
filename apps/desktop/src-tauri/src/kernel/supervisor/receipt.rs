//! Only the privileged launcher writes this record, into the system run
//! directory. It stores neither the profile path nor controller credentials.
use super::OwnedPid;

/// The receipt observed now can only confirm the launch already pinned
/// to the running generation. Absence on both sides never authorizes I/O.
pub(crate) fn confirms(expected: Option<OwnedPid>, observed: Option<OwnedPid>) -> bool {
    expected.is_some() && expected == observed
}

/// A predecessor may still own the old configuration. Missing evidence of
/// that process must never authorize a kill or adoption of its successor.
pub(crate) fn replacement(
    previously_privileged: bool,
    previous: Option<OwnedPid>,
    observed: Option<OwnedPid>,
) -> bool {
    observed.is_some() && (!previously_privileged || previous.is_some()) && observed != previous
}

pub(crate) fn receipt_path(uid: u32) -> String {
    format!("/private/var/run/zephyr-{uid}.kernel")
}

// The system run directory prevents an unprivileged caller from redirecting
// the launcher's output file. Each user has an independent filtered log.
pub(crate) fn log_path(uid: u32) -> String {
    format!("/private/var/run/zephyr-{uid}.log")
}

pub(crate) fn parse(text: &str) -> Option<OwnedPid> {
    let mut fields = text.split_ascii_whitespace();
    let id = OwnedPid {
        pid: fields.next()?.parse().ok()?,
        started_at: fields.next()?.parse().ok()?,
    };
    (id.pid > 1 && i32::try_from(id.pid).is_ok() && id.started_at != 0 && fields.next().is_none())
        .then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_unavailable_or_replaced_receipt_never_authorizes_the_first_query() {
        let first = parse("20 811");
        let replacement = parse("20 812");
        assert!(confirms(first, first));
        for evidence in [None, replacement, parse("21 811")] {
            assert!(!confirms(first, evidence));
            assert!(!confirms(None, evidence));
        }
    }

    #[test]
    fn failed_start_cleanup_never_targets_the_predecessor_or_unknown_launch() {
        let prior = parse("40 123");
        let next = parse("40 124");
        assert!(!replacement(true, prior, prior));
        assert!(!replacement(true, None, next));
        assert!(!replacement(true, prior, None));
        assert!(!replacement(false, None, None));
        assert!(replacement(true, prior, next));
        assert!(replacement(false, None, next));
        assert!(!confirms(next, parse("40 125")));
    }

    #[test]
    fn malformed_receipts_never_authorize_a_signal() {
        for text in [
            "",
            "0 99",
            "-1 2",
            "1 2",
            "42 0",
            "4294967295 2",
            "4 4 4",
            "3 1;true",
        ] {
            assert!(parse(text).is_none());
        }
        assert_eq!(
            parse("42 2345\n"),
            Some(OwnedPid {
                pid: 42,
                started_at: 2345
            })
        );
    }
}
