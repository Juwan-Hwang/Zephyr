//! One pinned download per kernel family. Tickets belong to consumers, while a
//! generation belongs to a worker. A cancelled worker cannot publish for a retry.

use crate::ProbeEvidence;
use std::collections::{BTreeMap, BTreeSet};
use zephyr_kernel::KernelKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Worker {
    pub kind: KernelKind,
    generation: u128,
}

/// Stable, non-sensitive failure categories shared with the installer UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Busy,
    Corrupt,
    Store,
    Download,
    Integrity,
    Probe,
    Cancelled,
}

impl Failure {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Busy => "KERNEL_IN_USE",
            Self::Corrupt => "KERNEL_REINSTALL_REQUIRED",
            Self::Store => "KERNEL_STORE_UNAVAILABLE",
            Self::Download => "KERNEL_DOWNLOAD_FAILED",
            Self::Integrity => "KERNEL_INTEGRITY_FAILED",
            Self::Probe => "KERNEL_PROBE_FAILED",
            Self::Cancelled => "KERNEL_CANCELLED",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Inspecting,
    Downloading(u64),
    Verifying,
    Publishing,
    Installed(ProbeEvidence),
    Failed(Failure),
    Cancelled,
}

impl Progress {
    #[must_use]
    pub const fn pending(&self) -> bool {
        matches!(
            self,
            Self::Inspecting | Self::Downloading(_) | Self::Verifying | Self::Publishing
        )
    }
}

struct Transfer {
    worker: Worker,
    subscribers: BTreeSet<u128>,
    progress: Progress,
}

#[derive(Default)]
pub struct Transfers(BTreeMap<KernelKind, Transfer>);

impl Transfers {
    /// Supply a fresh server-generated operation ID. Only the first subscriber
    /// receives a worker. The others share its result.
    pub fn subscribe(&mut self, kind: KernelKind, ticket: u128) -> Option<Worker> {
        if let Some(job) = self.0.get_mut(&kind).filter(|job| job.progress.pending()) {
            job.subscribers.insert(ticket);
            return None;
        }
        let worker = Worker {
            kind,
            generation: ticket,
        };
        self.0.insert(
            kind,
            Transfer {
                worker,
                subscribers: BTreeSet::from([ticket]),
                progress: Progress::Inspecting,
            },
        );
        Some(worker)
    }

    /// The last cancellation interrupts the transport. Publication is a short
    /// commit point, after which cancellation can no longer discard the build.
    pub fn cancel(&mut self, kind: KernelKind, ticket: u128) -> bool {
        let Some(job) = self.0.get_mut(&kind) else {
            return false;
        };
        if !job.progress.pending()
            || job.progress == Progress::Publishing
            || !job.subscribers.remove(&ticket)
        {
            return false;
        }
        if job.subscribers.is_empty() {
            job.progress = Progress::Cancelled;
        }
        true
    }

    /// Drop stale completion evidence when the corresponding files are retired.
    pub fn forget(&mut self, kind: KernelKind) {
        if self.progress(kind).is_some_and(|state| !state.pending()) {
            self.0.remove(&kind);
        }
    }

    #[must_use]
    pub fn progress(&self, kind: KernelKind) -> Option<&Progress> {
        self.0.get(&kind).map(|job| &job.progress)
    }

    /// Check generation and subscribers again after each blocking stage.
    #[must_use]
    pub fn active(&self, worker: Worker) -> bool {
        self.0.get(&worker.kind).is_some_and(|job| {
            job.worker == worker && job.progress.pending() && !job.subscribers.is_empty()
        })
    }

    /// Call immediately before publishing a checked candidate. A false return
    /// invalidates the worker and its private temporary files.
    #[must_use]
    pub fn advance(&mut self, worker: Worker, next: Progress) -> bool {
        let Some(job) = self.0.get_mut(&worker.kind) else {
            return false;
        };
        if job.worker != worker || !job.progress.pending() {
            return false;
        }
        let valid = match (&job.progress, &next) {
            (_, Progress::Failed(_))
            | (Progress::Inspecting | Progress::Downloading(_), Progress::Downloading(_))
            | (Progress::Downloading(_), Progress::Verifying)
            | (Progress::Inspecting | Progress::Verifying, Progress::Publishing) => true,
            (Progress::Publishing, Progress::Installed(features)) => {
                features.features().identity.kind == worker.kind
            }
            _ => false,
        };
        if valid {
            if !next.pending() {
                job.subscribers.clear();
            }
            job.progress = next;
        }
        valid
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIND: KernelKind = KernelKind::SingBox;

    #[test]
    fn cancelled_inspection_cannot_write_labels_for_a_retry() -> Result<(), &'static str> {
        let mut tasks = Transfers::default();
        let first = tasks.subscribe(KIND, 1).ok_or("missing worker")?;
        assert!(tasks.cancel(KIND, 1));
        let retry = tasks.subscribe(KIND, 2).ok_or("retry")?;
        assert!(!tasks.active(first));
        assert!(tasks.active(retry));
        assert!(!tasks.advance(first, Progress::Publishing));
        assert!(tasks.advance(retry, Progress::Publishing));
        assert!(!tasks.cancel(KIND, 2));
        Ok(())
    }

    #[test]
    fn consumers_cancel_independently_and_old_workers_cannot_publish() -> Result<(), &'static str> {
        let mut tasks = Transfers::default();
        let first = tasks.subscribe(KIND, 1).ok_or("missing worker")?;
        assert!(tasks.subscribe(KIND, 2).is_none());
        assert!(tasks.advance(first, Progress::Downloading(64)));
        assert!(tasks.cancel(KIND, 1));
        assert!(!tasks.cancel(KIND, 1));
        assert!(tasks.active(first));
        assert_eq!(tasks.progress(KIND), Some(&Progress::Downloading(64)));
        assert!(tasks.advance(first, Progress::Verifying));
        assert!(tasks.cancel(KIND, 2));
        assert!(!tasks.advance(first, Progress::Publishing));
        let retry = tasks.subscribe(KIND, 3).ok_or("retry")?;
        assert!(!tasks.advance(first, Progress::Failed(Failure::Store)));
        assert!(!tasks.advance(first, Progress::Publishing));
        assert!(tasks.advance(retry, Progress::Downloading(1)));
        assert!(!tasks.advance(retry, Progress::Publishing));
        assert!(tasks.advance(retry, Progress::Verifying));
        assert!(tasks.advance(retry, Progress::Publishing));
        assert!(!tasks.cancel(KIND, 3));
        assert!(tasks.advance(retry, Progress::Failed(Failure::Store)));
        assert!(!tasks.advance(retry, Progress::Downloading(0)));
        Ok(())
    }
}
