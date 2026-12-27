//! Raw kernel bytes never reach a file, an IPC error or an event. Drain the
//! pipe even when the sink fails, so a full disk cannot stall the child.
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read as _, Write},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::sync::oneshot;
use zephyr_kernel::{exit::OutputEvent, ExitClass, Kernel};

pub(crate) struct Capture(oneshot::Receiver<ExitClass>);

impl Capture {
    #[cfg(windows)]
    pub(crate) fn empty() -> Self {
        let (send, receive) = oneshot::channel();
        let _ = send.send(ExitClass::Unknown);
        Self(receive)
    }

    pub(crate) fn attach(command: &mut Command, file: Option<File>) -> Self {
        // Both writes share a single reader and file. Set the safe fallback
        // before allocating handles or starting the draining thread.
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let (send, receive) = oneshot::channel();
        let _attached = attach_pipe(command, file, send);
        Self(receive)
    }

    pub(crate) async fn finish(self) -> ExitClass {
        // Another process could inherit a writer. Never wait indefinitely
        // for EOF or consult an earlier run's entries in a shared log file.
        tokio::time::timeout(Duration::from_secs(1), self.0)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(ExitClass::Unknown)
    }
}

fn attach_pipe(
    command: &mut Command,
    file: Option<File>,
    send: oneshot::Sender<ExitClass>,
) -> io::Result<()> {
    let (reader, writer) = io::pipe()?;
    let stderr = writer.try_clone()?;
    std::thread::Builder::new()
        .name("kernel-output".to_owned())
        .spawn(move || {
            let class = drain(BufReader::new(reader), file).unwrap_or(ExitClass::Unknown);
            let _ = send.send(class);
        })?;
    command.stdout(writer).stderr(stderr);
    Ok(())
}

pub(super) fn drain(
    mut input: impl BufRead,
    mut sink: Option<impl Write>,
) -> io::Result<ExitClass> {
    const LIMIT: u64 = 16 * 1024;
    let mut class = ExitClass::Unknown;
    let mut bytes = Vec::new();
    let kernel = Kernel::default();
    loop {
        bytes.clear();
        if input.by_ref().take(LIMIT).read_until(b'\n', &mut bytes)? == 0 {
            return Ok(class);
        }
        if !bytes.ends_with(b"\n") {
            input.skip_until(b'\n')?;
        }
        let line = String::from_utf8_lossy(&bytes);
        if kernel.classify_exit(&line) == ExitClass::CacheLocked {
            class = ExitClass::CacheLocked;
        }
        if let Some(file) = &mut sink {
            let event = OutputEvent::classify(&line);
            if writeln!(
                file,
                "time=\"{}\" level={} msg=\"{}\"",
                chrono::Utc::now().to_rfc3339(),
                event.level(),
                event.code()
            )
            .is_err()
            {
                sink = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_bounded_and_never_echoes_kernel_bytes() -> io::Result<()> {
        let mut source = b"level=error [DNS] secret=https://token.invalid\r\n".to_vec();
        source.extend(std::iter::repeat_n(0xff, 1024 * 1024));
        source.extend_from_slice(b"password=secret\nWARN cache.db database is locked: token");
        let mut saved = Vec::new();
        assert_eq!(
            drain(source.as_slice(), Some(&mut saved))?,
            ExitClass::CacheLocked
        );
        let text = std::str::from_utf8(&saved).map_err(io::Error::other)?;
        assert!(text.len() < 512);
        let entries = text
            .lines()
            .filter_map(|line| line.split_once(" level=").map(|(_, event)| event))
            .collect::<Vec<_>>();
        assert_eq!(
            entries,
            [
                "error msg=\"DNS\"",
                "info msg=\"KERNEL_OUTPUT\"",
                "warning msg=\"CACHE_BUSY\""
            ]
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn both_descriptors_are_filtered_and_cache_evidence_is_per_launch() -> io::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        for (script, expected) in [
            (
                "echo 'ERROR secret cache.db'; echo 'WARN [TCP] password' >&2",
                ExitClass::CacheLocked,
            ),
            ("echo 'secret ordinary failure' >&2", ExitClass::Unknown),
        ] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            let capture = Capture::attach(
                &mut command,
                Some(File::options().append(true).open(file.path())?),
            );
            assert!(command.status()?.success());
            drop(command);
            assert_eq!(capture.finish().await, expected);
        }
        let text = std::fs::read_to_string(file.path())?;
        assert_eq!(text.lines().count(), 3);
        assert!(text.contains("TCP") && !text.contains("secret") && !text.contains("password"));
        Ok(())
    }
}
