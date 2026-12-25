//! Keep the origin of each fact through observation and publication.
use super::ClashDialect;
use serde::Serialize;
use serde_json::Value;

/// The protocol a managed proxy listener speaks.
///
/// An enum rather than a string so the HTTP-only decisions (the system proxy
/// action) cannot be broken by a typo or a drifting literal: a `!= "http"`
/// comparison against a misspelled value would silently accept SOCKS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyScheme {
    /// `mixed-port` / `port`: an HTTP (or mixed) listener.
    Http,
    /// `socks-port`: a SOCKS listener, which cannot serve HTTP proxy requests.
    Socks5h,
}

impl ProxyScheme {
    /// URL scheme for this protocol, as it appears in proxy URLs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Socks5h => "socks5h",
        }
    }

    /// Whether this protocol can serve HTTP proxy requests, which is what the
    /// system proxy settings require.
    #[must_use]
    pub const fn serves_http(self) -> bool {
        matches!(self, Self::Http)
    }
}

/// The managed proxy endpoint: the port the core listens on plus the scheme that
/// listener actually speaks.
///
/// The scheme is not cosmetic. `mixed-port`/`port` speak HTTP, but a
/// configuration that exposes only `socks-port` speaks SOCKS, and advertising
/// such an endpoint as `http://` produces a proxy setting that cannot connect —
/// the copy-env variables and the system proxy would both point HTTP traffic at
/// a SOCKS listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyEndpoint {
    /// The configured listener port.
    pub port: u16,
    /// The protocol the matched listener speaks.
    pub scheme: ProxyScheme,
}

impl ProxyEndpoint {
    /// A `mixed-port` / `port` listener, which speaks HTTP.
    #[must_use]
    pub const fn http(port: u16) -> Self {
        Self {
            port,
            scheme: ProxyScheme::Http,
        }
    }

    /// A `socks-port` listener.
    #[must_use]
    pub const fn socks5h(port: u16) -> Self {
        Self {
            port,
            scheme: ProxyScheme::Socks5h,
        }
    }

    /// The endpoint as `host:port`, the form system proxy settings take.
    #[must_use]
    pub fn host_port(self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// The endpoint as a proxy URL (`http://127.0.0.1:7890`,
    /// `socks5h://127.0.0.1:7891`), the form HTTP clients and proxy environment
    /// variables take.
    #[must_use]
    pub fn proxy_url(self) -> String {
        format!("{}://{}", self.scheme.as_str(), self.host_port())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Rule,
    Global,
    Direct,
}

impl Mode {
    #[must_use]
    pub const fn parse(mode: &str) -> Option<Self> {
        if mode.eq_ignore_ascii_case("rule") {
            Some(Self::Rule)
        } else if mode.eq_ignore_ascii_case("global") {
            Some(Self::Global)
        } else if mode.eq_ignore_ascii_case("direct") {
            Some(Self::Direct)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Global => "global",
            Self::Direct => "direct",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "source", content = "value", rename_all = "lowercase")]
pub enum Fact<T> {
    Kernel(T),
    Observed(T),
    Expected(T),
    Unknown,
}

impl<T: Copy> Fact<T> {
    #[must_use]
    pub const fn confirmed(self) -> Option<T> {
        match self {
            Self::Kernel(value) | Self::Observed(value) => Some(value),
            Self::Expected(_) | Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeFacts {
    pub endpoint: Fact<Option<ProxyEndpoint>>,
    pub mode: Fact<Mode>,
    pub tun_enabled: Fact<bool>,
}

impl RuntimeFacts {
    pub const UNKNOWN: Self = Self {
        endpoint: Fact::Unknown,
        mode: Fact::Unknown,
        tun_enabled: Fact::Unknown,
    };

    #[must_use]
    pub const fn expected(endpoint: Option<ProxyEndpoint>) -> Self {
        Self {
            endpoint: Fact::Expected(endpoint),
            ..Self::UNKNOWN
        }
    }

    /// Apply only fields the controller can actually report. Missing or
    /// malformed values cannot carry prior observations into a new sample.
    #[must_use]
    pub fn read_configs(self, dialect: ClashDialect, configs: &Value) -> Self {
        let mode = dialect.config_mode(configs).and_then(Mode::parse);
        let tun = dialect.config_tun_enabled(configs);
        let endpoint = match dialect {
            ClashDialect::Mihomo => reported_endpoint(configs),
            // Zero ports and a null TUN are compatibility placeholders.
            ClashDialect::SingBox => None,
        };
        Self {
            endpoint: sample(self.endpoint, endpoint),
            mode: sample(self.mode, mode),
            tun_enabled: sample(self.tun_enabled, tun),
        }
    }
}

fn sample<T>(prior: Fact<T>, answer: Option<T>) -> Fact<T> {
    if let Some(value) = answer {
        return Fact::Kernel(value);
    }
    match prior {
        Fact::Expected(_) => prior,
        Fact::Unknown | Fact::Kernel(_) | Fact::Observed(_) => Fact::Unknown,
    }
}

fn reported_endpoint(configs: &Value) -> Option<Option<ProxyEndpoint>> {
    let mut reported = false;
    for field in ["mixed-port", "port", "socks-port"] {
        let Some(value) = configs.get(field) else {
            continue;
        };
        let port = value
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .or_else(|| value.as_str()?.trim().parse::<u16>().ok())?;
        reported = true;
        if port != 0 {
            return Some(Some(if field == "socks-port" {
                ProxyEndpoint::socks5h(port)
            } else {
                ProxyEndpoint::http(port)
            }));
        }
    }
    reported.then_some(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn field_sources_are_independent_and_cannot_confirm_expectations() {
        let expected = RuntimeFacts {
            endpoint: Fact::Expected(Some(ProxyEndpoint::http(7890))),
            mode: Fact::Expected(Mode::Direct),
            tun_enabled: Fact::Expected(true),
        };
        let answer = json!({"mode":"Rule", "mixed-port":0, "tun":{"enable":false}});
        let live = expected.read_configs(ClashDialect::SingBox, &answer);
        assert_eq!(live.mode, Fact::Kernel(Mode::Rule));
        assert_eq!(live.endpoint, expected.endpoint);
        assert_eq!(live.tun_enabled, expected.tun_enabled);
        assert_eq!(live.tun_enabled.confirmed(), None);
        assert_eq!(live.endpoint.confirmed(), None);
        let reported = expected.read_configs(ClashDialect::Mihomo, &answer);
        assert_eq!(reported.endpoint, Fact::Kernel(None));
        assert_eq!(reported.tun_enabled, Fact::Kernel(false));
        let prior = RuntimeFacts {
            endpoint: Fact::Observed(Some(ProxyEndpoint::http(7890))),
            ..reported
        };
        assert_eq!(
            prior.read_configs(ClashDialect::SingBox, &Value::Null),
            RuntimeFacts::UNKNOWN
        );
    }

    #[test]
    fn invalid_listener_does_not_confirm_an_empty_or_different_endpoint() {
        let read = |value| {
            RuntimeFacts::UNKNOWN
                .read_configs(ClashDialect::Mihomo, &value)
                .endpoint
        };
        for invalid in [
            json!({}),
            json!({"port":-1}),
            json!({"mixed-port":65536, "port":80}),
        ] {
            assert_eq!(read(invalid), Fact::Unknown);
        }
        assert_eq!(
            read(json!({"port":0,"socks-port":" 1080 "})),
            Fact::Kernel(Some(ProxyEndpoint::socks5h(1080)))
        );
        assert_eq!(
            read(json!({"mixed-port":7890,"port":7891,"socks-port":7892})),
            Fact::Kernel(Some(ProxyEndpoint::http(7890)))
        );
    }
}
