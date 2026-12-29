//! Measure actual CONNECT writes even while the caller blocks its executor.
use std::{
    future::Future,
    io,
    sync::mpsc,
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, task::JoinSet, time::MissedTickBehavior};

const PERIOD: Duration = Duration::from_millis(20);
type Sent = Box<dyn FnOnce() + Send>;

fn coverage(start: Instant, end: Instant, writes: &[Instant]) -> io::Result<()> {
    if end - start < PERIOD {
        return Ok(());
    }
    let mut right = start + PERIOD;
    loop {
        let left = right - PERIOD;
        let next = writes.partition_point(|&at| at < left);
        if writes.get(next).is_none_or(|&at| at >= right) {
            return Err(io::Error::other(format!(
                "no CONNECT in 20 ms window at +{} ms",
                (left - start).as_millis()
            )));
        }
        if right == end {
            return Ok(());
        }
        // Also check the last 20 ms when the operation ends between ticks.
        right = (right + PERIOD).min(end);
    }
}

pub(in crate::kernel) async fn requests_during<T, F>(
    operation: impl Future<Output = T>,
    request: impl Fn(Sent) -> F + Send + 'static,
) -> io::Result<(T, usize)>
where
    F: Future<Output = io::Result<()>> + Send + 'static,
{
    let (notify, opened) = oneshot::channel();
    let (begin, started) = oneshot::channel::<Instant>();
    let (finish, mut stopped) = oneshot::channel::<Instant>();
    let sampler = tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async move {
                let (timestamps, writes) = mpsc::channel();
                let mut requests = JoinSet::new();
                let mut ready = Some(notify);
                let mut launch = || {
                    let first = ready.take();
                    let sent = timestamps.clone();
                    requests.spawn(request(Box::new(move || {
                        let _ = sent.send(Instant::now());
                        if let Some(signal) = first {
                            let _ = signal.send(());
                        }
                    })));
                };
                launch();
                let mut window = None;
                if let Ok(start) = started.await {
                    // Aim for the middle of each slot. A missed slot cannot be
                    // repaired by a burst of requests after a stall.
                    let mut ticks = tokio::time::interval_at((start + PERIOD / 2).into(), PERIOD);
                    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
                    loop {
                        tokio::select! {
                            biased;
                            stop = &mut stopped => {
                                if let Ok(end) = stop {
                                    window = Some((start, end));
                                    launch();
                                }
                                break;
                            }
                            _ = ticks.tick() => launch(),
                        }
                    }
                }
                let count = requests.len();
                let mut outcome = Ok(());
                while let Some(reply) = requests.join_next().await {
                    if outcome.is_ok() {
                        outcome = reply.map_err(io::Error::other).flatten();
                    }
                }
                outcome?;
                let (start, end) = window.ok_or_else(|| io::Error::other("no sampling window"))?;
                let mut actual: Vec<_> = writes.try_iter().collect();
                actual.sort_unstable();
                if actual.len() != count || actual[0] > start || actual[count - 1] < end {
                    return Err(io::Error::other("missing CONNECT write"));
                }
                coverage(start, end, &actual)?;
                Ok::<_, io::Error>(count)
            })
    });
    if opened.await.is_err() {
        drop(begin);
        sampler.await??;
        return Err(io::Error::other("initial CONNECT not sent"));
    }
    let _ = begin.send(Instant::now());
    let result = operation.await;
    let _ = finish.send(Instant::now());
    Ok((result, sampler.await??))
}

#[test]
fn rejects_late_bursts_and_missing_final_slots() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let check = |ms: [u64; 4]| coverage(start, at(60), &ms.map(at));
    assert!(check([10, 30, 50, 61]).is_ok());
    assert!(check([10, 40, 41, 61]).is_err());
    assert!(check([10, 30, 60, 61]).is_err());
    assert!(check([60, 61, 62, 63]).is_err());
    assert!(coverage(start, at(59), &[at(10), at(30), at(59)]).is_err());
}

#[tokio::test]
async fn immediate_operation_observes_the_opening_write_before_polling() -> io::Result<()> {
    use std::io::Read as _;
    use tokio::io::AsyncWriteExt as _;

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let request = move |sent: Sent| async move {
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        stream.write_all(b"CONNECT").await?;
        sent();
        Ok(())
    };
    let operation = async {
        let (mut peer, _) = listener.accept()?;
        peer.set_read_timeout(Some(Duration::from_secs(1)))?;
        let mut bytes = [0; 7];
        peer.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"CONNECT");
        io::Result::Ok(())
    };
    let (result, count) = requests_during(operation, request).await?;
    result?;
    assert!(count >= 2);
    Ok(())
}

#[tokio::test]
async fn synchronous_operation_sees_an_outage_without_yielding() {
    let (outage, down) = mpsc::channel();
    let (attempt, seen) = mpsc::channel();
    let request = move |sent: Sent| {
        let failed = down.try_recv().is_ok();
        let response = attempt.clone();
        async move {
            if failed {
                response.send(()).unwrap();
                return Err(io::ErrorKind::ConnectionRefused.into());
            }
            sent();
            Ok(())
        }
    };
    let operation = async move {
        outage.send(()).unwrap();
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
    };
    let error = requests_during(operation, request).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
}

#[tokio::test]
async fn failed_opening_write_does_not_start_the_operation() {
    let started = std::cell::Cell::new(false);
    let error = requests_during(async { started.set(true) }, |_sent| async {
        Err(io::ErrorKind::BrokenPipe.into())
    })
    .await
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(!started.get());
}

#[tokio::test]
async fn awaits_overlapping_replies_even_after_a_late_failure() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let launches = AtomicUsize::new(0);
    let finished = Arc::new(AtomicUsize::new(0));
    let replies = Arc::clone(&finished);
    let request = move |sent: Sent| {
        let opening = launches.fetch_add(1, Ordering::SeqCst) == 0;
        let completed = Arc::clone(&replies);
        async move {
            sent();
            if opening {
                tokio::time::sleep(Duration::from_millis(50)).await;
                completed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            } else {
                Err(io::ErrorKind::ConnectionReset.into())
            }
        }
    };
    let error = requests_during(async {}, request).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    assert_eq!(finished.load(Ordering::SeqCst), 1);
}
