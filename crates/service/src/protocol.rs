//! The pipe protocol between the app and the service.
//!
//! One JSON object per line in each direction. A connection opens with
//! [`Request::Hello`]; the service answers with its own protocol version and,
//! when the two differ, closes the connection, so an app never drives a
//! service that would misread it. The app then offers to reinstall the
//! service it ships (one UAC prompt); a matching service is used as it is,
//! whatever its build.
//!
//! A core started on a connection belongs to it: when the connection closes
//! (the app quit or crashed), the service stops that core.

use serde::{Deserialize, Serialize};
use std::io::BufRead;

/// Bumped whenever a request or response changes shape or meaning.
///
/// Not for an optional field both sides may leave out: a service that does
/// not know it ignores it (no message here denies unknown fields), and an app
/// copes with a service that ignored it. [`StartCore::expected_core_sha256`]
/// is such a field, so adding it kept protocol 1 and spared every user a
/// second UAC prompt to reinstall the service; the app checks the hash the
/// service answers with as well, which covers a service that ignored it.
pub const PROTOCOL_VERSION: u32 = 1;

/// The service's name in the service control manager.
pub const SERVICE_NAME: &str = "ZephyrService";

/// The name shown in the Services console.
pub const SERVICE_DISPLAY_NAME: &str = "Zephyr TUN Service";

/// The pipe the service listens on.
pub const PIPE_NAME: &str = r"\\.\pipe\zephyr-service";

/// The app identifier (`tauri.conf.json`), which names the app's data
/// directory under `%APPDATA%`.
pub const APP_IDENTIFIER: &str = "com.zephyr.desktop";

/// The only core executable the service starts.
pub const CORE_BINARY: &str = "zephyr-mihomo.exe";

/// Custom service control code that stops every core the service runs.
/// The accounts that installed the service may send it without elevation
/// (see `security::service_sddl`), so the
/// installer stops the core before it replaces files:
/// `sc control ZephyrService 128`. Codes 128-255 are the user-defined range.
pub const CONTROL_STOP_CORES: u32 = 128;

/// Longest line either side accepts.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

/// What the app asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// First request on every connection.
    Hello { protocol: u32 },
    /// Start the core (stopping the caller's running one first).
    StartCore(StartCore),
    /// Stop the caller's core, if it runs.
    StopCore,
    /// Whether the caller's core runs.
    Status,
}

/// How to start the core. The executable is not part of the request: the
/// service always runs its own copy of [`CORE_BINARY`] from `core_dir`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartCore {
    /// The app's core directory; the core's home directory and working
    /// directory. Must be the caller's `%APPDATA%\com.zephyr.desktop\core`.
    pub core_dir: String,
    /// Extra command-line arguments after `-d . -f run_config.yaml`.
    pub args: Vec<String>,
    /// File the core's output is appended to, when the app wants it.
    pub log_path: Option<String>,
    /// SHA-256 (hex) of the core the app means to run, computed by the app
    /// from its own core directory just before it asks. The service refuses
    /// the start ([`ErrorCode::CoreChanged`]) when the file it reads differs,
    /// before it stops the running core or copies anything: a core replaced
    /// between the app's check and the service's read never runs elevated.
    /// Left out by older apps; a service that predates it ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_core_sha256: Option<String>,
}

/// What the service answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// The service's protocol and build version.
    Hello { protocol: u32, version: String },
    /// The core runs. `process_handle` is a handle to it, already duplicated
    /// into the calling process (synchronize, query and terminate rights).
    /// `core_sha256` is the SHA-256 of the file the service runs; the app
    /// ends the core when it is not the one it asked for.
    Started {
        pid: u32,
        process_handle: u64,
        core_sha256: String,
    },
    /// The caller's core is stopped; `was_running` says whether one ran.
    Stopped { was_running: bool },
    /// Whether the caller's core runs.
    Status { running: bool, pid: Option<u32> },
    /// The request failed.
    Error { code: ErrorCode, message: String },
}

/// Why a request failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The first request was not `Hello`, or the protocols differ.
    ProtocolMismatch,
    /// The caller's account did not install the service.
    NotAuthorized,
    /// The caller has no linked administrator token to run the core with.
    NotAdmin,
    /// The request failed validation.
    InvalidRequest,
    /// `zephyr-mihomo.exe` is missing from the core directory or is not an
    /// executable.
    CoreMissing,
    /// The core in the core directory is not the one the app hashed
    /// ([`StartCore::expected_core_sha256`]): it changed in between. Nothing
    /// was started or stopped.
    CoreChanged,
    /// Starting the core failed.
    LaunchFailed,
    /// Anything else on the service's side.
    Internal,
}

impl ErrorCode {
    /// The code as the app reports it (the serialized name).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::NotAuthorized => "not_authorized",
            Self::NotAdmin => "not_admin",
            Self::InvalidRequest => "invalid_request",
            Self::CoreMissing => "core_missing",
            Self::CoreChanged => "core_changed",
            Self::LaunchFailed => "launch_failed",
            Self::Internal => "internal",
        }
    }
}

/// How a service's protocol relates to the app's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compatibility {
    /// Same protocol: use the service as it is.
    Current,
    /// Different protocol (older or newer): the app's service must be
    /// installed over it before it can be used.
    NeedsReinstall,
}

/// Compare a service's protocol with this build's.
#[must_use]
pub const fn compatibility(service_protocol: u32) -> Compatibility {
    if service_protocol == PROTOCOL_VERSION {
        Compatibility::Current
    } else {
        Compatibility::NeedsReinstall
    }
}

/// A frame that could not be read or decoded.
#[derive(Debug)]
pub enum FrameError {
    /// Reading failed.
    Io(std::io::Error),
    /// The line is longer than [`MAX_FRAME_BYTES`].
    TooLong,
    /// The line is not a valid message.
    Malformed(String),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "pipe read failed: {e}"),
            Self::TooLong => write!(f, "message longer than {MAX_FRAME_BYTES} bytes"),
            Self::Malformed(e) => write!(f, "malformed message: {e}"),
        }
    }
}

impl std::error::Error for FrameError {}

/// One message as a line.
///
/// # Errors
/// Only when `message` cannot be serialized, which the types here never do.
pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(line)
}

/// Read one line, without its newline. `Ok(None)` at a clean end of stream.
///
/// # Errors
/// [`FrameError::TooLong`] for a line over [`MAX_FRAME_BYTES`] (nothing past
/// the limit is buffered), [`FrameError::Io`] when reading fails or the stream
/// ends mid-line.
pub fn read_frame<R: BufRead>(reader: &mut R) -> Result<Option<Vec<u8>>, FrameError> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().map_err(FrameError::Io)?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            return Err(FrameError::Io(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            )));
        }
        let (chunk, done) = match available.iter().position(|&b| b == b'\n') {
            Some(end) => (available.get(..end).unwrap_or_default(), true),
            None => (available, false),
        };
        if line.len() + chunk.len() > MAX_FRAME_BYTES {
            return Err(FrameError::TooLong);
        }
        line.extend_from_slice(chunk);
        let consumed = chunk.len() + usize::from(done);
        reader.consume(consumed);
        if done {
            return Ok(Some(line));
        }
    }
}

/// Decode a request line.
///
/// # Errors
/// [`FrameError::Malformed`] when the line is not a request.
pub fn decode_request(line: &[u8]) -> Result<Request, FrameError> {
    serde_json::from_slice(line).map_err(|e| FrameError::Malformed(e.to_string()))
}

/// Decode a response line.
///
/// # Errors
/// [`FrameError::Malformed`] when the line is not a response.
pub fn decode_response(line: &[u8]) -> Result<Response, FrameError> {
    serde_json::from_slice(line).map_err(|e| FrameError::Malformed(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{
        compatibility, decode_request, decode_response, encode, read_frame, Compatibility,
        ErrorCode, FrameError, Request, Response, StartCore, MAX_FRAME_BYTES, PROTOCOL_VERSION,
    };
    use std::io::{BufReader, Cursor};

    fn round_trip_request(request: &Request) -> Request {
        let line = encode(request).unwrap_or_default();
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(line.iter().position(|&b| b == b'\n'), Some(line.len() - 1));
        let mut reader = Cursor::new(line);
        let frame = read_frame(&mut reader).ok().flatten().unwrap_or_default();
        decode_request(&frame).unwrap_or(Request::Status)
    }

    #[test]
    fn requests_round_trip() {
        let start = Request::StartCore(StartCore {
            core_dir: r"C:\Users\me\AppData\Roaming\com.zephyr.desktop\core".to_owned(),
            args: vec!["-m".to_owned(), "line\nbreak".to_owned()],
            log_path: Some(r"C:\Users\me\x.log".to_owned()),
            expected_core_sha256: Some("ab".repeat(32)),
        });
        for request in [
            Request::Hello {
                protocol: PROTOCOL_VERSION,
            },
            start,
            Request::StopCore,
        ] {
            assert_eq!(round_trip_request(&request), request);
        }
    }

    #[test]
    fn responses_round_trip() {
        for response in [
            Response::Hello {
                protocol: 7,
                version: "0.1.0".to_owned(),
            },
            Response::Started {
                pid: 42,
                process_handle: 0x1234,
                core_sha256: "ab".to_owned(),
            },
            Response::Stopped { was_running: true },
            Response::Status {
                running: false,
                pid: None,
            },
            Response::Error {
                code: ErrorCode::NotAdmin,
                message: "no".to_owned(),
            },
        ] {
            let line = encode(&response).unwrap_or_default();
            let decoded = decode_response(line.strip_suffix(b"\n").unwrap_or_default());
            assert_eq!(decoded.ok(), Some(response));
        }
    }

    #[test]
    fn the_wire_format_is_stable() {
        let line = encode(&Request::Hello { protocol: 1 }).unwrap_or_default();
        assert_eq!(line, b"{\"type\":\"hello\",\"protocol\":1}\n");
        let line = encode(&Response::Error {
            code: ErrorCode::ProtocolMismatch,
            message: String::new(),
        })
        .unwrap_or_default();
        assert_eq!(
            line,
            b"{\"type\":\"error\",\"code\":\"protocol_mismatch\",\"message\":\"\"}\n"
        );
        assert_eq!(ErrorCode::CoreMissing.as_str(), "core_missing");
        assert_eq!(ErrorCode::CoreChanged.as_str(), "core_changed");
        let line = encode(&Response::Error {
            code: ErrorCode::CoreChanged,
            message: String::new(),
        })
        .unwrap_or_default();
        assert!(line.starts_with(b"{\"type\":\"error\",\"code\":\"core_changed\""));
    }

    /// `StartCore` as protocol 1 services shipped before the expected hash.
    #[derive(Debug, serde::Deserialize, PartialEq, Eq)]
    struct StartCoreBeforeHash {
        core_dir: String,
        args: Vec<String>,
        log_path: Option<String>,
    }

    #[test]
    fn the_expected_hash_keeps_the_protocol_compatible_both_ways() {
        // An app without it: the field is left out on the wire, and a start
        // without it still decodes (as no expectation).
        let without = StartCore {
            core_dir: "C:\\c".to_owned(),
            args: Vec::new(),
            log_path: None,
            expected_core_sha256: None,
        };
        let line = encode(&Request::StartCore(without.clone())).unwrap_or_default();
        assert!(!String::from_utf8_lossy(&line).contains("expected_core_sha256"));
        let old_line = br#"{"type":"start_core","core_dir":"C:\\c","args":[],"log_path":null}"#;
        assert_eq!(
            decode_request(old_line).ok(),
            Some(Request::StartCore(without))
        );
        // A service that predates it reads a start that carries it.
        let with = encode(&Request::StartCore(StartCore {
            core_dir: "C:\\c".to_owned(),
            args: vec!["-m".to_owned()],
            log_path: None,
            expected_core_sha256: Some("0".repeat(64)),
        }))
        .unwrap_or_default();
        let value: serde_json::Value =
            serde_json::from_slice(with.strip_suffix(b"\n").unwrap_or_default())
                .unwrap_or_default();
        let old: Option<StartCoreBeforeHash> = serde_json::from_value(value).ok();
        assert_eq!(
            old,
            Some(StartCoreBeforeHash {
                core_dir: "C:\\c".to_owned(),
                args: vec!["-m".to_owned()],
                log_path: None,
            })
        );
    }

    #[test]
    fn several_frames_are_read_in_order_and_the_end_is_clean() {
        let mut reader = BufReader::with_capacity(4, Cursor::new(b"abc\ndefgh\n".to_vec()));
        assert_eq!(
            read_frame(&mut reader).ok().flatten(),
            Some(b"abc".to_vec())
        );
        assert_eq!(
            read_frame(&mut reader).ok().flatten(),
            Some(b"defgh".to_vec())
        );
        assert!(matches!(read_frame(&mut reader), Ok(None)));
    }

    #[test]
    fn a_truncated_or_oversized_frame_is_an_error() {
        let mut reader = Cursor::new(b"abc".to_vec());
        assert!(matches!(read_frame(&mut reader), Err(FrameError::Io(_))));
        let mut long = vec![b'x'; MAX_FRAME_BYTES + 1];
        long.push(b'\n');
        let mut reader = Cursor::new(long);
        assert!(matches!(read_frame(&mut reader), Err(FrameError::TooLong)));
        let mut exact = vec![b'x'; MAX_FRAME_BYTES];
        exact.push(b'\n');
        let mut reader = Cursor::new(exact);
        assert!(read_frame(&mut reader).is_ok_and(|f| f.is_some()));
    }

    #[test]
    fn garbage_and_unknown_requests_are_malformed() {
        for line in [
            &b"not json"[..],
            b"{\"type\":\"run_anything\",\"exe\":\"cmd.exe\"}",
            b"{\"type\":\"start_core\",\"core_dir\":\"x\"}",
        ] {
            assert!(matches!(
                decode_request(line),
                Err(FrameError::Malformed(_))
            ));
        }
    }

    #[test]
    fn only_the_same_protocol_is_current() {
        assert_eq!(compatibility(PROTOCOL_VERSION), Compatibility::Current);
        assert_eq!(
            compatibility(PROTOCOL_VERSION + 1),
            Compatibility::NeedsReinstall
        );
        assert_eq!(
            compatibility(PROTOCOL_VERSION - 1),
            Compatibility::NeedsReinstall
        );
    }
}
