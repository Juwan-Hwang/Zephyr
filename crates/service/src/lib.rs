//! Shared wire contract for the desktop and its privileged kernel host.
//! The protocol has no fields for caller-selected executables or log paths.
#![deny(unsafe_code)]

pub mod build;
#[cfg(windows)]
#[allow(unsafe_code)]
pub mod client;
pub mod client_error;
#[cfg(any(target_os = "macos", all(test, unix)))]
pub mod darwin;
pub mod layout;
pub mod protocol;
pub mod security;
pub mod session;
pub mod timeouts;
#[cfg(windows)]
#[allow(unsafe_code)]
pub mod win;
