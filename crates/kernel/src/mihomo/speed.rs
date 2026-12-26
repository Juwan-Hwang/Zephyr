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
