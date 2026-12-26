//! A range used to classify downloads is not proof of an active allocator.
//! Extract only the pool actually enabled by a bundled delivery.
use serde_yaml::Value;
use zephyr_core::config::sanitizer::merged_mapping_get;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FakePool {
    #[default]
    Unknown,
    Disabled,
    Active([u8; 5]),
}

impl FakePool {
    #[must_use]
    pub fn read(document: &Value) -> Self {
        let Some(root) = document.as_mapping() else {
            return Self::Unknown;
        };
        let Some(value) = merged_mapping_get(root, "dns", 0) else {
            return Self::Disabled;
        };
        let Some(dns) = value.as_mapping() else {
            return Self::Unknown;
        };
        match merged_mapping_get(dns, "enable", 0).map(Value::as_bool) {
            None | Some(Some(false)) => return Self::Disabled,
            Some(None) => return Self::Unknown,
            Some(Some(true)) => (),
        }
        let Some(mode) = merged_mapping_get(dns, "enhanced-mode", 0) else {
            return Self::Disabled;
        };
        match mode.as_str() {
            Some(m) if m.eq_ignore_ascii_case("fake-ip") => (),
            Some(m) if m.eq_ignore_ascii_case("redir-host") || m.eq_ignore_ascii_case("normal") => {
                return Self::Disabled
            }
            _ => return Self::Unknown,
        }
        let Some(raw) = merged_mapping_get(dns, "fake-ip-range", 0) else {
            return Self::Active([198, 18, 0, 1, 16]);
        };
        let Some((ip, bits)) = raw.as_str().and_then(|v| v.split_once('/')) else {
            return Self::Unknown;
        };
        match (ip.parse::<std::net::Ipv4Addr>(), bits.parse::<u8>()) {
            (Ok(address), Ok(prefix @ 0..=32)) => {
                let [a, b, c, d] = address.octets();
                Self::Active([a, b, c, d, prefix])
            }
            _ => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_only_enabled_pools_including_inherited_ranges() -> Result<(), serde_yaml::Error> {
        for (text, expected) in [
            ("{}", FakePool::Disabled),
            ("dns: {enable: false, enhanced-mode: fake-ip}", FakePool::Disabled),
            ("dns: {enable: true, enhanced-mode: redir-host}", FakePool::Disabled),
            ("dns: {enable: true, enhanced-mode: fake-ip}", FakePool::Active([198,18,0,1,16])),
            ("<<: {dns: {<<: {enable: true, enhanced-mode: Fake-IP, fake-ip-range: 198.19.1.2/17}}}", FakePool::Active([198,19,1,2,17])),
            ("dns: {enable: true, enhanced-mode: fake-ip, fake-ip-range: 10.1.1.1/33}", FakePool::Unknown),
        ] {
            assert_eq!(FakePool::read(&serde_yaml::from_str(text)?), expected);
        }
        Ok(())
    }
}
