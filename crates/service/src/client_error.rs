//! Why talking to the service failed, as the app sees it. Pure, so the app's
//! handling of each case is tested on every platform.

use crate::protocol::{ErrorCode, PROTOCOL_VERSION};

/// Why talking to the service failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The service is not installed.
    NotInstalled,
    /// The service is installed but not listening (stopped or starting).
    NotRunning,
    /// This account may not use the service: another account installed it.
    AccessDenied,
    /// Whatever answers on the pipe is not the installed service.
    UntrustedServer,
    /// The service speaks another protocol version.
    Outdated { protocol: u32 },
    /// The service refused or failed the request.
    Service { code: ErrorCode, message: String },
    /// The service did not answer in time; `step` says what was waited on
    /// (`connect`, or the request).
    TimedOut { step: &'static str },
    /// The pipe failed.
    Io(String),
}

impl ClientError {
    /// Whether this app cannot use the service (it could not be reached, did
    /// not answer, is gone, no longer admits this account, speaks another
    /// protocol, or this sign-in has no administrator token to run the core
    /// with, as after the account became a standard user), as opposed to the service refusing this one request: the
    /// app then stops using it until it is asked again, and runs the core
    /// without it.
    #[must_use]
    pub const fn is_unreachable(&self) -> bool {
        match self {
            Self::NotRunning
            | Self::UntrustedServer
            | Self::TimedOut { .. }
            | Self::Io(_)
            | Self::NotInstalled
            | Self::AccessDenied
            | Self::Outdated { .. }
            | Self::Service {
                code: ErrorCode::NotAuthorized | ErrorCode::ProtocolMismatch | ErrorCode::NotAdmin,
                ..
            } => true,
            Self::Service { .. } => false,
        }
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => write!(f, "the TUN service is not installed"),
            Self::NotRunning => write!(f, "the TUN service is not running"),
            Self::AccessDenied => write!(f, "this account may not use the TUN service"),
            Self::UntrustedServer => write!(f, "the TUN service pipe is not served by the service"),
            Self::Outdated { protocol } => write!(
                f,
                "the TUN service speaks protocol {protocol}, this app {PROTOCOL_VERSION}"
            ),
            Self::Service { code, message } => write!(f, "{}: {message}", code.as_str()),
            Self::TimedOut { step } => write!(f, "the TUN service did not answer in time ({step})"),
            Self::Io(e) => write!(f, "TUN service pipe: {e}"),
        }
    }
}

impl std::error::Error for ClientError {}

#[cfg(test)]
mod tests {
    use super::ClientError;
    use crate::protocol::ErrorCode;

    #[test]
    fn a_service_this_app_cannot_use_is_unreachable_and_a_refusal_is_not() {
        for error in [
            ClientError::NotRunning,
            ClientError::UntrustedServer,
            ClientError::TimedOut { step: "connect" },
            ClientError::Io("broken pipe".to_owned()),
            // Removed, updated or re-permissioned after the readiness probe.
            ClientError::NotInstalled,
            ClientError::AccessDenied,
            ClientError::Outdated { protocol: 9 },
            ClientError::Service {
                code: ErrorCode::NotAuthorized,
                message: String::new(),
            },
            ClientError::Service {
                code: ErrorCode::NotAdmin,
                message: String::new(),
            },
        ] {
            assert!(error.is_unreachable(), "{error}");
        }
        assert!(!ClientError::Service {
            code: ErrorCode::InvalidRequest,
            message: "argument '-d' is not allowed".to_owned(),
        }
        .is_unreachable());
    }

    #[test]
    fn a_timeout_says_what_it_waited_on() {
        assert_eq!(
            ClientError::TimedOut { step: "start_core" }.to_string(),
            "the TUN service did not answer in time (start_core)"
        );
    }
}
