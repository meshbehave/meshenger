//! One TCP connection to a Meshtastic stream API (a node, or phoneapi-proxy).
//!
//! A single task owns the socket. Dropping the [`Link`] ends that task, which closes the socket,
//! so nothing outlives the connection (the `meshtastic` crate's `StreamApi` leaks a heartbeat task
//! per connection).

use std::io;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use meshtastic::protobufs::{self, to_radio, FromRadio, ToRadio};
use meshtastic::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{interval_at, sleep_until, timeout, Instant, MissedTickBehavior};

const START1: u8 = 0x94;
const START2: u8 = 0xc3;
const HEADER_LEN: usize = 4;
pub const MAX_PAYLOAD: usize = 512;

/// How often a link pings the node. Well under the proxy's 15 minute idle kick.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(30);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
pub const TO_RADIO_CAPACITY: usize = 64;
pub const FROM_RADIO_CAPACITY: usize = 1024;

/// Nonce 1 makes the firmware broadcast NodeInfo on RF, so it is never used.
const NONCE_RF_BROADCAST: u32 = 1;

pub struct Link {
    pub to_radio: mpsc::Sender<ToRadio>,
    pub from_radio: mpsc::Receiver<FromRadio>,
    pub opened_at: std::time::Instant,
    /// Unix seconds of the last bytes read from the socket; set to the open time at first.
    pub last_rx: Arc<AtomicI64>,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handshake {
    /// Send `want_config_id = n` right after connecting.
    WantConfig(u32),
    /// Send nothing. Write-only use through the proxy's read-write port.
    None,
}

/// Opens `addr`, performs `handshake`, and starts the socket task. With `read_idle` set, the
/// task ends the link when no bytes arrive for that long.
pub async fn open(
    addr: &str,
    handshake: Handshake,
    heartbeat_every: Duration,
    read_idle: Option<Duration>,
) -> io::Result<Link> {
    let stream = connect(addr).await?;
    start(
        stream,
        handshake,
        heartbeat_every,
        read_idle,
        HeartbeatNonce::new(),
        FROM_RADIO_CAPACITY,
    )
    .await
}

async fn connect(addr: &str) -> io::Result<TcpStream> {
    let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("connect to {addr} timed out"),
            )
        })??;
    stream.set_nodelay(true)?;
    Ok(stream)
}

async fn start(
    mut stream: TcpStream,
    handshake: Handshake,
    heartbeat_every: Duration,
    read_idle: Option<Duration>,
    nonce: HeartbeatNonce,
    from_capacity: usize,
) -> io::Result<Link> {
    if let Handshake::WantConfig(id) = handshake {
        let frame = encode_to_radio(&ToRadio {
            payload_variant: Some(to_radio::PayloadVariant::WantConfigId(id)),
        })?;
        timeout(WRITE_TIMEOUT, stream.write_all(&frame))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "handshake write timed out"))??;
    }

    let (to_tx, to_rx) = mpsc::channel(TO_RADIO_CAPACITY);
    let (from_tx, from_rx) = mpsc::channel(from_capacity);
    let last_rx = Arc::new(AtomicI64::new(unix_now()));
    tokio::spawn(run(
        stream,
        to_rx,
        from_tx,
        heartbeat_every,
        read_idle,
        Arc::clone(&last_rx),
        nonce,
    ));
    Ok(Link {
        to_radio: to_tx,
        from_radio: from_rx,
        opened_at: std::time::Instant::now(),
        last_rx,
    })
}

async fn run(
    stream: TcpStream,
    mut to_rx: mpsc::Receiver<ToRadio>,
    from_tx: mpsc::Sender<FromRadio>,
    heartbeat_every: Duration,
    read_idle: Option<Duration>,
    last_rx: Arc<AtomicI64>,
    mut nonce: HeartbeatNonce,
) {
    let (mut rd, mut wr) = stream.into_split();
    let mut deframer = Deframer::new();
    let mut buf = [0u8; 4096];
    let mut tick = interval_at(Instant::now() + heartbeat_every, heartbeat_every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut writes_open = true;
    // Without a limit the deadline is parked far away and the branch below never fires.
    let idle_for = read_idle.unwrap_or(Duration::from_secs(60 * 60 * 24 * 365));
    let mut idle_deadline = Instant::now() + idle_for;

    loop {
        tokio::select! {
            read = rd.read(&mut buf) => {
                let n = match read {
                    Ok(0) => { log::info!("link: peer closed"); return; }
                    Ok(n) => n,
                    Err(e) => { log::info!("link: read error: {e}"); return; }
                };
                last_rx.store(unix_now(), Ordering::Relaxed);
                idle_deadline = Instant::now() + idle_for;
                for frame in deframer.push(&buf[..n]) {
                    match FromRadio::decode(frame.as_slice()) {
                        Ok(msg) => match from_tx.try_send(msg) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                log::warn!("link: consumer too slow, closing link");
                                return;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => return,
                        },
                        Err(e) => log::debug!("link: skipping undecodable frame ({} bytes): {e}", frame.len()),
                    }
                }
            }
            _ = sleep_until(idle_deadline), if read_idle.is_some() => {
                log::warn!("link: no bytes received for {}s, closing link", idle_for.as_secs());
                return;
            }
            msg = to_rx.recv(), if writes_open => match msg {
                Some(msg) => {
                    if write(&mut wr, &msg).await.is_err() { return; }
                }
                None => writes_open = false,
            },
            _ = tick.tick() => {
                let hb = ToRadio {
                    payload_variant: Some(to_radio::PayloadVariant::Heartbeat(
                        protobufs::Heartbeat { nonce: nonce.next() },
                    )),
                };
                if write(&mut wr, &hb).await.is_err() { return; }
            }
            _ = from_tx.closed() => {
                // The Link was dropped. Flush what was already queued, then close the socket.
                while let Ok(msg) = to_rx.try_recv() {
                    if write(&mut wr, &msg).await.is_err() { break; }
                }
                return;
            }
        }
    }
}

async fn write<W: AsyncWriteExt + Unpin>(wr: &mut W, msg: &ToRadio) -> io::Result<()> {
    let frame = encode_to_radio(msg)?;
    match timeout(WRITE_TIMEOUT, wr.write_all(&frame)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            log::debug!("link: write error: {e}");
            Err(e)
        }
        Err(_) => {
            log::debug!("link: write timed out");
            Err(io::ErrorKind::TimedOut.into())
        }
    }
}

fn encode_to_radio(msg: &ToRadio) -> io::Result<Vec<u8>> {
    let payload = msg.encode_to_vec();
    if payload.len() > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("ToRadio is {} bytes, limit is {MAX_PAYLOAD}", payload.len()),
        ));
    }
    Ok(encode_frame(&payload))
}

/// Heartbeat nonces count up from 2 and skip 1 (and 0) when the counter wraps.
#[derive(Debug, Clone, Copy)]
struct HeartbeatNonce(u32);

impl HeartbeatNonce {
    fn new() -> Self {
        Self(2)
    }

    fn next(&mut self) -> u32 {
        let current = self.0;
        self.0 = match current.checked_add(1) {
            Some(n) if n > NONCE_RF_BROADCAST => n,
            _ => 2,
        };
        current
    }
}

pub fn encode_frame(payload: &[u8]) -> Vec<u8> {
    debug_assert!(payload.len() <= MAX_PAYLOAD);
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&[START1, START2]);
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Splits a byte stream into frames. Junk before a header and oversize headers are skipped,
/// so the stream resyncs on the next `0x94 0xc3`.
#[derive(Default)]
pub struct Deframer {
    buf: Vec<u8>,
}

impl Deframer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        loop {
            match self.buf.windows(2).position(|w| w == [START1, START2]) {
                Some(skip) => {
                    self.buf.drain(..skip);
                }
                None => {
                    let keep = usize::from(self.buf.last() == Some(&START1));
                    let drop = self.buf.len() - keep;
                    self.buf.drain(..drop);
                    break;
                }
            }
            if self.buf.len() < HEADER_LEN {
                break;
            }
            let len = usize::from(u16::from_be_bytes([self.buf[2], self.buf[3]]));
            if len > MAX_PAYLOAD {
                self.buf.drain(..2);
                continue;
            }
            if self.buf.len() < HEADER_LEN + len {
                break;
            }
            frames.push(self.buf[HEADER_LEN..HEADER_LEN + len].to_vec());
            self.buf.drain(..HEADER_LEN + len);
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobufs::from_radio::PayloadVariant as Fr;
    use tokio::net::TcpListener;

    const FAST: Duration = Duration::from_millis(100);

    fn collect(d: &mut Deframer, chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        chunks.iter().flat_map(|c| d.push(c)).collect()
    }

    fn my_info_frame(num: u32) -> Vec<u8> {
        let msg = FromRadio {
            id: 1,
            payload_variant: Some(Fr::MyInfo(protobufs::MyNodeInfo {
                my_node_num: num,
                ..Default::default()
            })),
        };
        encode_frame(&msg.encode_to_vec())
    }

    async fn listener() -> (TcpListener, String) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        (l, addr)
    }

    /// Reads whole ToRadio messages from a socket until `deadline` or EOF.
    async fn read_to_radio(s: &mut TcpStream, deadline: Duration) -> (Vec<ToRadio>, bool) {
        let mut d = Deframer::new();
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        let end = Instant::now() + deadline;
        loop {
            match tokio::time::timeout_at(end, s.read(&mut buf)).await {
                Err(_) => return (out, false),
                Ok(Ok(0)) | Ok(Err(_)) => return (out, true),
                Ok(Ok(n)) => {
                    for f in d.push(&buf[..n]) {
                        out.push(ToRadio::decode(f.as_slice()).unwrap());
                    }
                }
            }
        }
    }

    #[test]
    fn encode_then_deframe() {
        let mut d = Deframer::new();
        let frame = encode_frame(&[1, 2, 3]);
        assert_eq!(frame, vec![0x94, 0xc3, 0, 3, 1, 2, 3]);
        assert_eq!(collect(&mut d, &[&frame]), vec![vec![1, 2, 3]]);
    }

    #[test]
    fn back_to_back_frames_in_one_read() {
        let mut d = Deframer::new();
        let mut bytes = encode_frame(&[1]);
        bytes.extend(encode_frame(&[2, 2]));
        bytes.extend(encode_frame(&[]));
        assert_eq!(
            collect(&mut d, &[&bytes]),
            vec![vec![1], vec![2, 2], vec![]]
        );
    }

    #[test]
    fn frame_split_at_every_byte_boundary() {
        let frame = encode_frame(&[9, 8, 7, 6]);
        for cut in 0..=frame.len() {
            let mut d = Deframer::new();
            let got = collect(&mut d, &[&frame[..cut], &frame[cut..]]);
            assert_eq!(got, vec![vec![9, 8, 7, 6]], "cut at {cut}");
        }
    }

    #[test]
    fn one_byte_at_a_time() {
        let frame = encode_frame(&[5; 100]);
        let mut d = Deframer::new();
        let chunks: Vec<&[u8]> = frame.chunks(1).collect();
        assert_eq!(collect(&mut d, &chunks), vec![vec![5; 100]]);
    }

    #[test]
    fn junk_and_wake_bytes_are_dropped() {
        let mut d = Deframer::new();
        let mut bytes = vec![0xc3; 32];
        bytes.extend([0x00, 0x94, 0x01, 0xc3, 0x94, 0x94]);
        bytes.extend(encode_frame(&[4, 2]));
        assert_eq!(collect(&mut d, &[&bytes]), vec![vec![4, 2]]);
    }

    #[test]
    fn oversize_header_is_discarded_and_the_stream_resyncs() {
        let mut d = Deframer::new();
        let mut bytes = vec![0x94, 0xc3, 0x02, 0x01];
        bytes.extend(encode_frame(&[7]));
        assert_eq!(collect(&mut d, &[&bytes]), vec![vec![7]]);

        // An oversize header that hides a real header.
        let mut hidden = vec![0x94, 0xc3];
        hidden.extend(encode_frame(&[3, 3]));
        assert_eq!(collect(&mut d, &[&hidden]), vec![vec![3, 3]]);
    }

    #[test]
    fn length_512_is_accepted_and_513_is_not() {
        let mut d = Deframer::new();
        assert_eq!(
            collect(&mut d, &[&encode_frame(&[0xab; 512])]),
            vec![vec![0xab; 512]]
        );
        let mut bad = vec![0x94, 0xc3, 0x02, 0x01];
        bad.extend([0xab; 513]);
        bad.extend(encode_frame(&[1]));
        assert_eq!(collect(&mut d, &[&bad]), vec![vec![1]]);
    }

    #[test]
    fn buffer_stays_bounded_on_endless_junk() {
        let mut d = Deframer::new();
        for _ in 0..1000 {
            assert!(d.push(&[0xc3; 64]).is_empty());
        }
        assert!(d.buf.len() <= 1);
    }

    #[test]
    fn heartbeat_nonce_counts_from_2_and_never_hits_1_across_the_wrap() {
        let mut n = HeartbeatNonce::new();
        assert_eq!([n.next(), n.next(), n.next()], [2, 3, 4]);

        let mut n = HeartbeatNonce(u32::MAX - 1);
        let seen: Vec<u32> = (0..5).map(|_| n.next()).collect();
        assert_eq!(seen, vec![u32::MAX - 1, u32::MAX, 2, 3, 4]);
        assert!(!seen.contains(&NONCE_RF_BROADCAST));
    }

    #[tokio::test]
    async fn round_trip_with_handshake_ingest_and_send() {
        let (l, addr) = listener().await;
        let server = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let (got, _) = read_to_radio(&mut s, Duration::from_millis(300)).await;
            s.write_all(&my_info_frame(0xdead_beef)).await.unwrap();
            // Reply in two writes to cross a read boundary.
            let frame = my_info_frame(7);
            s.write_all(&frame[..3]).await.unwrap();
            s.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            s.write_all(&frame[3..]).await.unwrap();
            let (more, _) = read_to_radio(&mut s, Duration::from_millis(300)).await;
            (got, more)
        });

        let mut link = open(
            &addr,
            Handshake::WantConfig(42),
            Duration::from_secs(30),
            None,
        )
        .await
        .unwrap();
        let nums: Vec<u32> = {
            let mut v = Vec::new();
            for _ in 0..2 {
                match link.from_radio.recv().await.unwrap().payload_variant {
                    Some(Fr::MyInfo(i)) => v.push(i.my_node_num),
                    other => panic!("unexpected {other:?}"),
                }
            }
            v
        };
        assert_eq!(nums, vec![0xdead_beef, 7]);
        link.to_radio
            .send(ToRadio {
                payload_variant: Some(to_radio::PayloadVariant::Disconnect(true)),
            })
            .await
            .unwrap();

        let (first, second) = server.await.unwrap();
        assert_eq!(
            first[0].payload_variant,
            Some(to_radio::PayloadVariant::WantConfigId(42))
        );
        assert_eq!(
            second[0].payload_variant,
            Some(to_radio::PayloadVariant::Disconnect(true))
        );
    }

    #[tokio::test]
    async fn handshake_none_sends_nothing_and_undecodable_frames_are_skipped() {
        let (l, addr) = listener().await;
        let server = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            // A frame whose payload is not a valid FromRadio, then a good one.
            s.write_all(&encode_frame(&[0xff, 0xff, 0xff]))
                .await
                .unwrap();
            s.write_all(&my_info_frame(9)).await.unwrap();
            read_to_radio(&mut s, Duration::from_millis(300)).await.0
        });
        let mut link = open(&addr, Handshake::None, Duration::from_secs(30), None)
            .await
            .unwrap();
        match link.from_radio.recv().await.unwrap().payload_variant {
            Some(Fr::MyInfo(i)) => assert_eq!(i.my_node_num, 9),
            other => panic!("unexpected {other:?}"),
        }
        assert!(server.await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn heartbeats_use_counting_nonces() {
        let (l, addr) = listener().await;
        let _link = open(&addr, Handshake::None, FAST, None).await.unwrap();
        let (mut s, _) = l.accept().await.unwrap();
        let (got, _) = read_to_radio(&mut s, Duration::from_millis(550)).await;
        let nonces: Vec<u32> = got
            .into_iter()
            .map(|m| match m.payload_variant {
                Some(to_radio::PayloadVariant::Heartbeat(h)) => h.nonce,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert!(nonces.len() >= 3, "{nonces:?}");
        assert_eq!(&nonces[..3], &[2, 3, 4]);
    }

    #[tokio::test]
    async fn dropping_the_link_closes_the_socket_and_stops_all_traffic() {
        let (l, addr) = listener().await;
        let link = open(&addr, Handshake::None, FAST, None).await.unwrap();
        let (mut s, _) = l.accept().await.unwrap();
        let (before, closed) = read_to_radio(&mut s, Duration::from_millis(250)).await;
        assert!(
            !before.is_empty() && !closed,
            "heartbeats should flow while open"
        );

        drop(link);
        // EOF arrives, then nothing more within two heartbeat intervals.
        let (_, closed) = read_to_radio(&mut s, Duration::from_millis(1000)).await;
        assert!(closed, "server must see EOF after the Link is dropped");
        let mut buf = [0u8; 16];
        assert_eq!(s.read(&mut buf).await.unwrap_or(0), 0);
    }

    #[tokio::test]
    async fn a_full_from_radio_channel_closes_the_link() {
        let (l, addr) = listener().await;
        let stream = connect(&addr).await.unwrap();
        let link = start(
            stream,
            Handshake::None,
            Duration::from_secs(30),
            None,
            HeartbeatNonce::new(),
            2,
        )
        .await
        .unwrap();
        let (mut s, _) = l.accept().await.unwrap();
        for i in 0..6 {
            s.write_all(&my_info_frame(i)).await.unwrap();
        }
        let (_, closed) = read_to_radio(&mut s, Duration::from_secs(2)).await;
        assert!(closed, "link must close instead of blocking");
        drop(link);
    }

    #[tokio::test]
    async fn queued_writes_are_flushed_when_the_link_is_dropped() {
        let (l, addr) = listener().await;
        let link = open(&addr, Handshake::None, Duration::from_secs(30), None)
            .await
            .unwrap();
        let (mut s, _) = l.accept().await.unwrap();
        link.to_radio
            .send(ToRadio {
                payload_variant: Some(to_radio::PayloadVariant::Disconnect(true)),
            })
            .await
            .unwrap();
        drop(link);
        let (got, closed) = read_to_radio(&mut s, Duration::from_secs(2)).await;
        assert_eq!(got.len(), 1);
        assert!(closed);
    }

    #[tokio::test]
    async fn open_fails_fast_when_nothing_listens() {
        let (l, addr) = listener().await;
        drop(l);
        assert!(open(&addr, Handshake::None, FAST, None).await.is_err());
    }

    #[tokio::test]
    async fn a_silent_peer_ends_the_link_after_the_idle_timeout() {
        let (l, addr) = listener().await;
        let mut link = open(
            &addr,
            Handshake::None,
            Duration::from_secs(30),
            Some(Duration::from_millis(150)),
        )
        .await
        .unwrap();
        let (_s, _) = l.accept().await.unwrap();
        let started = Instant::now();
        assert!(timeout(Duration::from_secs(3), link.from_radio.recv())
            .await
            .expect("link must end by itself")
            .is_none());
        assert!(started.elapsed() >= Duration::from_millis(140));
    }

    #[tokio::test]
    async fn received_bytes_keep_the_link_and_stamp_last_rx() {
        let (l, addr) = listener().await;
        let mut link = open(
            &addr,
            Handshake::None,
            Duration::from_secs(30),
            Some(Duration::from_millis(300)),
        )
        .await
        .unwrap();
        link.last_rx.store(0, Ordering::Relaxed);
        let (mut s, _) = l.accept().await.unwrap();
        for num in 1..=4 {
            tokio::time::sleep(Duration::from_millis(120)).await;
            s.write_all(&my_info_frame(num)).await.unwrap();
            assert!(link.from_radio.recv().await.is_some());
        }
        assert!(link.last_rx.load(Ordering::Relaxed) > 0);
    }
}
