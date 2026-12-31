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

pub(crate) enum Capture {
    Pipe(oneshot::Receiver<ExitClass>),
    // The elevated process runs in the user's Windows session. No raw
    // descriptors or privileged log paths cross the service boundary.
    #[cfg(any(windows, test))]
    Service(Option<File>),
}

impl Capture {
    #[cfg(any(windows, test))]
    pub(crate) const fn service(file: Option<File>) -> Self {
        Self::Service(file)
    }

    #[cfg(any(windows, test))]
    pub(crate) async fn start_failed(self, code: Option<i32>) {
        if let Self::Service(file) = self {
            let event = if code.is_some() {
                "ERROR SERVICE_START_FAILED"
            } else {
                "ERROR SERVICE_HEALTH_FAILED"
            };
            service_event(file, event).await;
        }
    }

    pub(super) async fn report(self, code: Option<i32>, requested: bool) -> ExitClass {
        #[cfg(not(any(windows, test)))]
        let _ = (code, requested);
        #[cfg(any(windows, test))]
        if let Self::Service(file) = self {
            // Use only the exit status read from the original duplicated
            // process handle. A requested termination can also return 1.
            let (event, class) = match code {
                Some(0) | None => ("INFO SERVICE_STOPPED", ExitClass::Unknown),
                Some(_) if requested => ("INFO SERVICE_STOPPED", ExitClass::Unknown),
                Some(status) if status < 0 => {
                    ("ERROR SERVICE_EXCEPTION", ExitClass::ServiceException)
                }
                Some(_) => ("ERROR SERVICE_FAILURE", ExitClass::ServiceFailure),
            };
            service_event(file, event).await;
            return class;
        }
        self.finish().await
    }

    pub(crate) fn attach(command: &mut Command, file: Option<File>) -> Self {
        // Both writes share a single reader and file. Set the safe fallback
        // before allocating handles or starting the draining thread.
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let (send, receive) = oneshot::channel();
        let _attached = attach_pipe(command, file, send);
        Self::Pipe(receive)
    }

    pub(crate) async fn finish(self) -> ExitClass {
        // Another process could inherit a writer. Never wait indefinitely
        // for EOF or consult an earlier run's entries in a shared log file.
        let receiver = match self {
            Self::Pipe(receiver) => receiver,
            #[cfg(any(windows, test))]
            Self::Service(_) => return ExitClass::Unknown,
        };
        tokio::time::timeout(Duration::from_secs(1), receiver)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(ExitClass::Unknown)
    }
}

#[cfg(any(windows, test))]
async fn service_event(file: Option<File>, event: &'static str) {
    if let Some(mut sink) = file {
        let write = tokio::task::spawn_blocking(move || {
            write_event(&mut sink, OutputEvent::classify(event))
        });
        let _result = tokio::time::timeout(Duration::from_secs(1), write).await;
    }
}

fn write_event(file: &mut impl Write, event: OutputEvent) -> io::Result<()> {
    writeln!(
        file,
        "time=\"{}\" level={} msg=\"{}\"",
        chrono::Utc::now().to_rfc3339(),
        event.level(),
        event.code()
    )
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
            if write_event(file, OutputEvent::classify(&line)).is_err() {
                sink = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn service_diagnostics_only_use_this_handles_status_and_readiness() -> io::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let capture = || {
            file.as_file()
                .try_clone()
                .map(|handle| Capture::service(Some(handle)))
        };
        capture()?.start_failed(None).await;
        capture()?.start_failed(Some(1)).await;
        assert_eq!(
            capture()?.report(Some(-1), false).await,
            ExitClass::ServiceException
        );
        assert_eq!(
            capture()?.report(Some(1), false).await,
            ExitClass::ServiceFailure
        );
        assert_eq!(capture()?.report(Some(1), true).await, ExitClass::Unknown);
        let text = std::fs::read_to_string(file.path())?;
        assert_eq!(
            text.lines()
                .map(|line| OutputEvent::from_log(line).code())
                .collect::<Vec<_>>(),
            [
                "SERVICE_HEALTH_FAILED",
                "SERVICE_START_FAILED",
                "SERVICE_EXCEPTION",
                "SERVICE_FAILURE",
                "SERVICE_STOPPED"
            ]
        );
        Ok(())
    }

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
