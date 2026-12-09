//! Bot against fake Meshtastic stream servers on localhost.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meshtastic::packet::PacketDestination;
use meshtastic::protobufs::{self, from_radio, to_radio, FromRadio, ToRadio};
use meshtastic::types::{MeshChannel, NodeId};
use meshtastic::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

use super::outgoing::{OutgoingKind, OutgoingMeshMessage};
use super::tests::test_config;
use super::*;
use crate::config::Config;
use crate::link::{encode_frame, Deframer};

pub(super) const NODE_NUM: u32 = 0xaaaa_0001;

#[derive(Debug, Clone)]
#[allow(dead_code)] // `at` is read by the split tests
pub(super) struct Received {
    pub conn: usize,
    pub msg: ToRadio,
    pub at: Instant,
}

/// A fake node or proxy. Answers `want_config_id` with `my_info` and records every frame.
pub(super) struct FakeNode {
    pub addr: String,
    pub received: Arc<Mutex<Vec<Received>>>,
    pub accepted: Arc<AtomicUsize>,
    /// (connection index, when the peer closed it)
    #[allow(dead_code)] // read by the split tests
    pub closed: Arc<Mutex<Vec<(usize, Instant)>>>,
    inject: broadcast::Sender<Vec<u8>>,
    kill: broadcast::Sender<()>,
    stop: Arc<AtomicBool>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl FakeNode {
    pub async fn start() -> Self {
        Self::bind("127.0.0.1:0").await
    }

    pub async fn bind(addr: &str) -> Self {
        let listener = TcpListener::bind(addr).await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let received = Arc::new(Mutex::new(Vec::new()));
        let accepted = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(Mutex::new(Vec::new()));
        let (inject, _) = broadcast::channel(64);
        let (kill, _) = broadcast::channel(4);
        let stop = Arc::new(AtomicBool::new(false));

        let accept_task = {
            let (received, accepted, closed) = (received.clone(), accepted.clone(), closed.clone());
            let (inject, kill) = (inject.clone(), kill.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((sock, _)) = listener.accept().await else {
                        return;
                    };
                    let conn = accepted.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(serve(
                        sock,
                        conn,
                        received.clone(),
                        closed.clone(),
                        inject.subscribe(),
                        kill.subscribe(),
                    ));
                }
            })
        };
        Self {
            addr,
            received,
            accepted,
            closed,
            inject,
            kill,
            stop,
            accept_task,
        }
    }

    /// Stop listening and drop every connection. New connects are refused.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.accept_task.abort();
        let _ = self.kill.send(());
    }

    /// Drop every open connection but keep listening.
    pub fn drop_connections(&self) {
        let _ = self.kill.send(());
    }

    pub fn send_to_all(&self, msg: &FromRadio) {
        let _ = self.inject.send(encode_frame(&msg.encode_to_vec()));
    }

    pub fn packets(&self) -> Vec<Received> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                matches!(
                    r.msg.payload_variant,
                    Some(to_radio::PayloadVariant::Packet(_))
                )
            })
            .cloned()
            .collect()
    }

    pub fn want_configs(&self) -> Vec<Received> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                matches!(
                    r.msg.payload_variant,
                    Some(to_radio::PayloadVariant::WantConfigId(_))
                )
            })
            .cloned()
            .collect()
    }
}

impl Drop for FakeNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn serve(
    mut sock: TcpStream,
    conn: usize,
    received: Arc<Mutex<Vec<Received>>>,
    closed: Arc<Mutex<Vec<(usize, Instant)>>>,
    mut inject: broadcast::Receiver<Vec<u8>>,
    mut kill: broadcast::Receiver<()>,
) {
    let mut deframer = Deframer::new();
    let mut buf = [0u8; 2048];
    loop {
        tokio::select! {
            n = sock.read(&mut buf) => {
                let n = match n { Ok(0) | Err(_) => break, Ok(n) => n };
                for frame in deframer.push(&buf[..n]) {
                    let msg = ToRadio::decode(frame.as_slice()).unwrap();
                    if let Some(to_radio::PayloadVariant::WantConfigId(id)) = &msg.payload_variant {
                        let my_info = FromRadio {
                            id: 1,
                            payload_variant: Some(from_radio::PayloadVariant::MyInfo(
                                protobufs::MyNodeInfo { my_node_num: NODE_NUM, ..Default::default() },
                            )),
                        };
                        let done = FromRadio {
                            id: 2,
                            payload_variant: Some(from_radio::PayloadVariant::ConfigCompleteId(*id)),
                        };
                        let _ = sock.write_all(&encode_frame(&my_info.encode_to_vec())).await;
                        let _ = sock.write_all(&encode_frame(&done.encode_to_vec())).await;
                    }
                    received.lock().unwrap().push(Received { conn, msg, at: Instant::now() });
                }
            }
            frame = inject.recv() => {
                if let Ok(frame) = frame {
                    let _ = sock.write_all(&frame).await;
                }
            }
            _ = kill.recv() => break,
        }
    }
    closed.lock().unwrap().push((conn, Instant::now()));
}

pub(super) async fn wait_until(what: &str, timeout: Duration, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < end, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub(super) fn text_from_mesh(from: u32, id: u32, text: &str) -> FromRadio {
    FromRadio {
        id: 10,
        payload_variant: Some(from_radio::PayloadVariant::Packet(protobufs::MeshPacket {
            from,
            to: u32::MAX,
            id,
            payload_variant: Some(protobufs::mesh_packet::PayloadVariant::Decoded(
                protobufs::Data {
                    portnum: protobufs::PortNum::TextMessageApp as i32,
                    payload: text.as_bytes().to_vec(),
                    ..Default::default()
                },
            )),
            ..Default::default()
        })),
    }
}

pub(super) fn broadcast_text(text: &str) -> OutgoingMeshMessage {
    OutgoingMeshMessage {
        kind: OutgoingKind::Text,
        text: text.to_string(),
        destination: PacketDestination::Broadcast,
        channel: MeshChannel::new(0).unwrap(),
        from_node: NODE_NUM,
        to_node: None,
        mesh_channel: 0,
        reply_id: None,
    }
}

/// Queue a message and wake the event loop. The loop reads `queue_has_messages` once per
/// iteration, and in production a packet, bridge message or timer always wakes it; a bare push
/// from a test thread does not.
pub(super) fn queue_and_wake(bot: &Bot, node: &FakeNode, msg: OutgoingMeshMessage) {
    bot.queue_message(msg);
    node.send_to_all(&FromRadio {
        id: 99,
        payload_variant: Some(from_radio::PayloadVariant::ConfigCompleteId(0)),
    });
}

pub(super) fn lab_config(edit: impl FnOnce(&mut Config)) -> Arc<Config> {
    let mut c = test_config();
    c.bot.send_delay_ms = 50;
    c.bot.startup_grace_secs = 0;
    c.connection.reconnect_max_delay_secs = 1;
    edit(&mut c);
    Arc::new(c)
}

pub(super) fn start_bot(config: Arc<Config>) -> Arc<Bot> {
    let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
    let bot = Arc::new(Bot::new(config, db, ModuleRegistry::new()));
    let runner = Arc::clone(&bot);
    tokio::spawn(async move {
        let _ = runner.run().await;
    });
    bot
}

fn packet_text(r: &Received) -> String {
    match &r.msg.payload_variant {
        Some(to_radio::PayloadVariant::Packet(p)) => match &p.payload_variant {
            Some(protobufs::mesh_packet::PayloadVariant::Decoded(d)) => {
                String::from_utf8(d.payload.clone()).unwrap()
            }
            _ => panic!("not decoded"),
        },
        _ => panic!("not a packet"),
    }
}

#[tokio::test]
async fn single_topology_handshakes_ingests_and_sends_on_one_connection() {
    let node = FakeNode::start().await;
    let addr = node.addr.clone();
    let bot = start_bot(lab_config(|c| c.connection.address = addr));

    wait_until("handshake", Duration::from_secs(5), || {
        node.want_configs().len() == 1 && bot.local_node_id.load(Ordering::Relaxed) == NODE_NUM
    })
    .await;

    node.send_to_all(&text_from_mesh(0x1234, 77, "hello bot"));
    wait_until("ingest", Duration::from_secs(5), || {
        bot.db.message_count("in").unwrap() == 1
    })
    .await;

    queue_and_wake(&bot, &node, broadcast_text("pong"));
    wait_until("send", Duration::from_secs(5), || node.packets().len() == 1).await;

    assert_eq!(
        node.accepted.load(Ordering::SeqCst),
        1,
        "one connection only"
    );
    assert_eq!(node.packets()[0].conn, node.want_configs()[0].conn);
    assert_eq!(packet_text(&node.packets()[0]), "pong");
    wait_until(
        "db row for the sent message",
        Duration::from_secs(2),
        || bot.db.message_count("out").unwrap() == 1,
    )
    .await;
}

#[tokio::test]
async fn single_topology_reconnects_after_the_node_drops_the_link() {
    let node = FakeNode::start().await;
    let addr = node.addr.clone();
    let bot = start_bot(lab_config(|c| c.connection.address = addr));
    wait_until("first handshake", Duration::from_secs(5), || {
        node.want_configs().len() == 1
    })
    .await;

    node.drop_connections();
    wait_until("second handshake", Duration::from_secs(8), || {
        node.want_configs().len() == 2
    })
    .await;

    queue_and_wake(&bot, &node, broadcast_text("after reconnect"));
    wait_until("send after reconnect", Duration::from_secs(5), || {
        node.packets().len() == 1
    })
    .await;
    assert_eq!(node.packets()[0].conn, 1);
}

#[test]
fn text_packet_matches_what_the_crate_built() {
    let mut msg = broadcast_text("hi");
    msg.destination = PacketDestination::Node(NodeId::from(0x42u32));
    msg.channel = MeshChannel::new(3).unwrap();
    msg.reply_id = Some(99);
    let p = super::outgoing::text_packet(&msg);
    assert_eq!((p.from, p.to, p.channel), (NODE_NUM, 0x42, 3));
    assert!(p.want_ack);
    assert_ne!(p.id, 0);
    assert_ne!(p.rx_time, 0);
    let Some(protobufs::mesh_packet::PayloadVariant::Decoded(d)) = p.payload_variant else {
        panic!("decoded expected")
    };
    assert_eq!(d.portnum, protobufs::PortNum::TextMessageApp as i32);
    assert_eq!(d.payload, b"hi");
    assert_eq!(d.reply_id, 99);
    assert!(!d.want_response);

    msg.destination = PacketDestination::Broadcast;
    msg.reply_id = None;
    let p = super::outgoing::text_packet(&msg);
    assert_eq!(p.to, u32::MAX);
    let Some(protobufs::mesh_packet::PayloadVariant::Decoded(d)) = p.payload_variant else {
        panic!("decoded expected")
    };
    assert_eq!(d.reply_id, 0);
}
