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
use std::num::NonZeroU64;
use zephyr_kernel::KernelKind;

/// Bumped whenever a request or response changes shape or meaning.
// v11 adds host-owned, connection-independent disconnect protection.
pub const PROTOCOL_VERSION: u32 = 11;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum GuardAction {
    Arm,
    Verify,
    Release,
    /// Only a currently hosted process and a newly observed virtual adapter.
    Attach {
        index: u32,
    },
}

/// The private Linux pipe additionally supports read-only child proofs.
#[cfg(target_os = "linux")]
pub const LINUX_PROTOCOL_VERSION: u32 = 12;

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "check", rename_all = "snake_case", deny_unknown_fields)]
pub enum LinuxCheck {
    Sockets { inodes: Vec<u64> },
    Launch { image: [u8; 32], home: [u8; 32] },
    Tunnel { namespace: (u64, u64) },
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "proof", rename_all = "snake_case", deny_unknown_fields)]
pub enum LinuxProof {
    Unconfirmed {},
    Confirmed {},
    Tunnel { name: String, index: u32 },
}

/// Linux uses a private pkexec pipe, not a caller-selected executable or
/// interface. Only the helper can resolve the process to a TUN descriptor.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LinuxGuard {
    Inspect {
        pid: u32,
        started_at: u64,
        query: LinuxCheck,
    },
    Arm {},
    Attach {
        pid: u32,
        started_at: u64,
    },
    Verify {},
    Release {},
}

/// The first revision retires the failed target, the second publishes the
/// fallback. Use the same reservation even if the target fails before publish.
pub const ROLLBACK_STEP: u64 = 2;

/// The service's name in the service control manager.
pub const SERVICE_NAME: &str = "ZephyrService";

/// The name shown in the Services console.
pub const SERVICE_DISPLAY_NAME: &str = "Zephyr TUN Service";

/// The pipe the service listens on.
pub const PIPE_NAME: &str = r"\\.\pipe\zephyr-service";

/// The app identifier (`tauri.conf.json`), which names the app's data
/// directory under `%APPDATA%`.
pub const APP_IDENTIFIER: &str = "com.zephyr.desktop";

/// Administrator-only stop for servicing the machine-wide installation.
pub const CONTROL_STOP_CORES: u32 = 128;

/// Longest line either side accepts.
pub const MAX_FRAME_BYTES: usize = 64 * 1024;

/// What the app asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// First request on every connection.
    Hello {
        protocol: u32,
    },
    Guard {
        action: GuardAction,
    },
    /// Authorize and stage a snapshot without claiming or stopping a core.
    PrepareCore(StartCore),
    /// Revalidate before retirement. Only this explicitly paired standby
    /// may survive one attempted launch, still on its own original pipe.
    ConfirmCore {
        start: StartCore,
        fallback: Option<NonZeroU64>,
    },
    /// Restage only the same confirmed fallback after a long observation.
    ReprepareRollback {
        start: StartCore,
        ticket: NonZeroU64,
    },
    /// Consume the exact preparation on this pipe, only in an empty slot.
    StartCore(StartCore),
    /// A delayed stop cannot match a replacement on this connection.
    StopCore {
        instance: NonZeroU64,
    },
    /// Whether the caller's core runs.
    Status {},
}

/// The host must derive the alternate document itself, not accept a second file.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Startup {
    Delivered,
    ControllerOnly([u8; 32]),
}

/// Bind a managed start to the prepared build and delivered bytes. Digests
/// guard against changes after preparation. The host must independently
/// check the trusted build pins, companions, caller and managed paths.
/// Privileged launch uses only host-owned flags. Native profiles are excluded.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartCore {
    pub kernel: KernelKind,
    pub instance: NonZeroU64,
    pub build: [u8; 32],
    pub delivery: [u8; 32],
    pub startup: Startup,
}

impl std::fmt::Debug for StartCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartCore")
            .field("kernel", &self.kernel)
            .field("instance", &self.instance)
            .finish_non_exhaustive()
    }
}

/// What the service answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    /// The service's protocol and build version.
    Hello {
        protocol: u32,
        version: String,
    },
    Guard {
        action: GuardAction,
        armed: bool,
    },
    /// Acknowledges the checked snapshot, not a running process.
    Prepared(StartCore),
    /// A ticket is an account-local correlation ID, never launch authority.
    Confirmed {
        start: StartCore,
        ticket: NonZeroU64,
    },
    /// On Windows `process_handle` is duplicated into the caller (synchronize
    /// and limited query only). On Darwin it is the process start time in
    /// microseconds. Only the service retains the actual child handle there.
    Started {
        kernel: KernelKind,
        instance: NonZeroU64,
        pid: u32,
        process_handle: u64,
    },
    /// The caller's core is stopped; `was_running` says whether one ran.
    Stopped {
        instance: NonZeroU64,
        was_running: bool,
    },
    /// Whether the caller's core runs.
    Status {
        running: Option<Running>,
    },
    /// The request failed.
    Error {
        code: ErrorCode,
    },
}

/// A status reply identifies one connection-owned launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Running {
    pub kernel: KernelKind,
    pub instance: NonZeroU64,
    pub pid: u32,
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
    /// The requested configuration exceeds the privileged launch policy.
    PolicyDenied,
    /// The requested managed build is unavailable.
    CoreMissing,
    /// Another start won admission or the account still owns a process.
    Occupied,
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
            Self::PolicyDenied => "policy_denied",
            Self::CoreMissing => "core_missing",
            Self::Occupied => "occupied",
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
    Malformed,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "pipe read failed: {e}"),
            Self::TooLong => write!(f, "message longer than {MAX_FRAME_BYTES} bytes"),
            Self::Malformed => f.write_str("malformed message"),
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
    serde_json::from_slice(line).map_err(|_error| FrameError::Malformed)
}

/// Decode a response line.
///
/// # Errors
/// [`FrameError::Malformed`] when the line is not a response.
pub fn decode_response(line: &[u8]) -> Result<Response, FrameError> {
    serde_json::from_slice(line).map_err(|_error| FrameError::Malformed)
}

#[cfg(test)]
mod tests {
    use super::{
        compatibility, decode_request, decode_response, encode, read_frame, Compatibility,
        ErrorCode, FrameError, Request, Response, StartCore, Startup, MAX_FRAME_BYTES,
        PROTOCOL_VERSION,
    };
    use super::{KernelKind, NonZeroU64};
    use std::io::{BufReader, Cursor};

    fn round_trip_request(request: &Request) -> Request {
        let line = encode(request).unwrap_or_default();
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(line.iter().position(|&b| b == b'\n'), Some(line.len() - 1));
        let mut reader = Cursor::new(line);
        let frame = read_frame(&mut reader).ok().flatten().unwrap_or_default();
        decode_request(&frame).unwrap_or(Request::Status {})
    }

    #[test]
    fn requests_round_trip() {
        let start = StartCore {
            kernel: KernelKind::SingBox,
            instance: NonZeroU64::MIN,
            build: [43; 32],
            delivery: [97; 32],
            startup: Startup::Delivered,
        };
        assert!(!format!("{start:?}").contains("97"));
        for request in [
            Request::Hello {
                protocol: PROTOCOL_VERSION,
            },
            Request::PrepareCore(start.clone()),
            Request::ConfirmCore {
                start: start.clone(),
                fallback: None,
            },
            Request::ConfirmCore {
                start: start.clone(),
                fallback: Some(NonZeroU64::MAX),
            },
            Request::ReprepareRollback {
                start: start.clone(),
                ticket: NonZeroU64::MAX,
            },
            Request::StartCore(start),
            Request::StopCore {
                instance: NonZeroU64::MIN,
            },
        ] {
            assert_eq!(round_trip_request(&request), request);
        }
    }

    #[test]
    fn no_caller_paths_flags_or_missing_build_evidence() -> serde_json::Result<()> {
        let request = Request::StartCore(StartCore {
            kernel: KernelKind::Mihomo,
            instance: NonZeroU64::MIN,
            build: [8; 32],
            delivery: [9; 32],
            startup: Startup::ControllerOnly([5; 32]),
        });
        let mut object = serde_json::to_value(request)?;
        for field in ["args", "exe", "log_path", "core_dir", "native"] {
            if let Some(map) = object.as_object_mut() {
                map.insert(field.to_owned(), serde_json::json!("secret"));
            }
            let result = decode_request(&encode(&object)?);
            assert!(matches!(result, Err(FrameError::Malformed)));
            assert!(!format!("{result:?}").contains("secret"));
            if let Some(map) = object.as_object_mut() {
                map.remove(field);
            }
        }
        for field in ["kernel", "build", "delivery", "instance", "startup"] {
            let mut missing = object.clone();
            if let Some(map) = missing.as_object_mut() {
                map.remove(field);
            }
            assert!(decode_request(&encode(&missing)?).is_err());
        }
        Ok(())
    }

    #[test]
    fn responses_round_trip() {
        for response in [
            Response::Hello {
                protocol: PROTOCOL_VERSION,
                version: "0.1.0".to_owned(),
            },
            Response::Prepared(StartCore {
                kernel: KernelKind::SingBox,
                instance: NonZeroU64::MIN,
                build: [1; 32],
                delivery: [2; 32],
                startup: Startup::Delivered,
            }),
            Response::Confirmed {
                start: StartCore {
                    kernel: KernelKind::Mihomo,
                    instance: NonZeroU64::MIN,
                    build: [3; 32],
                    delivery: [4; 32],
                    startup: Startup::ControllerOnly([6; 32]),
                },
                ticket: NonZeroU64::MAX,
            },
            Response::Started {
                kernel: KernelKind::Mihomo,
                instance: NonZeroU64::MIN,
                pid: 42,
                process_handle: 0x1234,
            },
            Response::Stopped {
                instance: NonZeroU64::MIN,
                was_running: true,
            },
            Response::Status { running: None },
            Response::Error {
                code: ErrorCode::NotAdmin,
            },
        ] {
            let line = encode(&response).unwrap_or_default();
            let decoded = decode_response(line.strip_suffix(b"\n").unwrap_or_default());
            assert_eq!(decoded.ok(), Some(response));
        }
    }

    #[test]
    fn extra_status_and_error_fields_are_rejected() {
        assert!(decode_request(br#"{"type":"status","pid":42}"#).is_err());
        assert!(
            decode_response(br#"{"type":"error","code":"internal","message":"secret"}"#).is_err()
        );
    }

    #[test]
    fn the_wire_format_is_stable() {
        let line = encode(&Request::Hello {
            protocol: PROTOCOL_VERSION,
        })
        .unwrap_or_default();
        assert_eq!(line, b"{\"type\":\"hello\",\"protocol\":11}\n");
        assert_eq!(compatibility(10), Compatibility::NeedsReinstall);
        assert!(decode_request(br#"{"type":"guard","action":"arm","rules":"pass"}"#).is_err());
        for action in [
            super::GuardAction::Arm,
            super::GuardAction::Verify,
            super::GuardAction::Release,
            super::GuardAction::Attach { index: 3 },
        ] {
            let request = Request::Guard { action };
            assert_eq!(round_trip_request(&request), request);
        }
        let line = encode(&Response::Error {
            code: ErrorCode::ProtocolMismatch,
        })
        .unwrap_or_default();
        assert_eq!(
            line,
            b"{\"type\":\"error\",\"code\":\"protocol_mismatch\"}\n"
        );
        assert_eq!(ErrorCode::CoreMissing.as_str(), "core_missing");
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
            assert!(matches!(decode_request(line), Err(FrameError::Malformed)));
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
