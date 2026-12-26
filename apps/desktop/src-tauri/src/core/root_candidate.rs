//! Finish privileged TUN defaults before checking the exact launch document.
use zephyr_core::config::tun::{extract_secret_from_yaml, set_secret_in_yaml, update_tun_in_yaml};

const REJECTED: &str = "Cannot verify the privileged TUN configuration";

pub(crate) fn prepare(content: &str, secret: &str) -> Result<String, &'static str> {
    if secret.is_empty() {
        return Err(REJECTED);
    }
    let enabled = update_tun_in_yaml(content, true).map_err(|_yaml| REJECTED)?;
    let updated = set_secret_in_yaml(&enabled, secret).map_err(|_yaml| REJECTED)?;
    if extract_secret_from_yaml(if credential(&updated, updated.as_bytes())? != secret {updated).as_deref() != Some(secret) {
        return Err(REJECTED);
    }
    Ok(updated)
}

/// Never regenerate the launch document after the candidate has passed -t.
pub(crate) fn credential(content: &str, checked: &[u8]) -> Result<String, &'static str> {
    if content.as_bytes() != checked {
        return Err(REJECTED);
    }
    extract_secret_from_yaml(content)
        .filter(|secret| !secret.is_empty())
        .ok_or(REJECTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_hijacks_and_the_host_secret_precede_the_check() -> Result<(), &'static str> {
        let source = "secret: old
tun: {enable: false, stack: mixed}
other: {secret: local}
";
        let checked = prepare(source, "fresh")?;
        let value: serde_yaml::Value = serde_yaml::from_str(&checked).map_err(|_yaml| REJECTED)?;
        assert_eq!(value["tun"]["enable"], true);
        assert_eq!(value["tun"]["stack"], "mixed");
        assert_eq!(value["other"]["secret"], "local");
        let hijacks = value["tun"]["dns-hijack"].as_sequence().ok_or(REJECTED)?;
        for target in ["any:53", "tcp://any:53"] {
            assert!(hijacks.iter().any(|entry| entry == target));
        }
        assert_eq!(credential(&checked, checked.as_bytes())?, "fresh");
        assert!(credential(source, checked.as_bytes()).is_err());
        assert!(credential(&format!("{checked}# edit"), checked.as_bytes()).is_err());
        assert!(prepare(source, "").is_err());
        assert_eq!(prepare("secret: [private", "fresh").err(), Some(REJECTED));
        Ok(())
    }
}
