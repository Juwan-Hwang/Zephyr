// Test-only observations of the mandatory first rule in a federated profile.
use super::{lock, Duration, Instant, Result, Targets, TcpStream, LOCAL};
use crate::kernel::{control::ready, supervisor::PrimaryPeer};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UdpSocket,
    time::sleep,
};
use zephyr_kernel::ClashRequest;

const A: &[u8] = b"\x13\x01\x01\0\0\x01\0\0\0\0\0\0\x04test\x07invalid\0\0\x01\0\x01";
const AAAA: &[u8] = b"\x13\x02\x01\0\0\x01\0\0\0\0\0\0\x04test\x07invalid\0\0\x1c\0\x01";
const STUN: &[u8] = b"\0\x01\0\0\x21\x12\xa4\x42test-binding";

pub(super) struct Audit {
    peer: PrimaryPeer,
    receivers: Vec<std::net::UdpSocket>,
    packets: Vec<Vec<u8>>,
    clients: std::sync::Mutex<Vec<UdpSocket>>,
}

fn packet(destination: SocketAddr, body: &[u8]) -> Vec<u8> {
    let mut wire = vec![0, 0, 0];
    match destination.ip() {
        IpAddr::V4(ip) => {
            wire.push(1);
            wire.extend(ip.octets());
        }
        IpAddr::V6(ip) => {
            wire.push(4);
            wire.extend(ip.octets());
        }
    }
    wire.extend(destination.port().to_be_bytes());
    wire.extend(body);
    wire
}

async fn associate(mixed: u16) -> Result<TcpStream> {
    let mut stream = TcpStream::connect((LOCAL, mixed)).await?;
    stream.write_all(&[5, 1, 0]).await?;
    assert_eq!(stream.read_u16().await?, 0x0500);
    stream.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    assert_eq!(stream.read_u32().await?, 0x0500_0001);
    assert_eq!(stream.read_u32().await?, u32::from(LOCAL));
    assert_eq!(stream.read_u16().await?, mixed);
    Ok(stream)
}

// The process monitor can briefly hold PrimaryPeer's nonblocking lock.
// Keep the original read budget and never retry a malformed response.
async fn read_rules<T, F: std::future::Future<Output = Option<T>>>(
    mut read: impl FnMut(Instant) -> F,
) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(2);
    for delay in [0, 5, 10, 20] {
        if delay != 0 {
            sleep(Duration::from_millis(delay)).await;
        }
        if Instant::now() >= deadline {
            break;
        }
        if let Some(value) = read(deadline).await {
            return Ok(value);
        }
    }
    Err("primary rules unavailable during the audit".into())
}

#[tokio::test]
async fn rule_observation_retries_only_unavailable_reads_with_one_deadline() -> Result {
    let mut deadlines = Vec::new();
    let value = read_rules(|deadline| {
        deadlines.push(deadline);
        std::future::ready((deadlines.len() == 2).then_some(7))
    })
    .await?;
    assert_eq!(value, 7);
    deadlines.dedup();
    assert_eq!(deadlines.len(), 1);
    let mut attempts = 0;
    let result = read_rules(|_| {
        attempts += 1;
        std::future::ready(None::<u64>)
    })
    .await;
    assert!(result.is_err());
    assert_eq!(attempts, 4);
    Ok(())
}

impl Audit {
    pub(super) async fn new(peer: PrimaryPeer, targets: &Targets) -> Result<Self> {
        let mut sinks = Vec::new();
        let mut packets = Vec::new();
        for ip in [IpAddr::V4(LOCAL), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
            for (port, body) in [
                (targets.native, b"native".as_slice()),
                (targets.extra, STUN),
                (targets.dns, A),
            ] {
                let destination = SocketAddr::new(ip, port);
                sinks.push((UdpSocket::bind(destination).await?, body));
                packets.push(packet(destination, body));
            }
            packets.push(packet(SocketAddr::new(ip, targets.dns), AAAA));
        }
        let mut receivers = Vec::new();
        // Reserve all ports before opening ephemeral clients. Deliberately
        // bypass the proxy once per sink before the protected window.
        for (receiver, body) in sinks {
            let destination = receiver.local_addr()?;
            let direct = UdpSocket::bind((destination.ip(), 0)).await?;
            assert_eq!(direct.send_to(body, destination).await?, body.len());
            let mut buffer = [0; 128];
            let (size, from) = receiver.recv_from(&mut buffer).await?;
            assert_eq!(from, direct.local_addr()?);
            assert_eq!(&buffer[..size], body);
            receivers.push(receiver.into_std()?);
        }
        Ok(Self {
            peer,
            receivers,
            packets,
            clients: std::sync::Mutex::default(),
        })
    }

    async fn rejections(&self, targets: &Targets) -> Result<u64> {
        let request = ClashRequest::rules();
        let bytes = read_rules(|deadline| {
            ready::read_primary(
                &self.peer,
                targets.control,
                &targets.secret,
                &request,
                64 * 1024,
                deadline,
                || self.peer.current(),
            )
        })
        .await?;
        let view: serde_json::Value = serde_json::from_slice(&bytes)?;
        let rule = &view["rules"][0];
        assert_eq!(rule["type"], "Network");
        assert_eq!(rule["payload"], "udp");
        assert_eq!(rule["proxy"], "REJECT");
        assert_eq!(rule["extra"]["disabled"], false);
        rule["extra"]["hitCount"]
            .as_u64()
            .ok_or_else(|| "missing rejection count".into())
    }

    pub(super) async fn check(&self, targets: &Targets) -> Result {
        let _association = associate(targets.mixed).await?;
        let expected = self.rejections(targets).await? + 8;
        // Distinct live source ports force a fresh rule decision per datagram.
        for wire in &self.packets {
            let client = UdpSocket::bind((LOCAL, 0)).await?;
            assert_eq!(
                client.send_to(wire, (LOCAL, targets.mixed)).await?,
                wire.len()
            );
            lock(&self.clients).push(client);
        }
        loop {
            let hits = self.rejections(targets).await?;
            if hits >= expected {
                assert_eq!(hits, expected);
                return self.assert_quiet();
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    pub(super) fn assert_quiet(&self) -> Result {
        for receiver in &self.receivers {
            match receiver.recv_from(&mut [0; 1]) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
                Ok(_) => return Err(format!("unexpected UDP at {}", receiver.local_addr()?).into()),
            }
        }
        Ok(())
    }
}
