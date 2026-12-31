//! Only an exact host injection is eligible for managed translation or
//! omission during controller-only rollback. Never trust a reserved name.
use serde_json::json;
use serde_yaml::Value as Yaml;

pub(crate) const GROUP: &str = "ZEPHYR-SPEED-TEST";
const LISTENER: &str = "zephyr-speed-test";

pub struct SpeedTest<'a> {
    pub owner: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub port: u16,
}

/// For reproducing a closed document only. `owned` still checks every
/// field, and only the desktop can supply the independent credentials.
pub(super) fn shape<'a>(source: &'a Yaml, listener: &'a Yaml) -> Option<SpeedTest<'a>> {
    let group = source
        .get("proxy-groups")?
        .as_sequence()?
        .iter()
        .find(|item| item.get("name").and_then(Yaml::as_str) == Some(GROUP))?;
    let [user] = listener.get("users")?.as_sequence()?.as_slice() else {
        return None;
    };
    Some(SpeedTest {
        owner: group.get("x-zephyr-owner")?.as_str()?,
        username: user.get("username")?.as_str()?,
        password: user.get("password")?.as_str()?,
        port: u16::try_from(listener.get("port")?.as_u64()?).ok()?,
    })
}

impl SpeedTest<'_> {
    /// A private selector may only serve the authenticated host listener.
    /// Check resolved values, including aliases and escaped rule targets.
    #[must_use]
    pub fn isolated(&self, delivered: &str) -> bool {
        self.check_isolation(delivered).is_some()
    }

    fn check_isolation(&self, delivered: &str) -> Option<()> {
        let mut document = super::rollback_document(delivered.as_bytes())?;
        let index = owned(&document, self)?;
        document
            .get_mut("proxy-groups")?
            .as_sequence_mut()?
            .remove(index);
        document
            .get_mut("listeners")?
            .as_sequence_mut()?
            .retain(|item| item.get("name").and_then(Yaml::as_str) != Some(LISTENER));
        // Reject ambiguous references even outside common rule positions.
        // JSON does not wrap strings or escape the ASCII selector name.
        (!serde_json::to_string(&document).ok()?.contains(GROUP)).then_some(())
    }
}

pub(crate) fn owned(source: &Yaml, proof: &SpeedTest<'_>) -> Option<usize> {
    if proof.owner.is_empty()
        || proof.username.is_empty()
        || proof.password.is_empty()
        || proof.port == 0
    {
        return None;
    }
    let mut index = None;
    let mut listener = false;
    for (key, name, expected) in [
        (
            "proxy-groups",
            GROUP,
            json!({"name":GROUP,"type":"select","hidden":true,"include-all":true,
            "exclude-type":"Direct|Compatible|Pass","proxies":["REJECT"],"x-zephyr-owner":proof.owner}),
        ),
        (
            "listeners",
            LISTENER,
            json!({"name":LISTENER,"type":"mixed","listen":"127.0.0.1","port":proof.port,
            "proxy":GROUP,"udp":false,"users":[{"username":proof.username,"password":proof.password}]}),
        ),
    ] {
        let items = source.get(key).and_then(Yaml::as_sequence)?;
        for (i, item) in items.iter().enumerate() {
            if item.get("name").and_then(Yaml::as_str) != Some(name) {
                continue;
            }
            if serde_json::to_value(item).ok()? != expected {
                return None;
            }
            if name == GROUP {
                if index.replace(i).is_some() {
                    return None;
                }
            } else if std::mem::replace(&mut listener, true) {
                return None;
            }
        }
    }
    if !listener {
        return None;
    }
    index
}
