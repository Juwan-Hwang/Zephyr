//! Zephyr TUN service: shared pieces of the Windows service that runs the
//! core with administrator rights, and of the app that talks to it.
//!
//! On Windows, TUN needs an elevated core. Instead of relaunching the whole
//! app through UAC each time, the user installs a small service once (one UAC
//! prompt); from then on the app asks the service over a named pipe to start
//! and stop the core.
//!
//! # Trust model
//!
//! The service runs as `LocalSystem`, but it never runs anything the caller
//! chooses as `SYSTEM`:
//!
//! * The pipe only admits the accounts that installed the service (each one
//!   passed a UAC prompt as an administrator), and remote clients are refused.
//! * The core is started with the caller's own *elevated* token (the linked
//!   token of a UAC split-token administrator). That is exactly what the
//!   "restart Zephyr as administrator" fallback gives it, minus the prompt:
//!   for an administrator, UAC is a convenience boundary rather than a
//!   security one. A caller without a linked administrator token (a standard
//!   user) cannot start anything.
//! * The only executable ever started is `zephyr-mihomo.exe`, copied by the
//!   service from the caller's own core directory
//!   (`%APPDATA%\com.zephyr.desktop\core`, resolved by the service from the
//!   caller's token, never taken from the request) into the service's
//!   administrator-only directory, and run from there. The request carries no
//!   executable path. The upstream core is not code-signed, so its identity
//!   is not checked by signature. Instead the app hashes the core it means
//!   to run and sends that SHA-256 with the start; the service reads the
//!   file once, refuses it when its hash differs (a core swapped in between
//!   the app's check and the service's read), and copies and runs exactly
//!   the bytes it checked. It answers with that hash, which the app compares
//!   again and ends the core on a difference (a service that predates the
//!   check ignores the field). The hash is logged with every copy.
//! * Files the caller names (the log file) and the core it copies are opened
//!   while impersonating the caller's unelevated token, so the service can
//!   never be used to read or write a file the caller could not.
//! * The service's own files live in `%ProgramData%\Zephyr\service`, owned by
//!   Administrators with a protected ACL (users may only read and execute),
//!   and its list of allowed accounts lives in its registry key, which only
//!   administrators can change.

pub mod client_error;
pub mod copy;
pub mod core_args;
pub mod layout;
pub mod protocol;
pub mod security;
pub mod start_tickets;
pub mod timeouts;
pub mod validate;

#[cfg(target_os = "windows")]
pub mod client;
#[cfg(target_os = "windows")]
pub mod win;
