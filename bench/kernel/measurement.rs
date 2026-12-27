// Used only by the Linux supervisor fixture. Count kernel process CPU, excluding
// this test's load generator and receivers, and validate both process lifetimes.
use super::{hit, Instant, ManagedChild, Result, Targets, TcpStream};
use crate::kernel::supervisor::{linux, OwnedPid};
use serde_json::{json, Value};
use std::{fs, io};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const CHUNK: usize = 32 * 1024;
const CHUNKS: usize = 4096;

pub(super) async fn send(stream: &mut TcpStream, marker: u8) -> io::Result<()> {
    let block = vec![marker; CHUNK];
    for _ in 0..CHUNKS {
        stream.write_all(&block).await?;
    }
    Ok(())
}

fn cpu_ticks(stat: &[u8], start: u64) -> Option<u64> {
    let tail = stat.get(stat.iter().rposition(|b| *b == b')')? + 1..)?;
    let mut fields = std::str::from_utf8(tail).ok()?.split_ascii_whitespace();
    // The first field after comm is 3. Read process-wide utime, stime, starttime.
    let user: u64 = fields.nth(11)?.parse().ok()?;
    let system = fields.next()?.parse().ok()?;
    if fields.nth(6)?.parse::<u64>().ok()? != start {
        return None;
    }
    user.checked_add(system)
}

fn total_ticks(processes: &[OwnedPid]) -> Result<u64> {
    let mut ticks = 0_u64;
    for process in processes {
        let stat = fs::read(format!("/proc/{}/stat", process.pid))?;
        let value = cpu_ticks(&stat, process.started_at).ok_or("process changed")?;
        ticks = ticks.checked_add(value).ok_or("CPU overflow")?;
    }
    Ok(ticks)
}

fn kib(data: &str, key: &str) -> Option<u64> {
    let mut words = data
        .lines()
        .find_map(|line| line.strip_prefix(key))?
        .split_ascii_whitespace();
    let amount = words.next()?.parse().ok()?;
    (words.next()? == "kB" && words.next().is_none()).then_some(amount)
}

pub(super) fn memory(process: OwnedPid) -> Result<(u64, u64, u64)> {
    let status = fs::read_to_string(format!("/proc/{}/status", process.pid))?;
    let maps = fs::read_to_string(format!("/proc/{}/smaps_rollup", process.pid))?;
    if linux::identity(process.pid) != Some(process) {
        return Err("memory sample outlived worker".into());
    }
    Ok((
        kib(&status, "VmRSS:").ok_or("missing RSS")?,
        kib(&status, "VmHWM:").ok_or("missing peak RSS")?,
        kib(&maps, "Pss:").ok_or("missing PSS")?,
    ))
}

async fn bulk(stream: &mut TcpStream, marker: u8, processes: &[OwnedPid]) -> Result<Value> {
    let mut block = vec![0; CHUNK];
    let expected = vec![marker; CHUNK];
    let before = total_ticks(processes)?;
    let started = Instant::now();
    stream.write_u8(b'!').await?;
    for _ in 0..CHUNKS {
        stream.read_exact(&mut block).await?;
        if block != expected {
            return Err("wrong bulk receiver".into());
        }
    }
    let elapsed = started.elapsed();
    let cpu = total_ticks(processes)?
        .checked_sub(before)
        .ok_or("CPU counter reset")?;
    Ok(json!({"bytes": CHUNK * CHUNKS, "elapsed_ns": elapsed.as_nanos(), "cpu_ticks": cpu}))
}

async fn latency(mixed: u16, target: u16, marker: u8) -> Result<u128> {
    let started = Instant::now();
    let _stream = hit(mixed, target, marker).await?;
    Ok(started.elapsed().as_nanos())
}

pub(super) async fn paired(
    primary: &ManagedChild,
    helper: &ManagedChild,
    targets: &Targets,
) -> Result<Value> {
    let processes = [
        primary.identity().ok_or("primary")?,
        helper.identity().ok_or("helper")?,
    ];
    let mut pairs = Vec::new();
    for index in 0..30 {
        let native = latency(targets.mixed, targets.native, b'N');
        let bridge = latency(targets.mixed, targets.extra, b'R');
        let pair = if index % 2 == 0 {
            let n = native.await?;
            (n, bridge.await?)
        } else {
            let b = bridge.await?;
            (native.await?, b)
        };
        pairs.push(pair);
    }
    let mut native = hit(targets.mixed, targets.native, b'N').await?;
    let mut bridge = hit(targets.mixed, targets.extra, b'R').await?;
    let direct = bulk(&mut native, b'N', &processes).await?;
    let assisted = bulk(&mut bridge, b'R', &processes).await?;
    // SAFETY: sysconf takes a constant selector and no pointers.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz <= 0 {
        return Err("CPU frequency unavailable".into());
    }
    let (_, peak, pss) = memory(processes[0])?;
    let (_, helper_peak, helper_pss) = memory(processes[1])?;
    Ok(
        json!({"warm_pairs_ns": pairs, "native":direct,"assisted":assisted,"ticks_per_second":hz,
        "primary_peak_kib":peak,"primary_pss_kib":pss,"helper_peak_kib":helper_peak,"helper_pss_kib":helper_pss}),
    )
}

#[test]
fn sampling_rejects_reused_ids_and_wrong_units() {
    let stat = b"91 (a) b) S 1 2 3 4 5 6 7 8 9 10 91 32 0 0 0 0 0 0 4321";
    assert_eq!(cpu_ticks(stat, 4321), Some(123));
    assert_eq!(cpu_ticks(stat, 1234), None);
    assert_eq!(kib("VmRSS: 12 kB", "VmRSS:"), Some(12));
    assert_eq!(kib("VmRSS: 12", "VmRSS:"), None);
    assert_eq!(kib("VmRSS: 12 MB", "VmRSS:"), None);
}
