//! The desktop side of the kernel layer: the I/O that `zephyr-kernel`
//! describes as data (control requests, reloads, launches) is executed here.
//!
//! Everything kernel-specific that can be expressed without I/O lives in the
//! `zephyr-kernel` crate; this module only runs it.

pub(crate) mod commands;
pub mod control;
pub(crate) mod guard;
pub(crate) mod install;
pub(crate) mod launch;
pub(crate) mod preflight;
pub mod prepared;
pub mod providers;
pub(crate) mod reload;
pub(crate) mod start_intent;
pub mod state;
pub mod supervisor;
pub(crate) mod version_cache;
