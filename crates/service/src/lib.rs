//! Shared wire contract for the desktop and its privileged kernel host.
//! The protocol has no fields for caller-selected executables or log paths.
#![deny(unsafe_code)]

pub mod build;
pub mod layout;
pub mod protocol;
pub mod security;
pub mod session;
#[cfg(windows)]
#[allow(unsafe_code)]
pub mod win;
