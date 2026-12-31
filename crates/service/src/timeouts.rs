//! How long the app waits on the service.
//!
//! Every call the app makes on the pipe is bounded, so a service that hangs
//! (stuck in a copy, deadlocked, or a process squatting a stalled pipe) can
//! never hold up a core start, the UI, or the app's exit. When a bound
//! passes, the connection is spent. A timeout never authorizes a second
//! launch. Pure, so the arithmetic is tested on every platform.

use crate::protocol::Request;
use std::time::{Duration, Instant};

/// Waiting for a free pipe instance, in all, when the service is busy.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// One request and its answer: `Hello` and `Status`, which the service
/// answers at once.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// `StopCore`: the service waits up to 5 s for the core to exit after it
/// ends it, so the answer may take that long; a little more for the pipe.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(8);

/// Preparation hashes and stages the core as the caller. Neither preparation
/// nor launch can implicitly stop a previous generation.
pub const START_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the answer to `request` may take, from sending it.
#[must_use]
pub const fn request_timeout(request: &Request) -> Duration {
    match request {
        Request::PrepareCore(_) | Request::ReprepareRollback { .. } | Request::StartCore(_) => {
            START_TIMEOUT
        }
        Request::StopCore { .. } => STOP_TIMEOUT,
        Request::Hello { .. }
        | Request::Guard { .. }
        | Request::ConfirmCore { .. }
        | Request::Status { .. } => REQUEST_TIMEOUT,
    }
}

/// A point in time an operation must finish by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline {
    end: Instant,
}

impl Deadline {
    /// `timeout` from `now`.
    #[must_use]
    pub fn at(now: Instant, timeout: Duration) -> Self {
        Self {
            end: now.checked_add(timeout).unwrap_or(now),
        }
    }

    /// `timeout` from now.
    #[must_use]
    pub fn after(timeout: Duration) -> Self {
        Self::at(Instant::now(), timeout)
    }

    /// Milliseconds left at `now` for a Win32 wait, rounded up so a wait
    /// never ends before the deadline; `None` once it has passed. Never the
    /// Win32 `INFINITE` (`u32::MAX`).
    #[must_use]
    pub fn wait_ms_at(&self, now: Instant) -> Option<u32> {
        let left = self.end.checked_duration_since(now)?;
        if left.is_zero() {
            return None;
        }
        let nanos = left.as_nanos();
        let ms = nanos.div_ceil(1_000_000);
        Some(u32::try_from(ms).unwrap_or(u32::MAX - 1).min(u32::MAX - 1))
    }

    /// Milliseconds left now (see [`Deadline::wait_ms_at`]).
    #[must_use]
    pub fn wait_ms(&self) -> Option<u32> {
        self.wait_ms_at(Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        request_timeout, Deadline, CONNECT_TIMEOUT, REQUEST_TIMEOUT, START_TIMEOUT, STOP_TIMEOUT,
    };
    use crate::protocol::{Request, StartCore};
    use std::time::{Duration, Instant};

    #[test]
    fn each_request_has_its_own_bound() {
        assert_eq!(
            request_timeout(&Request::Hello { protocol: 1 }),
            REQUEST_TIMEOUT
        );
        assert_eq!(request_timeout(&Request::Status {}), REQUEST_TIMEOUT);
        assert_eq!(
            request_timeout(&Request::StopCore {
                instance: std::num::NonZeroU64::MIN
            }),
            STOP_TIMEOUT
        );
        let start = StartCore {
            kernel: zephyr_kernel::KernelKind::Mihomo,
            instance: std::num::NonZeroU64::MIN,
            build: [0; 32],
            delivery: [0; 32],
            startup: crate::protocol::Startup::Delivered,
        };
        assert_eq!(
            request_timeout(&Request::PrepareCore(start.clone())),
            START_TIMEOUT
        );
        assert_eq!(
            request_timeout(&Request::ReprepareRollback {
                start: start.clone(),
                ticket: std::num::NonZeroU64::MIN,
            }),
            START_TIMEOUT
        );
        assert_eq!(
            request_timeout(&Request::ConfirmCore {
                start: start.clone(),
                fallback: None
            }),
            REQUEST_TIMEOUT
        );
        assert_eq!(request_timeout(&Request::StartCore(start)), START_TIMEOUT);
        // The bounds the app was asked for: ~2 s to connect, ~5 s an answer,
        // longer only where the service itself waits.
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(2));
        assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(5));
        assert!(STOP_TIMEOUT > Duration::from_secs(5));
        assert!(START_TIMEOUT > STOP_TIMEOUT && START_TIMEOUT <= Duration::from_secs(30));
    }

    #[test]
    fn the_wait_rounds_up_and_ends_at_the_deadline() {
        let now = Instant::now();
        let deadline = Deadline::at(now, Duration::from_millis(1500));
        assert_eq!(deadline.wait_ms_at(now), Some(1500));
        assert_eq!(
            deadline.wait_ms_at(now + Duration::from_micros(500_100)),
            Some(1000)
        );
        assert_eq!(
            deadline.wait_ms_at(now + Duration::from_micros(1_499_999)),
            Some(1)
        );
        assert_eq!(deadline.wait_ms_at(now + Duration::from_millis(1500)), None);
        assert_eq!(deadline.wait_ms_at(now + Duration::from_secs(9)), None);
    }

    #[test]
    fn a_huge_timeout_never_becomes_an_infinite_wait() {
        let now = Instant::now();
        let deadline = Deadline::at(now, Duration::from_secs(60 * 24 * 3600));
        assert_eq!(deadline.wait_ms_at(now), Some(u32::MAX - 1));
        assert_eq!(Deadline::at(now, Duration::ZERO).wait_ms_at(now), None);
    }
}
