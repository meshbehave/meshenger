use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

pub(super) struct OutgoingQueue {
    queue: Mutex<VecDeque<OutgoingMeshMessage>>,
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

    pub(super) fn push(&self, msg: OutgoingMeshMessage) {
        self.queue.lock().unwrap().push_back(msg);
        self.depth.fetch_add(1, Ordering::Relaxed);
    }

    /// Put a message back at the head after a failed send.
    pub(super) fn push_front(&self, msg: OutgoingMeshMessage) {
        self.queue.lock().unwrap().push_front(msg);
        self.depth.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn pop(&self) -> Option<OutgoingMeshMessage> {
        let msg = self.queue.lock().unwrap().pop_front();
        if msg.is_some() {
            self.depth.fetch_sub(1, Ordering::Relaxed);
        }
        msg
    }

    pub(super) fn is_empty(&self) -> bool {
        self.queue.lock().unwrap().is_empty()
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> Vec<OutgoingMeshMessage> {
        self.queue.lock().unwrap().iter().cloned().collect()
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
        let msg = match self.outgoing.pop() {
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
                    self.outgoing.push_front(msg);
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
                    self.outgoing.push_front(msg);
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
