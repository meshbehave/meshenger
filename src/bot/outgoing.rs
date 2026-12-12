use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meshtastic::packet::PacketDestination;
use meshtastic::protobufs;
use meshtastic::types::{MeshChannel, NodeId};
use meshtastic::utils::{current_epoch_secs_u32, generate_rand_id};
use meshtastic::Message;

use crate::message::{Destination, MessageContext, Response};

use super::writer::Writer;
use super::*;

#[derive(Debug, Clone)]
pub(super) enum OutgoingKind {
    Text,
    Traceroute { target_node: u32 },
}

#[derive(Debug, Clone)]
pub(super) struct OutgoingMeshMessage {
    pub(super) kind: OutgoingKind,
    pub(super) text: String,
    pub(super) destination: PacketDestination,
    pub(super) channel: MeshChannel,
    /// Bot's own node ID (for DB logging as sender)
    pub(super) from_node: u32,
    /// Target node ID for DB logging (None = broadcast)
    pub(super) to_node: Option<u32>,
    /// Meshtastic channel index for DB logging
    pub(super) mesh_channel: u32,
    /// If set, this message is a reply to the incoming packet with this ID
    pub(super) reply_id: Option<u32>,
}

/// Queue bounds. A link that stays down must not turn old replies into a burst on
/// reconnect, and a probe that waited minutes no longer measures the current path.
const MAX_QUEUE_LEN: usize = 50;
const MAX_SEND_ATTEMPTS: u32 = 5;
const TRACEROUTE_MAX_AGE: Duration = Duration::from_secs(2 * 60);
const MESSAGE_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// Enqueue time and failed-send count, carried through a retry.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stamp {
    enqueued_at: Instant,
    attempts: u32,
}

struct Queued {
    msg: OutgoingMeshMessage,
    stamp: Stamp,
}

impl Queued {
    fn max_age(&self) -> Duration {
        match self.msg.kind {
            OutgoingKind::Traceroute { .. } => TRACEROUTE_MAX_AGE,
            OutgoingKind::Text => MESSAGE_MAX_AGE,
        }
    }

    fn describe(&self) -> String {
        match self.msg.kind {
            OutgoingKind::Traceroute { target_node } => {
                format!("traceroute probe to !{:08x}", target_node)
            }
            OutgoingKind::Text => format!("message {:?}", self.msg.text),
        }
    }
}

pub(super) struct OutgoingQueue {
    queue: Mutex<VecDeque<Queued>>,
    depth: Arc<AtomicUsize>,
}

impl OutgoingQueue {
    pub(super) fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            depth: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(super) fn depth_handle(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.depth)
    }

    fn sync_depth(&self, queue: &VecDeque<Queued>) {
        self.depth.store(queue.len(), Ordering::Relaxed);
    }

    /// Drops the oldest entries until the queue fits.
    fn enforce_cap(&self, queue: &mut VecDeque<Queued>) {
        while queue.len() > MAX_QUEUE_LEN {
            if let Some(dropped) = queue.pop_front() {
                log::warn!(
                    "Outgoing queue full ({} messages): dropping oldest, {}",
                    MAX_QUEUE_LEN,
                    dropped.describe()
                );
            }
        }
    }

    pub(super) fn push(&self, msg: OutgoingMeshMessage) {
        self.push_at(msg, Instant::now());
    }

    fn push_at(&self, msg: OutgoingMeshMessage, now: Instant) {
        let mut queue = self.queue.lock().unwrap();
        queue.push_back(Queued {
            msg,
            stamp: Stamp {
                enqueued_at: now,
                attempts: 0,
            },
        });
        self.enforce_cap(&mut queue);
        self.sync_depth(&queue);
    }

    /// Put a message back at the head after a failed send. It is dropped instead once it
    /// has failed too often.
    pub(super) fn requeue(&self, msg: OutgoingMeshMessage, mut stamp: Stamp) {
        stamp.attempts += 1;
        let mut queue = self.queue.lock().unwrap();
        let queued = Queued { msg, stamp };
        if stamp.attempts >= MAX_SEND_ATTEMPTS {
            log::warn!(
                "Dropping {} after {} failed send attempts",
                queued.describe(),
                stamp.attempts
            );
        } else {
            queue.push_front(queued);
            self.enforce_cap(&mut queue);
        }
        self.sync_depth(&queue);
    }

    /// Next message that is still worth sending. Expired ones are dropped on the way.
    pub(super) fn pop(&self) -> Option<(OutgoingMeshMessage, Stamp)> {
        self.pop_at(Instant::now())
    }

    fn pop_at(&self, now: Instant) -> Option<(OutgoingMeshMessage, Stamp)> {
        let mut queue = self.queue.lock().unwrap();
        let next = loop {
            let Some(queued) = queue.pop_front() else {
                break None;
            };
            let age = now.saturating_duration_since(queued.stamp.enqueued_at);
            if age > queued.max_age() {
                log::warn!(
                    "Dropping {} queued for {}s (limit {}s)",
                    queued.describe(),
                    age.as_secs(),
                    queued.max_age().as_secs()
                );
                continue;
            }
            break Some((queued.msg, queued.stamp));
        };
        self.sync_depth(&queue);
        next
    }

    pub(super) fn is_empty(&self) -> bool {
        self.queue.lock().unwrap().is_empty()
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> Vec<OutgoingMeshMessage> {
        self.queue
            .lock()
            .unwrap()
            .iter()
            .map(|q| q.msg.clone())
            .collect()
    }
}

impl Bot {
    pub(super) fn queue_responses(
        &self,
        ctx: &MessageContext,
        responses: &[Response],
        my_node_id: u32,
    ) {
        for response in responses {
            let destination = match &response.destination {
                Destination::Sender => PacketDestination::Node(NodeId::from(ctx.sender_id)),
                Destination::Broadcast => PacketDestination::Broadcast,
                Destination::Node(id) => PacketDestination::Node(NodeId::from(*id)),
            };

            let channel = match MeshChannel::new(response.channel) {
                Ok(ch) => ch,
                Err(e) => {
                    log::error!("Invalid channel {}: {}", response.channel, e);
                    continue;
                }
            };

            let to_node = match &response.destination {
                Destination::Sender => Some(ctx.sender_id),
                Destination::Node(id) => Some(*id),
                Destination::Broadcast => None,
            };

            let chunks = chunk_message(&response.text, self.config.bot.max_message_len);
            for (i, chunk) in chunks.into_iter().enumerate() {
                self.queue_message(OutgoingMeshMessage {
                    kind: OutgoingKind::Text,
                    text: chunk,
                    destination,
                    channel,
                    from_node: my_node_id,
                    to_node,
                    mesh_channel: response.channel,
                    // Only the first chunk carries the reply_id
                    reply_id: if i == 0 { response.reply_id } else { None },
                });
            }
        }
    }

    /// Pop and send the next message from the outgoing queue.
    ///
    /// A failed send puts the message back at the head of the queue and returns how long to wait
    /// before the next attempt. Database rows are written only after the send succeeds.
    pub(super) async fn send_next_queued_message(&self, writer: &mut Writer) -> Duration {
        let (msg, stamp) = match self.outgoing.pop() {
            Some(m) => m,
            None => return Duration::ZERO,
        };

        match msg.kind {
            OutgoingKind::Text => {
                if let Some(reply_to_msg_id) = msg.reply_id {
                    log::info!(
                        "Sending queued reply [reply_to_msg_id={}]: {:?} -> {:?}",
                        reply_to_msg_id,
                        msg.text,
                        msg.destination
                    );
                } else {
                    log::info!("Sending queued: {:?} -> {:?}", msg.text, msg.destination);
                }

                let to_radio = protobufs::ToRadio {
                    payload_variant: Some(protobufs::to_radio::PayloadVariant::Packet(
                        text_packet(&msg),
                    )),
                };
                let sent = writer.send(to_radio).await;
                self.link_state
                    .record_send(sent.as_ref().map(|_| ()).map_err(|e| e.reason.as_str()));
                if let Err(e) = sent {
                    log::warn!("Queued message not sent, will retry: {}", e.reason);
                    let retry_after = e.retry_after;
                    self.outgoing.requeue(msg, stamp);
                    return retry_after;
                }

                // Log outgoing message (no RF metadata for outgoing)
                let _ = self.db.log_packet(
                    msg.from_node,
                    msg.to_node,
                    msg.mesh_channel,
                    &msg.text,
                    "out",
                    false,
                    None,
                    None,
                    None,
                    None,
                    "text",
                );
            }
            OutgoingKind::Traceroute { target_node } => {
                log::info!("Sending queued traceroute probe to !{:08x}", target_node);

                // Pre-generate the request ID so we can store it and correlate
                // the incoming RouteReply back to this probe session.
                let request_id: u32 = generate_rand_id();
                let to_radio = protobufs::ToRadio {
                    payload_variant: Some(protobufs::to_radio::PayloadVariant::Packet(
                        traceroute_packet(&msg, target_node, request_id),
                    )),
                };
                let sent = writer.send(to_radio).await;
                self.link_state
                    .record_send(sent.as_ref().map(|_| ()).map_err(|e| e.reason.as_str()));
                if let Err(e) = sent {
                    log::warn!(
                        "Traceroute probe to !{:08x} not sent, will retry: {}",
                        target_node,
                        e.reason
                    );
                    let retry_after = e.retry_after;
                    self.outgoing.requeue(msg, stamp);
                    return retry_after;
                }

                let packet_row_id = self
                    .db
                    .log_packet_with_mesh_id(
                        msg.from_node,
                        Some(target_node),
                        msg.mesh_channel,
                        "",
                        "out",
                        false,
                        None,
                        None,
                        None,
                        None,
                        Some(request_id),
                        "traceroute",
                    )
                    .unwrap_or(-1);
                let trace_key = format!(
                    "req:{:08x}:{:08x}:{}",
                    msg.from_node, target_node, request_id
                );
                let _ = self.db.log_traceroute_observation(
                    packet_row_id,
                    &trace_key,
                    msg.from_node,
                    Some(target_node),
                    false,
                    None,
                    None,
                    None,
                    None,
                    &[],
                    &[],
                );
            }
        }
        Duration::ZERO
    }
}

/// The packet the `meshtastic` crate's `send_text` / `send_mesh_packet` built: a text message
/// with `want_ack`, a random id, the receive time, and `reply_id` when this is a reply.
pub(super) fn text_packet(msg: &OutgoingMeshMessage) -> protobufs::MeshPacket {
    let to = match msg.destination {
        PacketDestination::Local => msg.from_node,
        PacketDestination::Broadcast => u32::MAX,
        PacketDestination::Node(id) => id.id(),
    };
    protobufs::MeshPacket {
        payload_variant: Some(protobufs::mesh_packet::PayloadVariant::Decoded(
            protobufs::Data {
                portnum: protobufs::PortNum::TextMessageApp as i32,
                payload: msg.text.clone().into_bytes(),
                want_response: false,
                reply_id: msg.reply_id.unwrap_or(0),
                emoji: 0,
                ..Default::default()
            },
        )),
        from: msg.from_node,
        to,
        id: generate_rand_id(),
        want_ack: true,
        channel: msg.channel.channel(),
        rx_time: current_epoch_secs_u32(),
        ..Default::default()
    }
}

fn traceroute_packet(
    msg: &OutgoingMeshMessage,
    target_node: u32,
    request_id: u32,
) -> protobufs::MeshPacket {
    let routing = protobufs::Routing {
        variant: Some(protobufs::routing::Variant::RouteRequest(
            protobufs::RouteDiscovery {
                route: vec![],
                snr_towards: vec![],
                route_back: vec![],
                snr_back: vec![],
            },
        )),
    };
    protobufs::MeshPacket {
        payload_variant: Some(protobufs::mesh_packet::PayloadVariant::Decoded(
            protobufs::Data {
                portnum: protobufs::PortNum::TracerouteApp as i32,
                payload: routing.encode_to_vec(),
                want_response: true,
                ..Default::default()
            },
        )),
        from: msg.from_node,
        to: target_node,
        id: request_id,
        want_ack: true,
        channel: msg.mesh_channel,
        ..Default::default()
    }
}

pub(super) fn chunk_message(text: &str, max_len: usize) -> Vec<String> {
    if max_len == 0 {
        return Vec::new();
    }

    if text.len() <= max_len {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();

    fn split_utf8_by_max_bytes(s: &str, max_len: usize) -> Vec<String> {
        let mut out = Vec::new();
        let mut start = 0;

        while start < s.len() {
            let remaining = &s[start..];
            if remaining.len() <= max_len {
                out.push(remaining.to_string());
                break;
            }

            let mut cut = 0;
            for (idx, ch) in remaining.char_indices() {
                let next = idx + ch.len_utf8();
                if next > max_len {
                    break;
                }
                cut = next;
            }

            // Should never be hit for valid UTF-8 and max_len > 0, but avoid non-progress loops.
            if cut == 0 {
                if let Some(ch) = remaining.chars().next() {
                    cut = ch.len_utf8();
                } else {
                    break;
                }
            }

            out.push(remaining[..cut].to_string());
            start += cut;
        }

        out
    }

    for line in text.lines() {
        // If adding this line would exceed limit, flush current chunk
        if !current.is_empty() && current.len() + 1 + line.len() > max_len {
            chunks.push(current.clone());
            current.clear();
        }

        // If a single line exceeds the limit, split it by characters
        if line.len() > max_len {
            if !current.is_empty() {
                chunks.push(current.clone());
                current.clear();
            }
            let line_chunks = split_utf8_by_max_bytes(line, max_len);
            if !line_chunks.is_empty() {
                for chunk in &line_chunks[..line_chunks.len().saturating_sub(1)] {
                    chunks.push(chunk.clone());
                }
                current = line_chunks.last().cloned().unwrap_or_default();
            }
        } else {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(line);
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn text(body: &str) -> OutgoingMeshMessage {
        OutgoingMeshMessage {
            kind: OutgoingKind::Text,
            text: body.to_string(),
            destination: PacketDestination::Broadcast,
            channel: MeshChannel::new(0).unwrap(),
            from_node: 1,
            to_node: None,
            mesh_channel: 0,
            reply_id: None,
        }
    }

    fn probe(target_node: u32) -> OutgoingMeshMessage {
        OutgoingMeshMessage {
            kind: OutgoingKind::Traceroute { target_node },
            ..text("")
        }
    }

    fn texts(q: &OutgoingQueue) -> Vec<String> {
        q.snapshot().into_iter().map(|m| m.text).collect()
    }

    #[test]
    fn fresh_messages_come_out_in_order() {
        let q = OutgoingQueue::new();
        let t0 = Instant::now();
        q.push_at(text("a"), t0);
        q.push_at(text("b"), t0);
        assert_eq!(q.pop_at(t0).unwrap().0.text, "a");
        assert_eq!(q.pop_at(t0).unwrap().0.text, "b");
        assert!(q.pop_at(t0).is_none());
    }

    #[test]
    fn traceroute_probe_expires_after_two_minutes() {
        let q = OutgoingQueue::new();
        let t0 = Instant::now();
        q.push_at(probe(7), t0);
        q.push_at(text("keep"), t0);
        // Exactly at the limit is still sent; one second later it is not.
        let (m, stamp) = q.pop_at(t0 + Duration::from_secs(120)).unwrap();
        assert!(matches!(m.kind, OutgoingKind::Traceroute { .. }));
        q.requeue(m, stamp);
        assert_eq!(
            q.pop_at(t0 + Duration::from_secs(121)).unwrap().0.text,
            "keep"
        );
        assert!(q.is_empty());
    }

    #[test]
    fn other_messages_expire_after_ten_minutes() {
        let q = OutgoingQueue::new();
        let t0 = Instant::now();
        q.push_at(text("old"), t0);
        q.push_at(text("new"), t0 + Duration::from_secs(300));
        let got = q.pop_at(t0 + Duration::from_secs(601)).unwrap().0;
        assert_eq!(got.text, "new");
        assert!(q.is_empty());

        q.push_at(text("edge"), t0);
        assert!(q.pop_at(t0 + Duration::from_secs(600)).is_some());
    }

    #[test]
    fn age_counts_from_the_original_enqueue_across_retries() {
        let q = OutgoingQueue::new();
        let t0 = Instant::now();
        q.push_at(text("a"), t0);
        let (m, stamp) = q.pop_at(t0 + Duration::from_secs(590)).unwrap();
        q.requeue(m, stamp);
        assert!(q.pop_at(t0 + Duration::from_secs(601)).is_none());
    }

    #[test]
    fn message_is_dropped_after_five_failed_attempts() {
        let q = OutgoingQueue::new();
        let t0 = Instant::now();
        q.push_at(text("a"), t0);
        for attempt in 1..=4 {
            let (m, stamp) = q.pop_at(t0).expect("still queued");
            q.requeue(m, stamp);
            assert_eq!(q.snapshot().len(), 1, "after failure {attempt}");
        }
        let (m, stamp) = q.pop_at(t0).expect("fifth attempt");
        q.requeue(m, stamp);
        assert!(q.is_empty(), "dropped after the fifth failure");
    }

    #[test]
    fn requeue_puts_the_message_back_at_the_head() {
        let q = OutgoingQueue::new();
        let t0 = Instant::now();
        q.push_at(text("a"), t0);
        q.push_at(text("b"), t0);
        let (m, stamp) = q.pop_at(t0).unwrap();
        q.requeue(m, stamp);
        assert_eq!(texts(&q), vec!["a", "b"]);
    }

    #[test]
    fn queue_is_capped_at_fifty_dropping_the_oldest() {
        let q = OutgoingQueue::new();
        let t0 = Instant::now();
        for i in 0..55 {
            q.push_at(text(&format!("m{i}")), t0);
        }
        let queued = texts(&q);
        assert_eq!(queued.len(), 50);
        assert_eq!(queued.first().unwrap(), "m5");
        assert_eq!(queued.last().unwrap(), "m54");
    }

    #[test]
    fn depth_counter_follows_every_removal() {
        let q = OutgoingQueue::new();
        let depth = q.depth_handle();
        let t0 = Instant::now();
        q.push_at(text("old"), t0);
        q.push_at(probe(1), t0);
        q.push_at(text("fresh"), t0 + Duration::from_secs(1000));
        assert_eq!(depth.load(Ordering::Relaxed), 3);

        // Pops "fresh" after dropping the two expired entries ahead of it.
        let (m, stamp) = q.pop_at(t0 + Duration::from_secs(1001)).unwrap();
        assert_eq!(depth.load(Ordering::Relaxed), 0);
        q.requeue(m, stamp);
        assert_eq!(depth.load(Ordering::Relaxed), 1);
    }
}
