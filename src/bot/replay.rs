//! Detection of packets the firmware replays from its satellite databases after a
//! config handshake. They carry stale data under a fresh arrival time, so they must not be
//! treated as live traffic.

use meshtastic::protobufs::{mesh_packet, MeshPacket, PortNum};

/// Earliest plausible epoch; a node's `last_heard` below this is an unset clock.
pub(crate) const MIN_PLAUSIBLE_EPOCH: u32 = 1_577_836_800;

const NODE_STATUS_APP: i32 = 36;
const KIND_POSITION: u32 = 3;
const KIND_TELEMETRY_DEVICE: u32 = 2;
const KIND_TELEMETRY_ENVIRONMENT: u32 = 3;
const KIND_NODE_STATUS: u32 = 36;
const HASH_MULTIPLIER: u32 = 2_654_435_761;
const BROADCAST: u32 = u32::MAX;

/// Mirrors the firmware's `makeReplayPacketId` in u32 wrapping arithmetic.
pub(crate) fn make_replay_packet_id(from: u32, last_heard: u32, kind: u32) -> u32 {
    let h = from;
    let h = h.wrapping_mul(HASH_MULTIPLIER).wrapping_add(last_heard);
    let h = h.wrapping_mul(HASH_MULTIPLIER).wrapping_add(kind);
    if h == 0 {
        1
    } else {
        h
    }
}

fn replay_kinds(portnum: i32) -> &'static [u32] {
    if portnum == PortNum::PositionApp as i32 {
        &[KIND_POSITION]
    } else if portnum == PortNum::TelemetryApp as i32 {
        &[KIND_TELEMETRY_DEVICE, KIND_TELEMETRY_ENVIRONMENT]
    } else if portnum == NODE_STATUS_APP {
        &[KIND_NODE_STATUS]
    } else {
        &[]
    }
}

/// True for packets the firmware synthesised from its own databases rather than heard on air.
pub(crate) fn is_firmware_replay(packet: &MeshPacket) -> bool {
    let Some(mesh_packet::PayloadVariant::Decoded(data)) = &packet.payload_variant else {
        return false;
    };
    let kinds = replay_kinds(data.portnum);
    if kinds.is_empty() {
        return false;
    }
    if packet.rx_time != 0 {
        return kinds
            .iter()
            .any(|&kind| packet.id == make_replay_packet_id(packet.from, packet.rx_time, kind));
    }
    packet.rx_rssi == 0
        && packet.priority == mesh_packet::Priority::Background as i32
        && packet.transport_mechanism == mesh_packet::TransportMechanism::TransportLora as i32
        && packet.to == BROADCAST
}
