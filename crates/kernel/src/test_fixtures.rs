//! Synthetic credentials for the local listener and subscription fixtures.
pub const SPEED_TEST_PASSWORD: &str = "private";

#[cfg(feature = "singbox")]
pub const NAIVE_SUBSCRIPTION: &str = r#"{"outbounds":[{"type":"naive","tag":"home","server":"192.0.2.20","server_port":443,"username":"demo","password":"private","tls":{"enabled":true,"server_name":"edge.invalid"}}]}"#;
