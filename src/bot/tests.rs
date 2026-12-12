use super::outgoing::chunk_message;
use super::*;
use crate::bridge::OutgoingBridgeMessage;
use crate::config::*;
use crate::message::{Destination, MessageContext, Response};
use crate::module::{Module, ModuleRegistry};
use async_trait::async_trait;
use meshtastic::packet::PacketDestination;
use meshtastic::types::MeshChannel;
use std::collections::HashMap;
use std::path::Path;

pub(super) fn test_config() -> Config {
    Config {
        connection: ConnectionConfig {
            address: "127.0.0.1:4403".to_string(),
            read_address: None,
            write_linger_secs: 3,
            reconnect_delay_secs: None,
            reconnect_max_delay_secs: 60,
            read_idle_timeout_secs: 120,
        },
        bot: BotConfig {
            name: "TestBot".to_string(),
            db_path: ":memory:".to_string(),
            command_prefix: "!".to_string(),
            rate_limit_commands: 0,
            rate_limit_window_secs: 60,
            send_delay_ms: 1500,
            max_message_len: 220,
            startup_grace_secs: 30,
        },
        welcome: WelcomeConfig {
            enabled: false,
            message: String::new(),
            welcome_back_message: String::new(),
            absence_threshold_hours: 48,
            whitelist: Vec::new(),
        },
        weather: WeatherConfig {
            latitude: 0.0,
            longitude: 0.0,
            units: "metric".to_string(),
        },
        traceroute_probe: TracerouteProbeConfig::default(),
        modules: HashMap::new(),
        bridge: BridgeConfig::default(),
        dashboard: DashboardConfig::default(),
    }
}

fn test_bot() -> Bot {
    let config = Arc::new(test_config());
    let db = Arc::new(Db::open(Path::new(":memory:")).unwrap());
    let registry = ModuleRegistry::new();
    Bot::new(config, db, registry)
}

struct TestCommandModule;

#[async_trait]
impl Module for TestCommandModule {
    fn name(&self) -> &str {
        "test_cmd"
    }

    fn description(&self) -> &str {
        "test command module"
    }

    fn commands(&self) -> &[&str] {
        &["echo"]
    }

    fn scope(&self) -> crate::message::CommandScope {
        crate::message::CommandScope::Both
    }

    async fn handle_command(
        &self,
        _command: &str,
        args: &str,
        _ctx: &MessageContext,
        _db: &Db,
    ) -> Result<Option<Vec<Response>>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Some(vec![Response {
            text: format!("echo:{args}"),
            destination: Destination::Sender,
            channel: 0,
            reply_id: None,
        }]))
    }
}

fn test_bot_with_module(module: Box<dyn Module>) -> Bot {
    let config = Arc::new(test_config());
    let db = Arc::new(Db::open(Path::new(":memory:")).unwrap());
    let mut registry = ModuleRegistry::new();
    registry.register(module);
    Bot::new(config, db, registry)
}

fn test_ctx(sender_id: u32, channel: u32) -> MessageContext {
    MessageContext {
        sender_id,
        sender_name: format!("!{:08x}", sender_id),
        channel,
        is_dm: false,
        rssi: 0,
        snr: 0.0,
        hop_count: 0,
        hop_start: 0,
        hop_limit: 0,
        via_mqtt: false,
        packet_id: 0,
    }
}

#[test]
fn test_queue_message_ordering() {
    let bot = test_bot();
    let my_node_id = 1;

    for i in 0..5 {
        bot.queue_message(OutgoingMeshMessage {
            kind: OutgoingKind::Text,
            text: format!("msg{}", i),
            destination: PacketDestination::Broadcast,
            channel: MeshChannel::new(0).unwrap(),
            from_node: my_node_id,
            to_node: None,
            mesh_channel: 0,
            reply_id: None,
        });
    }

    let mut queue = bot
        .outgoing
        .snapshot()
        .into_iter()
        .collect::<std::collections::VecDeque<_>>();
    assert_eq!(queue.len(), 5);
    for i in 0..5 {
        let msg = queue.pop_front().unwrap();
        assert_eq!(msg.text, format!("msg{}", i));
    }
    assert!(queue.is_empty());
}

#[test]
fn test_queue_responses_chunking() {
    let bot = test_bot();
    let ctx = test_ctx(0xAABBCCDD, 0);
    let my_node_id = 1;

    // Create a response longer than max_message_len (220)
    let long_text = "a".repeat(500);
    let responses = vec![Response {
        text: long_text.clone(),
        destination: Destination::Sender,
        channel: 0,
        reply_id: None,
    }];

    bot.queue_responses(&ctx, &responses, my_node_id);

    let queue = bot.outgoing.snapshot();
    assert!(
        queue.len() > 1,
        "Long message should be chunked into multiple queue entries"
    );

    // Verify all chunks are within the limit
    for msg in &queue {
        assert!(msg.text.len() <= 220);
    }

    // Verify total content is preserved
    let reassembled: String = queue.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(reassembled, long_text);
}

#[test]
fn test_queue_responses_preserves_destination() {
    let bot = test_bot();
    let ctx = test_ctx(0x12345678, 3);
    let my_node_id = 1;

    let responses = vec![
        Response {
            text: "to sender".to_string(),
            destination: Destination::Sender,
            channel: 3,
            reply_id: None,
        },
        Response {
            text: "broadcast".to_string(),
            destination: Destination::Broadcast,
            channel: 0,
            reply_id: None,
        },
        Response {
            text: "to node".to_string(),
            destination: Destination::Node(0xDEADBEEF),
            channel: 1,
            reply_id: None,
        },
    ];

    bot.queue_responses(&ctx, &responses, my_node_id);

    let queue = bot.outgoing.snapshot();
    assert_eq!(queue.len(), 3);

    // Sender -> Node(sender_id)
    assert!(matches!(queue[0].destination, PacketDestination::Node(_)));
    assert_eq!(queue[0].to_node, Some(0x12345678));
    assert_eq!(queue[0].mesh_channel, 3);

    // Broadcast
    assert!(matches!(queue[1].destination, PacketDestination::Broadcast));
    assert_eq!(queue[1].to_node, None);
    assert_eq!(queue[1].mesh_channel, 0);

    // Node(specific)
    assert!(matches!(queue[2].destination, PacketDestination::Node(_)));
    assert_eq!(queue[2].to_node, Some(0xDEADBEEF));
    assert_eq!(queue[2].mesh_channel, 1);
}

#[test]
fn test_queue_message_from_bridge() {
    let bot = test_bot();
    let my_node_id = 1;

    let msg = OutgoingBridgeMessage {
        text: "[TG:alice] Hello mesh!".to_string(),
        channel: 2,
        source: "telegram".to_string(),
    };

    bot.handle_bridge_message(my_node_id, msg);

    let queue = bot.outgoing.snapshot();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].text, "[TG:alice] Hello mesh!");
    assert!(matches!(queue[0].destination, PacketDestination::Broadcast));
    assert_eq!(queue[0].mesh_channel, 2);
    assert_eq!(queue[0].from_node, my_node_id);
    assert_eq!(queue[0].to_node, None);
}

#[test]
fn test_queue_empty_response_not_enqueued() {
    let bot = test_bot();
    let ctx = test_ctx(0x12345678, 0);
    let my_node_id = 1;

    // Empty response list
    bot.queue_responses(&ctx, &[], my_node_id);

    let queue = bot.outgoing.snapshot();
    assert!(queue.is_empty());
}

#[test]
fn test_chunk_message_utf8_safe() {
    let text = "éééé";
    let chunks = chunk_message(text, 3);
    assert_eq!(
        chunks,
        vec![
            "é".to_string(),
            "é".to_string(),
            "é".to_string(),
            "é".to_string()
        ]
    );
}

#[test]
fn test_chunk_message_zero_max_len() {
    let chunks = chunk_message("hello", 0);
    assert!(chunks.is_empty());
}

#[test]
fn test_chunk_message_utf8_reassembles_without_panic() {
    let text = "héllo世界";
    let chunks = chunk_message(text, 5);
    let reassembled: String = chunks.concat();
    assert_eq!(reassembled, text);
}

#[test]
fn test_chunk_message_utf8_char_larger_than_limit_makes_progress() {
    let text = "😀😀";
    let chunks = chunk_message(text, 3);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks.concat(), text);
}

#[tokio::test]
async fn test_dispatch_command_help_enqueues_reply() {
    let bot = test_bot();
    let mut ctx = test_ctx(0x12345678, 0);
    ctx.packet_id = 42;

    bot.dispatch_command_from_text(1, &ctx, "!help", false)
        .await;

    let queue = bot.outgoing.snapshot();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].reply_id, Some(42));
    assert_eq!(queue[0].to_node, Some(ctx.sender_id));
    assert_eq!(queue[0].text, "No commands available.");
}

#[tokio::test]
async fn test_dispatch_command_module_sets_reply_id_when_missing() {
    let bot = test_bot_with_module(Box::new(TestCommandModule));
    let mut ctx = test_ctx(0x11111111, 0);
    ctx.packet_id = 99;

    bot.dispatch_command_from_text(1, &ctx, "!echo hello", false)
        .await;

    let queue = bot.outgoing.snapshot();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].reply_id, Some(99));
    assert_eq!(queue[0].to_node, Some(ctx.sender_id));
    assert_eq!(queue[0].text, "echo:hello");
}

#[tokio::test]
async fn test_dispatch_command_ignores_non_prefixed_text() {
    let bot = test_bot_with_module(Box::new(TestCommandModule));
    let ctx = test_ctx(0x22222222, 0);

    bot.dispatch_command_from_text(1, &ctx, "echo hello", false)
        .await;

    let queue = bot.outgoing.snapshot();
    assert!(queue.is_empty());
}

mod replay_guard {
    use super::*;
    use crate::bot::replay::{is_firmware_replay, make_replay_packet_id};
    use meshtastic::protobufs::{self, mesh_packet, MeshPacket, NodeInfo, PortNum};

    const NODE: u32 = 0x1234_5678;
    const HEARD: u32 = 1_700_000_000;
    const NODE_STATUS_PORT: i32 = 36;

    fn packet(portnum: i32, payload: &[u8]) -> MeshPacket {
        MeshPacket {
            from: NODE,
            to: u32::MAX,
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(protobufs::Data {
                portnum,
                payload: payload.to_vec(),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn replay(portnum: i32, kind: u32) -> MeshPacket {
        let mut p = packet(portnum, &[]);
        p.rx_time = HEARD;
        p.id = make_replay_packet_id(NODE, HEARD, kind);
        p.priority = mesh_packet::Priority::Background as i32;
        p.transport_mechanism = mesh_packet::TransportMechanism::TransportLora as i32;
        p
    }

    fn packet_rows(bot: &Bot) -> u64 {
        bot.db.message_count("in").unwrap()
    }

    #[test]
    fn packet_id_matches_firmware_formula() {
        // h = from; h = h*K + last_heard; h = h*K + kind (u32 wrapping)
        assert_eq!(make_replay_packet_id(0, 0, 0), 1);
        assert_eq!(make_replay_packet_id(0, 0, 3), 3);
        assert_eq!(
            make_replay_packet_id(1, 0, 0),
            2_654_435_761u32.wrapping_mul(2_654_435_761)
        );
        assert_eq!(
            make_replay_packet_id(0x1234_5678, 1_700_000_000, 3),
            1_434_387_579
        );
        assert_eq!(make_replay_packet_id(u32::MAX, u32::MAX, 36), 1_642_183_186);
    }

    #[test]
    fn packet_id_zero_hash_maps_to_one() {
        // from=0, last_heard=0, kind=0 hashes to 0 and must become 1
        assert_eq!(make_replay_packet_id(0, 0, 0), 1);
    }

    #[test]
    fn recognises_each_replay_kind() {
        assert!(is_firmware_replay(&replay(PortNum::PositionApp as i32, 3)));
        assert!(is_firmware_replay(&replay(PortNum::TelemetryApp as i32, 2)));
        assert!(is_firmware_replay(&replay(PortNum::TelemetryApp as i32, 3)));
        assert!(is_firmware_replay(&replay(NODE_STATUS_PORT, 36)));
    }

    #[test]
    fn live_packet_with_non_matching_id_is_not_replay() {
        let mut p = replay(PortNum::PositionApp as i32, 3);
        p.id = p.id.wrapping_add(1);
        p.rx_rssi = -80;
        assert!(!is_firmware_replay(&p));
    }

    #[test]
    fn fallback_shape_without_rx_time_is_replay() {
        let mut p = replay(PortNum::PositionApp as i32, 3);
        p.rx_time = 0;
        p.id = 7;
        assert!(is_firmware_replay(&p));
        p.rx_rssi = -90;
        assert!(!is_firmware_replay(&p));
    }

    #[tokio::test]
    async fn replayed_packets_leave_no_rows_and_no_dashboard_event() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        let bot = test_bot().with_sse_sender(tx);
        for p in [
            replay(PortNum::PositionApp as i32, 3),
            replay(PortNum::TelemetryApp as i32, 2),
            replay(NODE_STATUS_PORT, 36),
        ] {
            bot.process_radio_packet(
                1,
                protobufs::FromRadio {
                    payload_variant: Some(protobufs::from_radio::PayloadVariant::Packet(p)),
                    ..Default::default()
                },
            )
            .await;
        }
        assert_eq!(packet_rows(&bot), 0);
        assert!(bot.db.is_node_new(NODE).unwrap());
        assert!(bot.outgoing.snapshot().is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn fallback_shape_replay_is_dropped() {
        let bot = test_bot();
        let mut p = replay(PortNum::TelemetryApp as i32, 2);
        p.rx_time = 0;
        p.id = 5;
        assert!(!bot.handle_mesh_packet(1, &p).await);
        assert_eq!(packet_rows(&bot), 0);
    }

    #[tokio::test]
    async fn live_packet_with_same_portnum_is_stored() {
        let bot = test_bot();
        let mut p = replay(PortNum::PositionApp as i32, 3);
        p.id = 4242;
        p.rx_rssi = -70;
        assert!(bot.handle_mesh_packet(1, &p).await);
        assert_eq!(packet_rows(&bot), 1);
    }

    #[tokio::test]
    async fn live_text_packet_is_unaffected() {
        let bot = test_bot();
        let mut p = packet(PortNum::TextMessageApp as i32, b"hi");
        p.id = 9;
        assert!(bot.handle_mesh_packet(1, &p).await);
        assert_eq!(packet_rows(&bot), 1);
    }

    fn node_info(last_heard: u32) -> NodeInfo {
        NodeInfo {
            num: NODE,
            last_heard,
            user: Some(protobufs::User {
                long_name: "Alice".into(),
                short_name: "ALC".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn last_seen(bot: &Bot) -> i64 {
        bot.db
            .get_all_nodes()
            .unwrap()
            .iter()
            .find(|n| n.node_id == NODE)
            .unwrap()
            .last_seen
    }

    #[tokio::test]
    async fn node_info_upserts_with_last_heard_and_writes_no_row() {
        let mut config = test_config();
        config.bot.startup_grace_secs = 0;
        let bot = Bot::new(
            Arc::new(config),
            Arc::new(Db::open(Path::new(":memory:")).unwrap()),
            ModuleRegistry::new(),
        );
        bot.handle_node_info(1, &node_info(HEARD)).await;
        assert_eq!(packet_rows(&bot), 0);
        assert_eq!(last_seen(&bot), HEARD as i64);

        bot.handle_node_info(1, &node_info(HEARD - 1000)).await;
        assert_eq!(last_seen(&bot), HEARD as i64);

        bot.handle_node_info(1, &node_info(0)).await;
        assert_eq!(last_seen(&bot), HEARD as i64);

        bot.handle_node_info(1, &node_info(HEARD + 500)).await;
        assert_eq!(last_seen(&bot), HEARD as i64 + 500);
    }

    #[tokio::test]
    async fn grace_period_dump_node_keeps_last_heard_after_deferred_dispatch() {
        let bot = test_bot();
        bot.startup_state.mark_connected_and_reset();
        bot.handle_node_info(1, &node_info(HEARD)).await;
        assert!(bot.db.get_all_nodes().unwrap().is_empty());

        bot.dispatch_deferred_events(1).await;
        assert_eq!(last_seen(&bot), HEARD as i64);
        assert_eq!(packet_rows(&bot), 0);
    }

    #[tokio::test]
    async fn node_info_without_plausible_last_heard_keeps_last_seen() {
        let bot = test_bot();
        bot.db.upsert_node(NODE, "ALC", "Alice", false).unwrap();
        let before = last_seen(&bot);
        bot.db
            .record_node_heard(NODE, "ALC", "Alice", false, None)
            .unwrap();
        assert_eq!(last_seen(&bot), before);
    }

    #[test]
    fn new_node_without_timestamp_is_stamped_now() {
        let bot = test_bot();
        bot.db
            .record_node_heard(NODE, "ALC", "Alice", false, None)
            .unwrap();
        assert!(last_seen(&bot) > i64::from(HEARD));
    }
}

mod live_nodes {
    use super::*;
    use chrono::Utc;
    use meshtastic::protobufs::{self, mesh_packet, MeshPacket, PortNum};
    use meshtastic::Message as _;

    const NODE: u32 = 0x1234_5678;
    const DAY: i64 = 24 * 3600;

    fn bot_with_welcome(grace_secs: u64) -> Bot {
        let mut config = test_config();
        config.bot.startup_grace_secs = grace_secs;
        config.welcome.message = "Welcome, {name}!".to_string();
        config.welcome.welcome_back_message = "Back, {name}!".to_string();
        config.modules.insert(
            "welcome".to_string(),
            ModuleConfig {
                enabled: true,
                scope: "dm".to_string(),
            },
        );
        let registry = crate::modules::build_registry(&config);
        Bot::new(
            Arc::new(config),
            Arc::new(Db::open(Path::new(":memory:")).unwrap()),
            registry,
        )
    }

    fn packet(portnum: PortNum, payload: Vec<u8>, id: u32) -> MeshPacket {
        MeshPacket {
            from: NODE,
            to: u32::MAX,
            id,
            rx_rssi: -70,
            payload_variant: Some(mesh_packet::PayloadVariant::Decoded(protobufs::Data {
                portnum: portnum as i32,
                payload,
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn telemetry(id: u32) -> MeshPacket {
        packet(PortNum::TelemetryApp, vec![], id)
    }

    fn nodeinfo(short: &str, long: &str, id: u32) -> MeshPacket {
        let user = protobufs::User {
            short_name: short.into(),
            long_name: long.into(),
            ..Default::default()
        };
        packet(PortNum::NodeinfoApp, user.encode_to_vec(), id)
    }

    fn texts(bot: &Bot) -> Vec<String> {
        bot.outgoing
            .snapshot()
            .into_iter()
            .map(|m| m.text)
            .collect()
    }

    fn last_seen(bot: &Bot) -> i64 {
        bot.db.node_last_seen(NODE).unwrap().unwrap()
    }

    #[tokio::test]
    async fn telemetry_after_connect_refreshes_last_seen_and_survives_purge() {
        let bot = bot_with_welcome(0);
        let now = Utc::now().timestamp();
        bot.db
            .record_node_heard(NODE, "ALC", "Alice", false, Some(now - 6 * DAY))
            .unwrap();

        assert!(bot.handle_mesh_packet(1, &telemetry(1)).await);
        assert!(last_seen(&bot) >= now);

        let purged = bot.db.purge_nodes_not_seen_within(7 * DAY as u64).unwrap();
        assert_eq!(purged, 0);
        assert!(!bot.db.is_node_new(NODE).unwrap());
    }

    #[tokio::test]
    async fn unknown_node_heard_by_telemetry_appears_as_local_stub() {
        let bot = bot_with_welcome(0);
        assert!(bot.handle_mesh_packet(1, &telemetry(1)).await);
        assert_eq!(
            bot.db.node_names(NODE).unwrap(),
            (String::new(), String::new())
        );
        let nodes = bot
            .db
            .dashboard_nodes(0, crate::db::MqttFilter::LocalOnly)
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert!(nodes[0].last_rf_seen.is_some());
    }

    #[tokio::test]
    async fn stub_row_then_nodeinfo_fills_names() {
        let bot = bot_with_welcome(0);
        bot.handle_mesh_packet(1, &telemetry(1)).await;
        bot.handle_mesh_packet(1, &nodeinfo("ALC", "Alice", 2))
            .await;
        assert_eq!(
            bot.db.node_names(NODE).unwrap(),
            ("ALC".to_string(), "Alice".to_string())
        );

        // Empty names never blank out stored ones.
        bot.handle_mesh_packet(1, &nodeinfo("", "", 3)).await;
        assert_eq!(
            bot.db.node_names(NODE).unwrap(),
            ("ALC".to_string(), "Alice".to_string())
        );
    }

    #[tokio::test]
    async fn new_node_is_welcomed_once_with_the_best_known_name() {
        let bot = bot_with_welcome(0);
        bot.handle_mesh_packet(1, &nodeinfo("ALC", "Alice", 1))
            .await;
        bot.handle_mesh_packet(1, &telemetry(2)).await;
        bot.handle_mesh_packet(1, &nodeinfo("ALC", "Alice", 3))
            .await;
        assert_eq!(texts(&bot), vec!["Welcome, Alice!".to_string()]);
    }

    #[tokio::test]
    async fn new_node_first_heard_by_telemetry_is_welcomed_once() {
        let bot = bot_with_welcome(0);
        bot.handle_mesh_packet(1, &telemetry(1)).await;
        bot.handle_mesh_packet(1, &telemetry(2)).await;
        bot.handle_mesh_packet(1, &nodeinfo("ALC", "Alice", 3))
            .await;
        assert_eq!(texts(&bot), vec!["Welcome, friend!".to_string()]);
    }

    #[tokio::test]
    async fn deferred_node_takes_names_from_later_nodeinfo() {
        let bot = bot_with_welcome(3600);
        bot.startup_state.mark_connected_and_reset();
        bot.handle_mesh_packet(1, &telemetry(1)).await;
        bot.handle_mesh_packet(1, &nodeinfo("ALC", "Alice", 2))
            .await;
        assert!(bot.db.node_last_seen(NODE).unwrap().is_none());

        bot.dispatch_deferred_events(1).await;
        assert_eq!(texts(&bot), vec!["Welcome, Alice!".to_string()]);
        assert_eq!(
            bot.db.node_names(NODE).unwrap(),
            ("ALC".to_string(), "Alice".to_string())
        );
    }

    #[tokio::test]
    async fn welcome_survives_a_reconnect_that_drops_the_deferred_event() {
        let bot = bot_with_welcome(1);
        bot.startup_state.mark_connected_and_reset();
        bot.handle_mesh_packet(1, &telemetry(1)).await;
        bot.startup_state.mark_connected_and_reset();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        bot.handle_mesh_packet(1, &telemetry(2)).await;
        bot.handle_mesh_packet(1, &telemetry(3)).await;
        assert_eq!(texts(&bot), vec!["Welcome, friend!".to_string()]);
    }

    #[tokio::test]
    async fn returning_node_gets_welcome_back_exactly_once() {
        let bot = bot_with_welcome(0);
        let now = Utc::now().timestamp();
        bot.db
            .record_node_heard(NODE, "ALC", "Alice", false, Some(now - 100 * 3600))
            .unwrap();

        bot.handle_mesh_packet(1, &telemetry(1)).await;
        bot.handle_mesh_packet(1, &telemetry(2)).await;
        bot.handle_mesh_packet(1, &nodeinfo("ALC", "Alice", 3))
            .await;
        assert_eq!(texts(&bot), vec!["Back, Alice!".to_string()]);
        assert!(last_seen(&bot) >= now);
    }

    #[tokio::test]
    async fn recently_seen_node_is_not_welcomed() {
        let bot = bot_with_welcome(0);
        let now = Utc::now().timestamp();
        bot.db
            .record_node_heard(NODE, "ALC", "Alice", false, Some(now - 3600))
            .unwrap();
        bot.handle_mesh_packet(1, &telemetry(1)).await;
        assert!(texts(&bot).is_empty());
    }

    #[tokio::test]
    async fn grace_period_defers_live_welcome_and_leaves_row_untouched() {
        let bot = bot_with_welcome(30);
        bot.startup_state.mark_connected_and_reset();

        bot.handle_mesh_packet(1, &telemetry(1)).await;
        bot.handle_mesh_packet(1, &telemetry(2)).await;
        assert!(bot.db.is_node_new(NODE).unwrap());
        assert!(texts(&bot).is_empty());

        bot.dispatch_deferred_events(1).await;
        assert_eq!(texts(&bot), vec!["Welcome, friend!".to_string()]);
        assert!(!bot.db.is_node_new(NODE).unwrap());
    }

    #[tokio::test]
    async fn own_node_and_node_zero_are_not_recorded() {
        let bot = bot_with_welcome(0);
        let mut own = telemetry(1);
        own.from = 7;
        let mut zero = telemetry(2);
        zero.from = 0;
        bot.handle_mesh_packet(7, &own).await;
        bot.handle_mesh_packet(7, &zero).await;
        assert!(bot.db.is_node_new(7).unwrap());
        assert!(bot.db.is_node_new(0).unwrap());
    }

    #[tokio::test]
    async fn mqtt_hearing_does_not_hide_a_node_heard_by_rf() {
        let bot = bot_with_welcome(0);
        bot.handle_mesh_packet(1, &telemetry(1)).await;
        let mut via_mqtt = telemetry(2);
        via_mqtt.via_mqtt = true;
        bot.handle_mesh_packet(1, &via_mqtt).await;

        let nodes = bot
            .db
            .dashboard_nodes(0, crate::db::MqttFilter::LocalOnly)
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert!(!nodes[0].via_mqtt);
        assert!(nodes[0].last_rf_seen.is_some());
    }

    #[tokio::test]
    async fn node_heard_only_via_mqtt_is_mqtt_and_not_probed() {
        let bot = bot_with_welcome(0);
        let mut via_mqtt = telemetry(1);
        via_mqtt.via_mqtt = true;
        bot.handle_mesh_packet(1, &via_mqtt).await;
        let nodes = bot
            .db
            .dashboard_nodes(0, crate::db::MqttFilter::MqttOnly)
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert!(bot
            .db
            .recent_rf_nodes_missing_hops(3600, Some(1), 10)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn undecoded_packet_refreshes_known_node_only() {
        let bot = bot_with_welcome(0);
        let now = Utc::now().timestamp();
        bot.db
            .record_node_heard(NODE, "ALC", "Alice", false, Some(now - 3600))
            .unwrap();
        let encrypted = |from| MeshPacket {
            from,
            to: u32::MAX,
            id: 5,
            payload_variant: Some(mesh_packet::PayloadVariant::Encrypted(vec![1, 2, 3])),
            ..Default::default()
        };
        assert!(!bot.handle_mesh_packet(1, &encrypted(NODE)).await);
        assert!(last_seen(&bot) >= now);
        assert!(!bot.handle_mesh_packet(1, &encrypted(0xdead_beef)).await);
        assert!(bot.db.is_node_new(0xdead_beef).unwrap());
    }

    #[tokio::test]
    async fn undecoded_packet_does_not_erase_an_absence() {
        let bot = bot_with_welcome(0);
        let now = Utc::now().timestamp();
        bot.db
            .record_node_heard(NODE, "ALC", "Alice", false, Some(now - 100 * 3600))
            .unwrap();
        let encrypted = MeshPacket {
            from: NODE,
            to: u32::MAX,
            id: 5,
            payload_variant: Some(mesh_packet::PayloadVariant::Encrypted(vec![1])),
            ..Default::default()
        };
        bot.handle_mesh_packet(1, &encrypted).await;
        bot.handle_mesh_packet(1, &telemetry(6)).await;
        assert_eq!(texts(&bot), vec!["Back, Alice!".to_string()]);
    }
}
