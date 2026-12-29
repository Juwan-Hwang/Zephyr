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

pub(in crate::kernel) async fn while_serving<T>(
    mixed: u16,
    stage: &str,
    operation: impl Future<Output = T>,
) -> io::Result<T> {
    // Every CONNECT has its own receiver. A reply on another connection
    // cannot satisfy the round trip, even if the operation finishes early.
    let request = move |sent| async move {
        super::prove_stream(super::open_stream(mixed, sent).await?).await
    };
    let (result, sent) = requests_during(Box::pin(operation), request)
        .await
        .map_err(|err| io::Error::new(err.kind(), format!("{stage}: {err}")))?;
    println!("PRIMARY_CONTINUITY {stage} requests={sent}");
    Ok(result)
}

async fn wait_for_payload(
    proxy: tokio::net::TcpListener,
) -> io::Result<(tokio::net::TcpStream, std::net::SocketAddrV4)> {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let mut stream = BufReader::new(proxy.accept().await?.0);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert!(stream.read_line(&mut headers).await? > 0);
    }
    let target: std::net::SocketAddrV4 = headers
        .split_ascii_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    assert!(target.ip().is_loopback());
    stream
        .get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\n\r\n")
        .await?;
    let mut initial = [0; 6];
    stream.read_exact(&mut initial).await?;
    assert_eq!(&initial, b"before");
    Ok((stream.into_inner(), target))
}

#[tokio::test]
async fn opening_marker_precedes_dial_and_reaches_receiver_before_operation() -> io::Result<()> {
    use tokio::io::AsyncWriteExt as _;

    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mixed = proxy.local_addr()?.port();
    let relay = async {
        let (mut upstream, target) = wait_for_payload(proxy).await?;
        let mut peer = tokio::net::TcpStream::connect(target).await?;
        peer.write_all(b"before").await?;
        tokio::io::copy_bidirectional(&mut upstream, &mut peer).await?;
        io::Result::Ok(())
    };
    let operation = async {
        let pair = super::preserved_stream(mixed).await?;
        let mut byte = [0];
        assert_eq!(
            pair.1.try_read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        super::prove_stream(pair).await
    };
    tokio::try_join!(relay, operation)?;
    Ok(())
}

#[tokio::test]
async fn closed_tunnel_is_not_a_receiver_timeout() -> io::Result<()> {
    use tokio::io::AsyncWriteExt as _;

    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mixed = proxy.local_addr()?.port();
    let close = async { wait_for_payload(proxy).await?.0.shutdown().await };
    let (closed, opening) = tokio::join!(close, super::preserved_stream(mixed));
    closed?;
    assert_eq!(opening.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    Ok(())
}

fn coverage(start: Instant, end: Instant, observed: &[Instant]) -> io::Result<()> {
    // Discard both bookends even if the clock gives the opening write and
    // the beginning of the operation the same timestamp.
    let [opening, writes @ .., closing] = observed else {
        return Err(io::Error::other("missing CONNECT write"));
    };
    if *opening > start || *closing < end {
        return Err(io::Error::other("missing CONNECT write"));
    }
    if end - start < PERIOD {
        return Ok(());
    }
    let mut right = start + PERIOD;
    loop {
        let left = right - PERIOD;
        let next = writes.partition_point(|&at| at < left);
        if writes.get(next).is_none_or(|&at| at >= right) {
            return Err(io::Error::other(format!(
                "no CONNECT in 20 ms window at +{} ns (duration {} ns, writes before/after {}/{})",
                (left - start).as_nanos(),
                (end - start).as_nanos(),
                next,
                writes.len() - next,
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
                    // Stagger two probes per slot. A single midpoint probe has
                    // no scheduling margin for the final, overlapping window.
                    let mut ticks = tokio::time::interval_at(start.into(), PERIOD / 2);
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
                if actual.len() != count {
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
    let check = |[a, b, c, d]: [u64; 4]| coverage(start, at(60), &[0, a, b, c, d, 62].map(at));
    assert!(check([10, 30, 50, 61]).is_ok());
    assert!(check([10, 40, 41, 61]).is_err());
    assert!(check([10, 30, 60, 61]).is_err());
    assert!(check([60, 61, 62, 63]).is_err());
    assert!(coverage(start, at(59), &[start, at(10), at(30), at(59)]).is_err());
}

#[test]
fn bookends_cannot_cover_the_first_slot_or_a_fractional_tail() {
    let start = Instant::now();
    let end = start + PERIOD;
    let late = end + Duration::from_micros(500);
    assert!(coverage(start, end, &[start, end]).is_err());
    assert!(coverage(start, end, &[start, end, late]).is_err());
    let early = start + Duration::from_micros(499);
    let error = coverage(start, late, &[start, early, late]).unwrap_err();
    assert!(error.to_string().contains("+500000 ns"));
    assert!(coverage(start, late, &[start, early, end, late]).is_ok());
    assert!(coverage(start, late, &[early, end, late]).is_err());
    assert!(coverage(start, late, &[start, early, end]).is_err());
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
