//! Shared wire contract for the desktop and its privileged kernel host.
//! The protocol has no fields for caller-selected executables or log paths.
#![forbid(unsafe_code)]

pub mod build;
pub mod protocol;
pub mod session;
