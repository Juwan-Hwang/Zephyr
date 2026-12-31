//! A child of the stock Apple wildcard. Never reload the main ruleset, flush
//! other states or disable PF globally. Keep the enable reference across EOF.
use super::ErrorCode;

const GROUP: u32 = 39_281_734;
const BLOCK: &str = "zephyr-v11-block";

fn unit(name: &str) -> Option<u32> {
    let n = name.strip_prefix("utun")?.parse::<u32>().ok()?;
    (format!("utun{n}") == name).then_some(n)
}

fn rules(tun: Option<&str>) -> Result<String, ErrorCode> {
    let device = match tun {
        Some(name) => {
            unit(name).ok_or(ErrorCode::PolicyDenied)?;
            format!("pass out quick on {name} all no state label \"zephyr-v11-tun\"\n")
        }
        None => String::new(),
    };
    Ok(format!("pass out quick on lo0 all no state label \"zephyr-v11-local\"\n\
        {device}pass out quick proto tcp all user 0 group {GROUP} flags any no state label \"zephyr-v11-tcp\"\n\
        pass out quick proto udp all user 0 group {GROUP} no state label \"zephyr-v11-udp\"\n\
        pass out quick inet proto udp from any port 68 to 255.255.255.255 port 67 no state label \"zephyr-v11-dhcp\"\n\
        pass out quick inet proto udp from any port 68 to any port 67 user 0 no state label \"zephyr-v11-renew\"\n\
        pass out quick inet6 proto udp from any port 546 to ff02::1:2 port 547 no state label \"zephyr-v11-dhcp6\"\n\
        pass out quick inet6 proto ipv6-icmp all icmp6-type {{ routersol, neighbrsol, neighbradv }} no state label \"zephyr-v11-nd\"\n\
        block drop out quick all label \"{BLOCK}\"\n"))
}

fn owned(list: &str) -> bool {
    list.lines().last().is_some_and(|line| {
        (line.starts_with("block drop out quick all") || line.starts_with("block out quick all"))
            && line.contains(BLOCK)
    }) && list
        .lines()
        .all(|line| line.contains("label \"zephyr-v11-"))
}

fn token(output: &str) -> Option<u64> {
    output.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim() != "Token" {
            return None;
        }
        value.trim().parse().ok()
    })
}

#[cfg(target_os = "macos")]
pub(super) use host::{control, Launch};

#[cfg(target_os = "macos")]
mod host {
    use super::{owned, rules, unit, ErrorCode, GROUP};
    use crate::protocol::GuardAction;
    use std::{
        collections::BTreeSet,
        fs,
        io::Write as _,
        os::unix::process::CommandExt as _,
        process::{Command, Stdio},
        sync::Mutex,
    };

    type Result<T> = std::result::Result<T, ErrorCode>;
    const ANCHOR: &str = "com.apple/000.zephyr";
    const TOKEN: &str = "/private/var/run/zephyr-pf.token";
    static LOCK: Mutex<()> = Mutex::new(());
    static EXPECTED: Mutex<Option<String>> = Mutex::new(None);

    fn internal(_: std::io::Error) -> ErrorCode {
        ErrorCode::Internal
    }

    fn pf(args: &[&str], input: Option<&str>) -> Result<String> {
        let mut child = Command::new("/sbin/pfctl")
            .env_clear()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(internal)?;
        let sent = child
            .stdin
            .take()
            .ok_or(ErrorCode::Internal)?
            .write_all(input.unwrap_or_default().as_bytes());
        let output = child.wait_with_output().map_err(internal)?;
        if !output.status.success() || sent.is_err() {
            return Err(ErrorCode::PolicyDenied);
        }
        let mut bytes = output.stdout;
        if args == ["-E"] {
            bytes.push(b'\n');
            bytes.extend(output.stderr);
        }
        String::from_utf8(bytes).map_err(|_text| ErrorCode::Internal)
    }

    fn anchor() -> Result<bool> {
        let text = pf(&["-a", ANCHOR, "-sr"], None)?;
        if text.trim().is_empty() {
            return Ok(false);
        }
        owned(&text).then_some(true).ok_or(ErrorCode::PolicyDenied)
    }

    fn reachable() -> Result<()> {
        let main = pf(&["-sr"], None)?;
        if main.trim() != "anchor \"com.apple/*\" all" {
            return Err(ErrorCode::PolicyDenied);
        }
        Ok(())
    }

    fn verify() -> Result<bool> {
        reachable()?;
        let text = pf(&["-a", ANCHOR, "-sr"], None)?;
        if !owned(&text)
            || EXPECTED
                .lock()
                .map_err(|_lock| ErrorCode::Internal)?
                .as_ref()
                != Some(&text)
            || !pf(&["-si"], None)?.contains("Status: Enabled")
            || !pf(&["-ss"], None)?.trim().is_empty()
        {
            return Err(ErrorCode::PolicyDenied);
        }
        Ok(true)
    }

    fn replace(device: Option<&str>) -> Result<bool> {
        reachable()?;
        anchor()?;
        pf(&["-a", ANCHOR, "-f", "-"], Some(&rules(device)?))?;
        if !std::path::Path::new(TOKEN).try_exists().map_err(internal)? {
            let output = pf(&["-E"], None)?;
            let token = super::token(&output).ok_or(ErrorCode::Internal)?;
            let mut file = fs::File::create_new(TOKEN).map_err(internal)?;
            write!(file, "{token}").map_err(internal)?;
            file.sync_all().map_err(internal)?;
        }
        let text = pf(&["-a", ANCHOR, "-sr"], None)?;
        if !owned(&text) || text.contains("zephyr-v11-tun") != device.is_some() {
            return Err(ErrorCode::PolicyDenied);
        }
        *EXPECTED.lock().map_err(|_lock| ErrorCode::Internal)? = Some(text);
        verify()
    }

    fn release() -> Result<bool> {
        if anchor()? {
            pf(&["-a", ANCHOR, "-F", "rules"], None)?;
        }
        if anchor()? {
            return Err(ErrorCode::Internal);
        }
        if std::path::Path::new(TOKEN).try_exists().map_err(internal)? {
            let token = fs::read_to_string(TOKEN)
                .map_err(internal)?
                .parse::<u64>()
                .map_err(|_number| ErrorCode::Internal)?;
            pf(&["-X", &token.to_string()], None)?;
            fs::remove_file(TOKEN).map_err(internal)?;
        }
        *EXPECTED.lock().map_err(|_lock| ErrorCode::Internal)? = None;
        Ok(false)
    }

    fn tunnels() -> Result<BTreeSet<String>> {
        let out = Command::new("/sbin/ifconfig")
            .env_clear()
            .arg("-l")
            .output()
            .map_err(internal)?;
        if !out.status.success() {
            return Err(ErrorCode::Internal);
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .split_ascii_whitespace()
            .filter(|name| unit(name).is_some())
            .map(str::to_owned)
            .collect())
    }

    pub struct Launch {
        before: BTreeSet<String>,
        attached: Mutex<Option<String>>,
    }
    impl Launch {
        pub fn prepare(command: &mut Command) -> Result<Option<Self>> {
            let _lock = LOCK.lock().map_err(|_lock| ErrorCode::Internal)?;
            if cfg!(test) {
                return Ok(None);
            }
            if std::path::Path::new(TOKEN).try_exists().map_err(internal)? {
                replace(None)?;
            }
            // Restoring protection in place needs the original device set and
            // a process-specific group even when PF was off at launch.
            command.gid(GROUP);
            Ok(Some(Self {
                before: tunnels()?,
                attached: Mutex::new(None),
            }))
        }
    }
    impl Drop for Launch {
        fn drop(&mut self) {
            if let Ok(_lock) = LOCK.lock() {
                if std::path::Path::new(TOKEN).exists() && matches!(anchor(), Ok(true)) {
                    let _closed = replace(None);
                }
            }
        }
    }

    pub fn control(action: GuardAction, active: Option<&Launch>) -> Result<bool> {
        let _lock = LOCK.lock().map_err(|_lock| ErrorCode::Internal)?;
        match action {
            GuardAction::Arm => match active {
                Some(run) => replace(
                    run.attached
                        .lock()
                        .map_err(|_lock| ErrorCode::Internal)?
                        .as_deref(),
                ),
                None => replace(None),
            },
            GuardAction::Verify => verify(),
            GuardAction::Release => {
                if let Some(run) = active {
                    *run.attached.lock().map_err(|_lock| ErrorCode::Internal)? = None;
                }
                release()
            }
            GuardAction::Attach { index } => {
                if !anchor()? {
                    return Ok(false);
                }
                let run = active.ok_or(ErrorCode::PolicyDenied)?;
                let current = tunnels()?;
                let mut added = current.difference(&run.before);
                let device = added.next().ok_or(ErrorCode::PolicyDenied)?;
                if added.next().is_some()
                    || crate::darwin::peer::device_index(device) != Some(index)
                {
                    return Err(ErrorCode::PolicyDenied);
                }
                let mut attached = run.attached.lock().map_err(|_lock| ErrorCode::Internal)?;
                if attached.as_ref() == Some(device) {
                    return verify();
                }
                replace(Some(device))?;
                *attached = Some(device.clone());
                drop(attached);
                Ok(true)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn enable_token_is_numeric_and_not_a_diagnostic() {
        assert_eq!(token("pf enabled\nToken : 123\n"), Some(123));
        assert_eq!(token("Token: 456"), Some(456));
        assert_eq!(token("warning: 123\nToken: 12 -d"), None);
    }

    #[test]
    fn dhcp_does_not_grant_unicast_to_ordinary_sockets() -> Result<(), ErrorCode> {
        for tun in [None, Some("utun1")] {
            let policy = rules(tun)?;
            assert!(owned(&policy));
            assert!(policy.contains("port 68 to 255.255.255.255 port 67 no state"));
            assert!(policy.contains("port 546 to ff02::1:2 port 547 no state"));
            assert!(policy.contains("port 68 to any port 67 user 0 no state"));
            assert_eq!(policy.matches("port 68 to any").count(), 1);
        }
        Ok(())
    }

    #[test]
    fn never_accept_a_root_wide_or_caller_supplied_exception() -> Result<(), ErrorCode> {
        let closed = rules(None)?;
        assert!(owned(&closed));
        assert!(!closed.contains("utun"));
        assert_eq!(closed.matches("user 0 group ").count(), 2);
        assert!(!owned(&format!("{closed}pass out all")));
        for invalid in ["en0", "utun*", "utun01", "utun1\npass all"] {
            assert!(rules(Some(invalid)).is_err());
        }
        let attached = rules(Some("utun12"))?;
        assert!(owned(&attached) && attached.contains("on utun12 all no state"));
        Ok(())
    }
}
