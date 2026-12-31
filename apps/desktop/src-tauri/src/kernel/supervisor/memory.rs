//! Linux fixture readings belong to the supervised process, not its launcher.
use super::{linux, OwnedPid};
use std::{fs, io};

fn kib(data: &str, key: &str) -> Option<u64> {
    let mut words = data
        .lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_ascii_whitespace();
    let amount = words.next()?.parse().ok()?;
    (words.next()? == "kB" && words.next().is_none()).then_some(amount)
}

pub(super) fn sample(process: OwnedPid) -> io::Result<(u64, u64, u64)> {
    let status = fs::read_to_string(format!("/proc/{}/status", process.pid))?;
    let maps = fs::read_to_string(format!("/proc/{}/smaps_rollup", process.pid))?;
    if linux::identity(process.pid) != Some(process) {
        return Err(io::Error::other("memory sample outlived worker"));
    }
    Ok((
        kib(&status, "VmRSS:").ok_or_else(|| io::Error::other("missing RSS"))?,
        kib(&status, "VmHWM:").ok_or_else(|| io::Error::other("missing peak RSS"))?,
        kib(&maps, "Pss:").ok_or_else(|| io::Error::other("missing PSS"))?,
    ))
}

#[test]
fn sampling_requires_kibibytes() {
    assert_eq!(kib("VmRSS: 12 kB", "VmRSS:"), Some(12));
    assert_eq!(kib("VmRSS: 12", "VmRSS:"), None);
    assert_eq!(kib("VmRSS: 12 MB", "VmRSS:"), None);
}
