//! Why a kernel exited, read from the tail of its log.

use serde::Serialize;

/// The class of a kernel exit. Adapters classify; the supervisor decides what
/// to do (for example delete the cache and retry once on [`Self::CacheLocked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ExitClass {
    /// The kernel's cache database was locked or corrupt.
    CacheLocked,
    /// Nothing the adapter recognizes.
    Unknown,
}
