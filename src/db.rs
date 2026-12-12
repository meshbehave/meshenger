use chrono::Utc;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::path::Path;
use std::sync::Mutex;

#[cfg(test)]
use crate::util::parse_node_id;

/// An RF hearing newer than this keeps a node classified as local even when MQTT also
/// carries it.
const RF_RECENT_SECS: i64 = 24 * 3600;

/// Per-node lookups on idx_packets_rf_last_seen and idx_packets_rf_hops_lookup. A window
/// function over every packet costs seconds on millions of rows.
const LAST_RF_SEEN_SQL: &str = "(SELECT p.timestamp FROM packets p
        WHERE p.from_node = n.node_id AND p.direction = 'in' AND p.via_mqtt = 0
        ORDER BY p.timestamp DESC, p.id DESC LIMIT 1)";

const LAST_HOP_SQL: &str = "(SELECT p.hop_count FROM packets p
        WHERE p.from_node = n.node_id AND p.direction = 'in' AND p.via_mqtt = 0
          AND p.hop_count IS NOT NULL
        ORDER BY p.timestamp DESC, p.id DESC LIMIT 1)";

/// Served as a covering scan by idx_packets_rf_hops_stats.
const RF_HOPS_OF_NODE_SQL: &str = "p.from_node = n.node_id AND p.direction = 'in'
        AND p.via_mqtt = 0 AND p.hop_count IS NOT NULL";

/// Time bucket label in local time. `?2` is the offset from UTC in seconds, so labels
/// follow the configured timezone even when the host (or container) runs on UTC.
fn bucket_expr(hours: u32) -> &'static str {
    if hours > 48 {
        "strftime('%Y-%m-%d', timestamp + ?2, 'unixepoch')"
    } else {
        "strftime('%Y-%m-%d %H:00', timestamp + ?2, 'unixepoch')"
    }
}

#[derive(Debug, Clone, Copy)]
pub enum MqttFilter {
    All,
    LocalOnly,
    MqttOnly,
}

impl MqttFilter {
    pub fn from_str(s: &str) -> Self {
        match s {
            "local" => MqttFilter::LocalOnly,
            "mqtt_only" => MqttFilter::MqttOnly,
            _ => MqttFilter::All,
        }
    }

    fn sql_clause(&self) -> &'static str {
        match self {
            MqttFilter::All => "",
            MqttFilter::LocalOnly => " AND via_mqtt = 0",
            MqttFilter::MqttOnly => " AND via_mqtt = 1",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct DashboardOverview {
    pub node_count: u64,
    pub messages_in: u64,
    pub messages_out: u64,
    pub packets_in: u64,
    pub packets_out: u64,
    pub bot_name: String,
}

#[derive(Debug, Serialize)]
pub struct DashboardNode {
    pub node_id: String,
    pub short_name: String,
    pub long_name: String,
    pub last_seen: i64,
    pub last_rf_seen: Option<i64>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub via_mqtt: bool,
    pub last_hop: Option<u32>,
    pub min_hop: Option<u32>,
    pub avg_hop: Option<f64>,
    pub hop_samples: u32,
}

#[derive(Debug, Serialize)]
pub struct ThroughputBucket {
    pub hour: String,
    pub incoming: u64,
    pub outgoing: u64,
}

#[derive(Debug, Serialize)]
pub struct DistributionBucket {
    pub label: String,
    pub count: u64,
}

#[derive(Debug, Serialize)]
pub struct TracerouteRequester {
    pub node_id: String,
    pub short_name: String,
    pub long_name: String,
    pub request_count: u64,
    pub last_request: i64,
    pub via_mqtt: bool,
}

#[derive(Debug, Serialize)]
pub struct TracerouteEvent {
    pub timestamp: i64,
    pub from_node: String,
    pub from_short_name: String,
    pub from_long_name: String,
    pub to_node: String,
    pub to_short_name: String,
    pub to_long_name: String,
    pub via_mqtt: bool,
    pub hop_count: Option<u32>,
    pub hop_start: Option<u32>,
    pub rssi: Option<i32>,
    pub snr: Option<f32>,
}

#[derive(Debug, Serialize)]
pub struct TracerouteDestinationSummary {
    pub destination_node: String,
    pub destination_short_name: String,
    pub destination_long_name: String,
    pub requests: u64,
    pub unique_requesters: u64,
    pub last_seen: i64,
    pub rf_count: u64,
    pub mqtt_count: u64,
    pub avg_hops: Option<f64>,
}

pub struct Db {
    conn: Mutex<Connection>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Node {
    pub node_id: u32,
    pub short_name: String,
    pub long_name: String,
    pub first_seen: i64,
    pub last_seen: i64,
    pub last_welcomed: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NodeWithHop {
    pub node_id: u32,
    pub short_name: String,
    pub long_name: String,
    pub last_seen: i64,
    pub last_hop: Option<u32>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let conn = Connection::open(path)?;
        // WAL mode: reads never block writes; persists across reconnects.
        // synchronous=NORMAL: safe with WAL (no data loss on OS crash).
        // optimize: update query planner stats for tables changed since last run.
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA optimize;",
        )?;
        let db = Self {
            conn: Mutex::new(conn),
        };
        db.init_schema()?;
        Ok(db)
    }

    /// Run PRAGMA optimize to update query planner statistics.
    /// Safe to call periodically on a live connection — only analyzes tables
    /// that have changed significantly since the last run.
    pub fn optimize(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("PRAGMA optimize;")?;
        Ok(())
    }

    fn init_schema(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS nodes (
                node_id        INTEGER PRIMARY KEY,
                short_name     TEXT NOT NULL DEFAULT '',
                long_name      TEXT NOT NULL DEFAULT '',
                first_seen     INTEGER NOT NULL,
                last_seen      INTEGER NOT NULL,
                last_welcomed  INTEGER,
                latitude       REAL,
                longitude      REAL,
                via_mqtt       INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS packets (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp  INTEGER NOT NULL,
                from_node  INTEGER NOT NULL,
                to_node    INTEGER,
                channel    INTEGER NOT NULL,
                text       TEXT NOT NULL,
                direction  TEXT NOT NULL,
                via_mqtt   INTEGER NOT NULL DEFAULT 0,
                rssi       INTEGER,
                snr        REAL,
                hop_count  INTEGER,
                hop_start  INTEGER,
                mesh_packet_id INTEGER,
                packet_type TEXT NOT NULL DEFAULT 'text'
            );

            CREATE TABLE IF NOT EXISTS mail (
                id         INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp  INTEGER NOT NULL,
                from_node  INTEGER NOT NULL,
                to_node    INTEGER NOT NULL,
                body       TEXT NOT NULL,
                read       INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_packets_rf_hops_lookup
            ON packets (from_node, direction, via_mqtt, timestamp DESC, id DESC)
            WHERE hop_count IS NOT NULL;

            CREATE INDEX IF NOT EXISTS idx_packets_rf_last_seen
            ON packets (from_node, direction, via_mqtt, timestamp DESC, id DESC);

            CREATE INDEX IF NOT EXISTS idx_packets_rf_hops_stats
            ON packets (direction, via_mqtt, from_node, hop_count)
            WHERE hop_count IS NOT NULL;

            -- Windowed hop queries: a covering range scan on timestamp.
            CREATE INDEX IF NOT EXISTS idx_packets_hops_window
            ON packets (direction, timestamp, via_mqtt, from_node, hop_count)
            WHERE hop_count IS NOT NULL;",
        )?;

        let has_mesh_packet_id: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('packets') WHERE name = 'mesh_packet_id'",
            [],
            |row| row.get(0),
        )?;
        if has_mesh_packet_id == 0 {
            conn.execute("ALTER TABLE packets ADD COLUMN mesh_packet_id INTEGER", [])?;
        }

        let has_last_rf_seen: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('nodes') WHERE name = 'last_rf_seen'",
            [],
            |row| row.get(0),
        )?;
        if has_last_rf_seen == 0 {
            conn.execute("ALTER TABLE nodes ADD COLUMN last_rf_seen INTEGER", [])?;
            // Seed from logged packets so existing nodes stay eligible for probes
            // right after the upgrade.
            conn.execute(
                "UPDATE nodes SET last_rf_seen = (
                    SELECT p.timestamp FROM packets p
                    WHERE p.from_node = nodes.node_id
                      AND p.direction = 'in' AND p.via_mqtt = 0
                    ORDER BY p.timestamp DESC, p.id DESC
                    LIMIT 1
                )",
                [],
            )?;
            // last_seen was frozen by the same bug; repair it before any welcome decision
            // reads it.
            conn.execute(
                "UPDATE nodes SET last_seen = MAX(last_seen, COALESCE((
                    SELECT MAX(p.timestamp) FROM packets p
                    WHERE p.from_node = nodes.node_id AND p.direction = 'in'
                ), 0))",
                [],
            )?;
        }

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS traceroute_sessions (
                id                 INTEGER PRIMARY KEY AUTOINCREMENT,
                trace_key          TEXT NOT NULL UNIQUE,
                first_seen         INTEGER NOT NULL,
                last_seen          INTEGER NOT NULL,
                src_node           INTEGER NOT NULL,
                dst_node           INTEGER,
                via_mqtt           INTEGER NOT NULL DEFAULT 0,
                request_hops       INTEGER,
                request_hop_start  INTEGER,
                response_hops      INTEGER,
                response_hop_start INTEGER,
                request_packet_id  INTEGER,
                response_packet_id INTEGER,
                status             TEXT NOT NULL DEFAULT 'observed',
                sample_count       INTEGER NOT NULL DEFAULT 1,
                FOREIGN KEY(request_packet_id) REFERENCES packets(id) ON DELETE SET NULL,
                FOREIGN KEY(response_packet_id) REFERENCES packets(id) ON DELETE SET NULL
            );

            CREATE TABLE IF NOT EXISTS traceroute_session_hops (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id    INTEGER NOT NULL,
                direction     TEXT NOT NULL,
                hop_index     INTEGER NOT NULL,
                node_id       INTEGER NOT NULL,
                observed_at   INTEGER NOT NULL,
                packet_id_ref INTEGER,
                source_kind   TEXT NOT NULL DEFAULT 'route',
                FOREIGN KEY(session_id) REFERENCES traceroute_sessions(id) ON DELETE CASCADE,
                FOREIGN KEY(packet_id_ref) REFERENCES packets(id) ON DELETE SET NULL
            );

            CREATE INDEX IF NOT EXISTS idx_tr_sessions_last_seen
            ON traceroute_sessions (last_seen DESC, id DESC);

            CREATE INDEX IF NOT EXISTS idx_tr_sessions_src_dst
            ON traceroute_sessions (src_node, dst_node, last_seen DESC);

            CREATE INDEX IF NOT EXISTS idx_tr_hops_session
            ON traceroute_session_hops (session_id, direction, hop_index);

            CREATE INDEX IF NOT EXISTS idx_tr_hops_packet_ref
            ON traceroute_session_hops (packet_id_ref);",
        )?;

        Ok(())
    }

    #[cfg(test)]
    pub fn upsert_node(
        &self,
        node_id: u32,
        short_name: &str,
        long_name: &str,
        via_mqtt: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.record_node_heard(
            node_id,
            short_name,
            long_name,
            via_mqtt,
            Some(Utc::now().timestamp()),
        )
    }

    /// Upserts a node whose activity was last observed at `heard_at` (epoch seconds).
    /// `last_seen` never moves backwards, and stays untouched when `heard_at` is `None`;
    /// a brand-new node with no timestamp is stamped with the current time.
    ///
    /// `last_rf_seen` advances only for non-MQTT hearings that carry a timestamp. The
    /// `via_mqtt` flag is derived from it: an RF hearing clears the flag, an MQTT hearing
    /// sets it only when the node has no RF hearing in the last 24 h.
    pub fn record_node_heard(
        &self,
        node_id: u32,
        short_name: &str,
        long_name: &str,
        via_mqtt: bool,
        heard_at: Option<i64>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().timestamp();
        let heard_at = heard_at.map(|t| t.min(now));
        conn.execute(
            "INSERT INTO nodes (node_id, short_name, long_name, first_seen, last_seen, via_mqtt, last_rf_seen)
             VALUES (?1, ?2, ?3, COALESCE(?4, ?5), COALESCE(?4, ?5), ?6,
                     CASE WHEN ?6 = 0 THEN ?4 ELSE NULL END)
             ON CONFLICT(node_id) DO UPDATE SET
                short_name = CASE WHEN ?2 != '' THEN ?2 ELSE short_name END,
                long_name  = CASE WHEN ?3 != '' THEN ?3 ELSE long_name END,
                last_seen  = CASE WHEN ?4 IS NULL THEN last_seen ELSE MAX(last_seen, ?4) END,
                last_rf_seen = CASE WHEN ?6 = 0 AND ?4 IS NOT NULL
                                    THEN MAX(COALESCE(last_rf_seen, 0), ?4)
                                    ELSE last_rf_seen END,
                via_mqtt   = CASE WHEN ?6 = 0 AND ?4 IS NOT NULL AND ?4 >= ?5 - ?7 THEN 0
                                  WHEN ?6 = 1 AND (last_rf_seen IS NULL OR last_rf_seen < ?5 - ?7) THEN 1
                                  ELSE via_mqtt END",
            params![
                node_id as i64,
                short_name,
                long_name,
                heard_at,
                now,
                via_mqtt as i64,
                RF_RECENT_SECS
            ],
        )?;
        Ok(())
    }

    /// Creates a row for the node if missing, and fills in non-empty names. Leaves
    /// `last_seen`, `last_rf_seen` and `via_mqtt` of an existing row alone.
    pub fn ensure_node(
        &self,
        node_id: u32,
        short_name: &str,
        long_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().timestamp();
        conn.execute(
            "INSERT INTO nodes (node_id, short_name, long_name, first_seen, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(node_id) DO UPDATE SET
                short_name = CASE WHEN ?2 != '' THEN ?2 ELSE short_name END,
                long_name  = CASE WHEN ?3 != '' THEN ?3 ELSE long_name END",
            params![node_id as i64, short_name, long_name, now],
        )?;
        Ok(())
    }

    /// `last_seen` of a stored node, or `None` when the node is unknown.
    pub fn node_last_seen(
        &self,
        node_id: u32,
    ) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        match conn.query_row(
            "SELECT last_seen FROM nodes WHERE node_id = ?1",
            params![node_id as i64],
            |row| row.get(0),
        ) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Stored `(short_name, long_name)` of a node, empty when unknown.
    pub fn node_names(
        &self,
        node_id: u32,
    ) -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        match conn.query_row(
            "SELECT short_name, long_name FROM nodes WHERE node_id = ?1",
            params![node_id as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ) {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok((String::new(), String::new())),
            Err(e) => Err(e.into()),
        }
    }

    pub fn is_node_new(
        &self,
        node_id: u32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE node_id = ?1",
            params![node_id as i64],
            |row| row.get(0),
        )?;
        Ok(count == 0)
    }

    pub fn is_node_absent(
        &self,
        node_id: u32,
        threshold_hours: u64,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let threshold = Utc::now().timestamp() - (threshold_hours as i64 * 3600);
        let result: Result<i64, _> = conn.query_row(
            "SELECT MAX(last_seen, COALESCE(last_welcomed, 0)) FROM nodes WHERE node_id = ?1",
            params![node_id as i64],
            |row| row.get(0),
        );
        match result {
            Ok(last_activity) => Ok(last_activity < threshold),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    pub fn mark_welcomed(
        &self,
        node_id: u32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().timestamp();
        conn.execute(
            "UPDATE nodes SET last_welcomed = ?1 WHERE node_id = ?2",
            params![now, node_id as i64],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn get_all_nodes(&self) -> Result<Vec<Node>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT node_id, short_name, long_name, first_seen, last_seen, last_welcomed
             FROM nodes ORDER BY last_seen DESC",
        )?;
        let nodes = stmt
            .query_map([], |row| {
                Ok(Node {
                    node_id: row.get::<_, i64>(0)? as u32,
                    short_name: row.get(1)?,
                    long_name: row.get(2)?,
                    first_seen: row.get(3)?,
                    last_seen: row.get(4)?,
                    last_welcomed: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(nodes)
    }

    pub fn get_recent_nodes_with_last_hop(
        &self,
        limit: usize,
    ) -> Result<Vec<NodeWithHop>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT
                n.node_id,
                n.short_name,
                n.long_name,
                n.last_seen,
                (
                    SELECT p.hop_count
                    FROM packets p
                    WHERE p.from_node = n.node_id
                      AND p.direction = 'in'
                      AND p.via_mqtt = 0
                      AND p.hop_count IS NOT NULL
                    ORDER BY p.timestamp DESC, p.id DESC
                    LIMIT 1
                ) AS last_hop
             FROM nodes n
             ORDER BY n.last_seen DESC
             LIMIT ?1",
        )?;
        let nodes = stmt
            .query_map(params![limit as i64], |row| {
                Ok(NodeWithHop {
                    node_id: row.get::<_, i64>(0)? as u32,
                    short_name: row.get(1)?,
                    long_name: row.get(2)?,
                    last_seen: row.get(3)?,
                    last_hop: row.get::<_, Option<i64>>(4)?.map(|h| h as u32),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(nodes)
    }

    pub fn get_node_name(
        &self,
        node_id: u32,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let result: Result<(String, String), _> = conn.query_row(
            "SELECT long_name, short_name FROM nodes WHERE node_id = ?1",
            params![node_id as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );
        match result {
            Ok((long, short)) => {
                if !long.is_empty() {
                    Ok(long)
                } else if !short.is_empty() {
                    Ok(short)
                } else {
                    Ok(format!("!{:08x}", node_id))
                }
            }
            Err(_) => Ok(format!("!{:08x}", node_id)),
        }
    }

    pub fn update_position(
        &self,
        node_id: u32,
        lat: f64,
        lon: f64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE nodes SET latitude = ?1, longitude = ?2 WHERE node_id = ?3",
            params![lat, lon, node_id as i64],
        )?;
        Ok(())
    }

    pub fn purge_nodes_not_seen_within(
        &self,
        max_age_secs: u64,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        let max_age_secs = i64::try_from(max_age_secs)
            .map_err(|_| "max_age_secs too large for timestamp arithmetic")?;
        let cutoff = Utc::now().timestamp() - max_age_secs;
        let conn = self.conn.lock().unwrap();
        let deleted = conn.execute("DELETE FROM nodes WHERE last_seen < ?1", params![cutoff])?;
        Ok(deleted)
    }

    pub fn get_node_position(
        &self,
        node_id: u32,
    ) -> Result<Option<(f64, f64)>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let result: Result<(Option<f64>, Option<f64>), _> = conn.query_row(
            "SELECT latitude, longitude FROM nodes WHERE node_id = ?1",
            params![node_id as i64],
            |row| Ok((row.get(0)?, row.get(1)?)),
        );
        match result {
            Ok((Some(lat), Some(lon))) if lat != 0.0 || lon != 0.0 => Ok(Some((lat, lon))),
            _ => Ok(None),
        }
    }

    pub fn message_count(
        &self,
        direction: &str,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM packets WHERE direction = ?1",
            params![direction],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    pub fn node_count(&self) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM nodes", [], |row| row.get(0))?;
        Ok(count as u64)
    }

    #[cfg(test)]
    pub fn find_node_by_name(
        &self,
        name: &str,
    ) -> Result<Option<u32>, Box<dyn std::error::Error + Send + Sync>> {
        // Try parsing as node ID (hex with/without prefix, or decimal)
        if let Some(id) = parse_node_id(name) {
            let conn = self.conn.lock().unwrap();
            let exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM nodes WHERE node_id = ?1",
                params![id as i64],
                |row| row.get(0),
            )?;
            if exists > 0 {
                return Ok(Some(id));
            }
        }

        // Try matching by short_name or long_name (case-insensitive)
        let conn = self.conn.lock().unwrap();
        let result: Result<i64, _> = conn.query_row(
            "SELECT node_id FROM nodes WHERE lower(short_name) = lower(?1) OR lower(long_name) = lower(?1) LIMIT 1",
            params![name],
            |row| row.get(0),
        );
        match result {
            Ok(id) => Ok(Some(id as u32)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Return up to `limit` most recently seen RF nodes missing inbound RF hop metadata.
    pub fn recent_rf_nodes_missing_hops(
        &self,
        max_age_secs: u64,
        exclude_node_id: Option<u32>,
        limit: usize,
    ) -> Result<Vec<u32>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = Utc::now().timestamp() - (max_age_secs as i64);
        let exclude = exclude_node_id.unwrap_or(0) as i64;
        let mut stmt = conn.prepare(
            "SELECT n.node_id
             FROM nodes n
             WHERE n.last_rf_seen > ?1
               AND (?2 = 0 OR n.node_id != ?2)
               AND NOT EXISTS (
                   SELECT 1
                   FROM packets p
                   WHERE p.from_node = n.node_id
                     AND p.direction = 'in'
                     AND p.via_mqtt = 0
                     AND p.hop_count IS NOT NULL
               )
             ORDER BY n.last_rf_seen DESC
             LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![since, exclude, limit as i64], |row| {
                row.get::<_, i64>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().map(|id| id as u32).collect())
    }

    // --- Packet logging ---

    #[allow(clippy::too_many_arguments)]
    fn log_packet_inner(
        &self,
        from_node: u32,
        to_node: Option<u32>,
        channel: u32,
        text: &str,
        direction: &str,
        via_mqtt: bool,
        rssi: Option<i32>,
        snr: Option<f32>,
        hop_count: Option<u32>,
        hop_start: Option<u32>,
        mesh_packet_id: Option<u32>,
        packet_type: &str,
    ) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().timestamp();
        conn.execute(
            "INSERT INTO packets (timestamp, from_node, to_node, channel, text, direction, via_mqtt, rssi, snr, hop_count, hop_start, mesh_packet_id, packet_type)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                now,
                from_node as i64,
                to_node.map(|n| n as i64),
                channel as i64,
                text,
                direction,
                via_mqtt as i64,
                rssi,
                snr,
                hop_count.map(|h| h as i64),
                hop_start.map(|h| h as i64),
                mesh_packet_id.map(|m| m as i64),
                packet_type,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn log_packet(
        &self,
        from_node: u32,
        to_node: Option<u32>,
        channel: u32,
        text: &str,
        direction: &str,
        via_mqtt: bool,
        rssi: Option<i32>,
        snr: Option<f32>,
        hop_count: Option<u32>,
        hop_start: Option<u32>,
        packet_type: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.log_packet_inner(
            from_node,
            to_node,
            channel,
            text,
            direction,
            via_mqtt,
            rssi,
            snr,
            hop_count,
            hop_start,
            None,
            packet_type,
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn log_packet_with_mesh_id(
        &self,
        from_node: u32,
        to_node: Option<u32>,
        channel: u32,
        text: &str,
        direction: &str,
        via_mqtt: bool,
        rssi: Option<i32>,
        snr: Option<f32>,
        hop_count: Option<u32>,
        hop_start: Option<u32>,
        mesh_packet_id: Option<u32>,
        packet_type: &str,
    ) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
        self.log_packet_inner(
            from_node,
            to_node,
            channel,
            text,
            direction,
            via_mqtt,
            rssi,
            snr,
            hop_count,
            hop_start,
            mesh_packet_id,
            packet_type,
        )
    }

    // --- Dashboard queries ---

    pub fn dashboard_overview(
        &self,
        hours: u32,
        filter: MqttFilter,
        bot_name: &str,
    ) -> Result<DashboardOverview, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        let mqtt_clause = filter.sql_clause();

        // The same window and MQTT filter as the other cards. via_mqtt is a column of
        // both tables, so the filter clause applies to nodes as well.
        let query_nodes = format!(
            "SELECT COUNT(*) FROM nodes WHERE last_seen > ?1{}",
            mqtt_clause
        );
        let node_count: i64 = conn.query_row(&query_nodes, params![since], |row| row.get(0))?;

        // Text messages only
        let query_msg_in = format!(
            "SELECT COUNT(*) FROM packets WHERE direction = 'in' AND packet_type = 'text' AND timestamp > ?1{}",
            mqtt_clause
        );
        let messages_in: i64 = conn.query_row(&query_msg_in, params![since], |row| row.get(0))?;

        let query_msg_out = format!(
            "SELECT COUNT(*) FROM packets WHERE direction = 'out' AND packet_type = 'text' AND timestamp > ?1{}",
            mqtt_clause
        );
        let messages_out: i64 = conn.query_row(&query_msg_out, params![since], |row| row.get(0))?;

        // All packet types
        let query_pkt_in = format!(
            "SELECT COUNT(*) FROM packets WHERE direction = 'in' AND timestamp > ?1{}",
            mqtt_clause
        );
        let packets_in: i64 = conn.query_row(&query_pkt_in, params![since], |row| row.get(0))?;

        let query_pkt_out = format!(
            "SELECT COUNT(*) FROM packets WHERE direction = 'out' AND timestamp > ?1{}",
            mqtt_clause
        );
        let packets_out: i64 = conn.query_row(&query_pkt_out, params![since], |row| row.get(0))?;

        Ok(DashboardOverview {
            node_count: node_count as u64,
            messages_in: messages_in as u64,
            messages_out: messages_out as u64,
            packets_in: packets_in as u64,
            packets_out: packets_out as u64,
            bot_name: bot_name.to_string(),
        })
    }

    pub fn dashboard_nodes(
        &self,
        hours: u32,
        filter: MqttFilter,
    ) -> Result<Vec<DashboardNode>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        let where_clause = match filter {
            MqttFilter::All => String::new(),
            MqttFilter::LocalOnly => " WHERE n.via_mqtt = 0".to_string(),
            MqttFilter::MqttOnly => " WHERE n.via_mqtt = 1".to_string(),
        };

        let query = format!(
            "WITH rf_stats AS (
                SELECT
                    from_node,
                    MIN(hop_count) AS min_hop,
                    AVG(hop_count) AS avg_hop,
                    COUNT(*) AS hop_samples
                FROM packets
                WHERE direction = 'in' AND via_mqtt = 0 AND hop_count IS NOT NULL
                  AND timestamp > ?1
                GROUP BY from_node
             )
             SELECT
                n.node_id, n.short_name, n.long_name, n.last_seen,
                {last_rf_seen} AS last_rf_seen,
                n.latitude, n.longitude, n.via_mqtt,
                {last_hop} AS last_hop,
                rs.min_hop,
                rs.avg_hop,
                COALESCE(rs.hop_samples, 0) AS hop_samples
             FROM nodes n
             LEFT JOIN rf_stats rs ON rs.from_node = n.node_id
             {where_clause} ORDER BY n.last_seen DESC, n.node_id",
            last_rf_seen = LAST_RF_SEEN_SQL,
            last_hop = LAST_HOP_SQL,
        );
        let mut stmt = conn.prepare(&query)?;
        let nodes = stmt
            .query_map(params![since], |row| {
                let nid: i64 = row.get(0)?;
                let via_mqtt_val: i64 = row.get(7)?;
                let last_hop: Option<i64> = row.get(8)?;
                let min_hop: Option<i64> = row.get(9)?;
                let avg_hop: Option<f64> = row.get(10)?;
                let hop_samples: i64 = row.get(11)?;
                Ok(DashboardNode {
                    node_id: format!("!{:08x}", nid as u32),
                    short_name: row.get(1)?,
                    long_name: row.get(2)?,
                    last_seen: row.get(3)?,
                    last_rf_seen: row.get(4)?,
                    latitude: row.get(5)?,
                    longitude: row.get(6)?,
                    via_mqtt: via_mqtt_val != 0,
                    last_hop: last_hop.map(|h| h as u32),
                    min_hop: min_hop.map(|h| h as u32),
                    avg_hop,
                    hop_samples: hop_samples as u32,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(nodes)
    }

    /// Throughput of text messages only (existing chart).
    pub fn dashboard_throughput(
        &self,
        hours: u32,
        filter: MqttFilter,
        tz_offset_minutes: i32,
    ) -> Result<Vec<ThroughputBucket>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        let bucket_expr = bucket_expr(hours);
        let tz_offset_secs = i64::from(tz_offset_minutes.clamp(-14 * 60, 14 * 60)) * 60;

        let query = format!(
            "SELECT
                {bucket} AS bucket,
                SUM(CASE WHEN direction = 'in' THEN 1 ELSE 0 END) AS incoming,
                SUM(CASE WHEN direction = 'out' THEN 1 ELSE 0 END) AS outgoing
             FROM packets
             WHERE packet_type = 'text' AND timestamp > ?1{mqtt}
             GROUP BY bucket
             ORDER BY bucket",
            bucket = bucket_expr,
            mqtt = filter.sql_clause()
        );
        let mut stmt = conn.prepare(&query)?;
        let buckets = stmt
            .query_map(params![since, tz_offset_secs], |row| {
                Ok(ThroughputBucket {
                    hour: row.get(0)?,
                    incoming: row.get::<_, i64>(1)? as u64,
                    outgoing: row.get::<_, i64>(2)? as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(buckets)
    }

    /// Throughput of all or filtered packet types.
    pub fn dashboard_packet_throughput(
        &self,
        hours: u32,
        filter: MqttFilter,
        packet_types: Option<&[String]>,
        tz_offset_minutes: i32,
    ) -> Result<Vec<ThroughputBucket>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        let bucket_expr = bucket_expr(hours);
        let tz_offset_secs = i64::from(tz_offset_minutes.clamp(-14 * 60, 14 * 60)) * 60;

        const VALID_PACKET_TYPES: &[&str] = &[
            "text",
            "position",
            "telemetry",
            "nodeinfo",
            "traceroute",
            "neighborinfo",
            "routing",
            "other",
        ];

        let type_clause = match packet_types {
            Some(types) if !types.is_empty() => {
                let safe: Vec<&&str> = types
                    .iter()
                    .filter_map(|t| VALID_PACKET_TYPES.iter().find(|&&v| v == t.as_str()))
                    .collect();
                if safe.is_empty() {
                    return Ok(vec![]);
                }
                let placeholders: Vec<String> = safe.iter().map(|t| format!("'{}'", t)).collect();
                format!(" AND packet_type IN ({})", placeholders.join(","))
            }
            _ => String::new(),
        };

        let query = format!(
            "SELECT
                {bucket} AS bucket,
                SUM(CASE WHEN direction = 'in' THEN 1 ELSE 0 END) AS incoming,
                SUM(CASE WHEN direction = 'out' THEN 1 ELSE 0 END) AS outgoing
             FROM packets
             WHERE timestamp > ?1{mqtt}{types}
             GROUP BY bucket
             ORDER BY bucket",
            bucket = bucket_expr,
            mqtt = filter.sql_clause(),
            types = type_clause,
        );
        let mut stmt = conn.prepare(&query)?;
        let buckets = stmt
            .query_map(params![since, tz_offset_secs], |row| {
                Ok(ThroughputBucket {
                    hour: row.get(0)?,
                    incoming: row.get::<_, i64>(1)? as u64,
                    outgoing: row.get::<_, i64>(2)? as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(buckets)
    }

    pub fn dashboard_rssi(
        &self,
        hours: u32,
        filter: MqttFilter,
    ) -> Result<Vec<DistributionBucket>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        // Bucket RSSI into 10 dBm ranges
        let query = format!(
            "SELECT
                (rssi / 10) * 10 AS bucket,
                COUNT(*) AS cnt
             FROM packets
             WHERE direction = 'in' AND rssi IS NOT NULL AND timestamp > ?1{}
             GROUP BY bucket
             ORDER BY bucket",
            filter.sql_clause()
        );
        let mut stmt = conn.prepare(&query)?;
        let buckets = stmt
            .query_map(params![since], |row| {
                let bucket: i32 = row.get(0)?;
                Ok(DistributionBucket {
                    label: format!("{} dBm", bucket),
                    count: row.get::<_, i64>(1)? as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(buckets)
    }

    pub fn dashboard_snr(
        &self,
        hours: u32,
        filter: MqttFilter,
    ) -> Result<Vec<DistributionBucket>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        // Bucket SNR into 2.5 dB ranges
        let query = format!(
            "SELECT
                CAST(ROUND(snr / 2.5) * 2.5 AS TEXT) AS bucket,
                COUNT(*) AS cnt
             FROM packets
             WHERE direction = 'in' AND snr IS NOT NULL AND timestamp > ?1{}
             GROUP BY bucket
             ORDER BY CAST(bucket AS REAL)",
            filter.sql_clause()
        );
        let mut stmt = conn.prepare(&query)?;
        let buckets = stmt
            .query_map(params![since], |row| {
                let bucket: String = row.get(0)?;
                Ok(DistributionBucket {
                    label: format!("{} dB", bucket),
                    count: row.get::<_, i64>(1)? as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(buckets)
    }

    pub fn dashboard_hops(
        &self,
        hours: u32,
        filter: MqttFilter,
    ) -> Result<Vec<DistributionBucket>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        let query = format!(
            "SELECT
                hop_count,
                COUNT(*) AS cnt
             FROM packets
             WHERE direction = 'in' AND hop_count IS NOT NULL AND timestamp > ?1{}
             GROUP BY hop_count
             ORDER BY hop_count",
            filter.sql_clause()
        );
        let mut stmt = conn.prepare(&query)?;
        let buckets = stmt
            .query_map(params![since], |row| {
                let hops: i32 = row.get(0)?;
                Ok(DistributionBucket {
                    label: format!("{} hop{}", hops, if hops == 1 { "" } else { "s" }),
                    count: row.get::<_, i64>(1)? as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(buckets)
    }

    pub fn dashboard_positions(
        &self,
    ) -> Result<Vec<DashboardNode>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT
                    n.node_id, n.short_name, n.long_name, n.last_seen,
                    {last_rf_seen} AS last_rf_seen,
                    n.latitude, n.longitude, n.via_mqtt,
                    {last_hop} AS last_hop,
                    (SELECT MIN(p.hop_count) FROM packets p WHERE {rf_hops}) AS min_hop,
                    (SELECT AVG(p.hop_count) FROM packets p WHERE {rf_hops}) AS avg_hop,
                    (SELECT COUNT(*) FROM packets p WHERE {rf_hops}) AS hop_samples
                 FROM nodes n
                 WHERE n.latitude IS NOT NULL AND n.longitude IS NOT NULL
                   AND (n.latitude != 0.0 OR n.longitude != 0.0)
                 ORDER BY n.last_seen DESC, n.node_id",
            last_rf_seen = LAST_RF_SEEN_SQL,
            last_hop = LAST_HOP_SQL,
            rf_hops = RF_HOPS_OF_NODE_SQL,
        ))?;
        let nodes = stmt
            .query_map([], |row| {
                let nid: i64 = row.get(0)?;
                let via_mqtt_val: i64 = row.get(7)?;
                let last_hop: Option<i64> = row.get(8)?;
                let min_hop: Option<i64> = row.get(9)?;
                let avg_hop: Option<f64> = row.get(10)?;
                let hop_samples: i64 = row.get(11)?;
                Ok(DashboardNode {
                    node_id: format!("!{:08x}", nid as u32),
                    short_name: row.get(1)?,
                    long_name: row.get(2)?,
                    last_seen: row.get(3)?,
                    last_rf_seen: row.get(4)?,
                    latitude: row.get(5)?,
                    longitude: row.get(6)?,
                    via_mqtt: via_mqtt_val != 0,
                    last_hop: last_hop.map(|h| h as u32),
                    min_hop: min_hop.map(|h| h as u32),
                    avg_hop,
                    hop_samples: hop_samples as u32,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(nodes)
    }

    pub fn dashboard_traceroute_requesters(
        &self,
        target_node: u32,
        hours: u32,
        filter: MqttFilter,
    ) -> Result<Vec<TracerouteRequester>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        let mqtt_clause = match filter {
            MqttFilter::All => "",
            MqttFilter::LocalOnly => " AND p.via_mqtt = 0",
            MqttFilter::MqttOnly => " AND p.via_mqtt = 1",
        };

        let query = format!(
            "SELECT
                p.from_node,
                COALESCE(n.short_name, '') AS short_name,
                COALESCE(n.long_name, '') AS long_name,
                COUNT(*) AS request_count,
                MAX(p.timestamp) AS last_request,
                MAX(p.via_mqtt) AS via_mqtt
             FROM packets p
             LEFT JOIN nodes n ON n.node_id = p.from_node
             WHERE p.direction = 'in'
               AND p.packet_type = 'traceroute'
               AND p.to_node = ?1
               AND p.timestamp > ?2
               {mqtt_clause}
             GROUP BY p.from_node, n.short_name, n.long_name
             ORDER BY last_request DESC"
        );

        let rows = conn
            .prepare(&query)?
            .query_map(params![target_node as i64, since], |row| {
                let node_id_i64: i64 = row.get(0)?;
                let short_name: String = row.get(1)?;
                let long_name: String = row.get(2)?;
                let request_count: i64 = row.get(3)?;
                let last_request: i64 = row.get(4)?;
                let via_mqtt: i64 = row.get(5)?;
                Ok(TracerouteRequester {
                    node_id: format!("!{:08x}", node_id_i64 as u32),
                    short_name,
                    long_name,
                    request_count: request_count as u64,
                    last_request,
                    via_mqtt: via_mqtt != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    pub fn dashboard_traceroute_events(
        &self,
        hours: u32,
        filter: MqttFilter,
        limit: u32,
    ) -> Result<Vec<TracerouteEvent>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };
        let mqtt_clause = match filter {
            MqttFilter::All => "",
            MqttFilter::LocalOnly => " AND p.via_mqtt = 0",
            MqttFilter::MqttOnly => " AND p.via_mqtt = 1",
        };

        let query = format!(
            "SELECT
                p.timestamp,
                p.from_node,
                COALESCE(nf.short_name, '') AS from_short_name,
                COALESCE(nf.long_name, '') AS from_long_name,
                p.to_node,
                COALESCE(nt.short_name, '') AS to_short_name,
                COALESCE(nt.long_name, '') AS to_long_name,
                p.via_mqtt,
                p.hop_count,
                p.hop_start,
                p.rssi,
                p.snr
             FROM packets p
             LEFT JOIN nodes nf ON nf.node_id = p.from_node
             LEFT JOIN nodes nt ON nt.node_id = p.to_node
             WHERE p.direction = 'in'
               AND p.packet_type = 'traceroute'
               AND p.timestamp > ?1
               {mqtt_clause}
             ORDER BY p.timestamp DESC, p.id DESC
             LIMIT ?2"
        );

        let rows = conn
            .prepare(&query)?
            .query_map(params![since, limit as i64], |row| {
                let from_node_i64: i64 = row.get(1)?;
                let to_node_i64: Option<i64> = row.get(4)?;
                let via_mqtt_i64: i64 = row.get(7)?;
                let hop_count_i64: Option<i64> = row.get(8)?;
                let hop_start_i64: Option<i64> = row.get(9)?;
                Ok(TracerouteEvent {
                    timestamp: row.get(0)?,
                    from_node: format!("!{:08x}", from_node_i64 as u32),
                    from_short_name: row.get(2)?,
                    from_long_name: row.get(3)?,
                    to_node: to_node_i64
                        .map(|n| format!("!{:08x}", n as u32))
                        .unwrap_or_else(|| "broadcast".to_string()),
                    to_short_name: row.get(5)?,
                    to_long_name: row.get(6)?,
                    via_mqtt: via_mqtt_i64 != 0,
                    hop_count: hop_count_i64.map(|h| h as u32),
                    hop_start: hop_start_i64.map(|h| h as u32),
                    rssi: row.get(10)?,
                    snr: row.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn dashboard_traceroute_destinations(
        &self,
        hours: u32,
        filter: MqttFilter,
    ) -> Result<Vec<TracerouteDestinationSummary>, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };
        let mqtt_clause = match filter {
            MqttFilter::All => "",
            MqttFilter::LocalOnly => " AND p.via_mqtt = 0",
            MqttFilter::MqttOnly => " AND p.via_mqtt = 1",
        };

        let query = format!(
            "SELECT
                p.to_node,
                COALESCE(nt.short_name, '') AS to_short_name,
                COALESCE(nt.long_name, '') AS to_long_name,
                COUNT(*) AS requests,
                COUNT(DISTINCT p.from_node) AS unique_requesters,
                MAX(p.timestamp) AS last_seen,
                SUM(CASE WHEN p.via_mqtt = 0 THEN 1 ELSE 0 END) AS rf_count,
                SUM(CASE WHEN p.via_mqtt = 1 THEN 1 ELSE 0 END) AS mqtt_count,
                AVG(p.hop_count) AS avg_hops
             FROM packets p
             LEFT JOIN nodes nt ON nt.node_id = p.to_node
             WHERE p.direction = 'in'
               AND p.packet_type = 'traceroute'
               AND p.timestamp > ?1
               {mqtt_clause}
             GROUP BY p.to_node, nt.short_name, nt.long_name
             ORDER BY last_seen DESC"
        );

        let rows = conn
            .prepare(&query)?
            .query_map(params![since], |row| {
                let to_node_i64: Option<i64> = row.get(0)?;
                let requests: i64 = row.get(3)?;
                let unique_requesters: i64 = row.get(4)?;
                let rf_count: i64 = row.get(6)?;
                let mqtt_count: i64 = row.get(7)?;
                Ok(TracerouteDestinationSummary {
                    destination_node: to_node_i64
                        .map(|n| format!("!{:08x}", n as u32))
                        .unwrap_or_else(|| "broadcast".to_string()),
                    destination_short_name: row.get(1)?,
                    destination_long_name: row.get(2)?,
                    requests: requests as u64,
                    unique_requesters: unique_requesters as u64,
                    last_seen: row.get(5)?,
                    rf_count: rf_count as u64,
                    mqtt_count: mqtt_count as u64,
                    avg_hops: row.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(rows)
    }

    fn traceroute_status(
        trace_key: &str,
        request_hops: Option<u32>,
        response_hops: Option<u32>,
        request_route_len: usize,
        response_route_len: usize,
    ) -> &'static str {
        let req_present = request_hops.is_some() || request_route_len > 0;
        let res_present = response_hops.is_some() || response_route_len > 0;
        // Only req: sessions (probes sent by us) may reach complete — we initiated
        // the exchange and received the reply, so we have full end-to-end knowledge.
        // in: sessions are passive observations; even with both sides seen we cap at
        // partial because we cannot confirm the full path or that the exchange completed.
        let can_be_complete = trace_key.starts_with("req:");
        if req_present && res_present && can_be_complete {
            "complete"
        } else if req_present || res_present {
            "partial"
        } else {
            "observed"
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn log_traceroute_observation(
        &self,
        packet_row_id: i64,
        trace_key: &str,
        src_node: u32,
        dst_node: Option<u32>,
        via_mqtt: bool,
        request_hops: Option<u32>,
        request_hop_start: Option<u32>,
        response_hops: Option<u32>,
        response_hop_start: Option<u32>,
        request_route: &[u32],
        response_route: &[u32],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let now = Utc::now().timestamp();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;

        let session_id = {
            let mut find_stmt = tx.prepare(
                "SELECT id, first_seen, request_hops, request_hop_start, response_hops, response_hop_start, sample_count
                 FROM traceroute_sessions
                 WHERE trace_key = ?1
                 LIMIT 1",
            )?;
            let existing = find_stmt.query_row(params![trace_key], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            });

            match existing {
                Ok((
                    id,
                    first_seen,
                    req_hops_prev,
                    req_start_prev,
                    res_hops_prev,
                    res_start_prev,
                    sample_count,
                )) => {
                    let merged_req_hops = request_hops.or(req_hops_prev.map(|v| v as u32));
                    let merged_req_start = request_hop_start.or(req_start_prev.map(|v| v as u32));
                    let merged_res_hops = response_hops.or(res_hops_prev.map(|v| v as u32));
                    let merged_res_start = response_hop_start.or(res_start_prev.map(|v| v as u32));
                    let status = Self::traceroute_status(
                        trace_key,
                        merged_req_hops,
                        merged_res_hops,
                        request_route.len(),
                        response_route.len(),
                    );
                    tx.execute(
                        "UPDATE traceroute_sessions
                         SET first_seen = ?2,
                             last_seen = ?3,
                             src_node = ?4,
                             dst_node = ?5,
                             via_mqtt = ?6,
                             request_hops = ?7,
                             request_hop_start = ?8,
                             response_hops = ?9,
                             response_hop_start = ?10,
                             request_packet_id = CASE WHEN ?7 IS NOT NULL THEN COALESCE(request_packet_id, ?11) ELSE request_packet_id END,
                             response_packet_id = CASE WHEN ?9 IS NOT NULL THEN COALESCE(response_packet_id, ?11) ELSE response_packet_id END,
                             status = ?12,
                             sample_count = ?13
                         WHERE id = ?1",
                        params![
                            id,
                            std::cmp::min(first_seen, now),
                            now,
                            src_node as i64,
                            dst_node.map(|n| n as i64),
                            via_mqtt as i64,
                            merged_req_hops.map(|v| v as i64),
                            merged_req_start.map(|v| v as i64),
                            merged_res_hops.map(|v| v as i64),
                            merged_res_start.map(|v| v as i64),
                            packet_row_id,
                            status,
                            sample_count + 1,
                        ],
                    )?;
                    id
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => {
                    let status = Self::traceroute_status(
                        trace_key,
                        request_hops,
                        response_hops,
                        request_route.len(),
                        response_route.len(),
                    );
                    tx.execute(
                        "INSERT INTO traceroute_sessions
                         (trace_key, first_seen, last_seen, src_node, dst_node, via_mqtt, request_hops, request_hop_start, response_hops, response_hop_start, request_packet_id, response_packet_id, status, sample_count)
                         VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1)",
                        params![
                            trace_key,
                            now,
                            src_node as i64,
                            dst_node.map(|n| n as i64),
                            via_mqtt as i64,
                            request_hops.map(|v| v as i64),
                            request_hop_start.map(|v| v as i64),
                            response_hops.map(|v| v as i64),
                            response_hop_start.map(|v| v as i64),
                            if request_hops.is_some() {
                                Some(packet_row_id)
                            } else {
                                None
                            },
                            if response_hops.is_some() {
                                Some(packet_row_id)
                            } else {
                                None
                            },
                            status,
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
                Err(e) => return Err(e.into()),
            }
        };

        for (idx, node) in request_route.iter().enumerate() {
            tx.execute(
                "INSERT INTO traceroute_session_hops (session_id, direction, hop_index, node_id, observed_at, packet_id_ref, source_kind)
                 VALUES (?1, 'request', ?2, ?3, ?4, ?5, 'route')",
                params![session_id, idx as i64, *node as i64, now, packet_row_id],
            )?;
        }
        for (idx, node) in response_route.iter().enumerate() {
            tx.execute(
                "INSERT INTO traceroute_session_hops (session_id, direction, hop_index, node_id, observed_at, packet_id_ref, source_kind)
                 VALUES (?1, 'response', ?2, ?3, ?4, ?5, 'route_back')",
                params![session_id, idx as i64, *node as i64, now, packet_row_id],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Check whether a traceroute session with the given trace_key was first seen
    /// at or after `since_ts`. Used to correlate incoming RouteReply packets with
    /// outgoing probe sessions within a bounded time window.
    pub fn traceroute_session_exists_since(
        &self,
        trace_key: &str,
        since_ts: i64,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let conn = self.conn.lock().unwrap();
        let result: Result<i64, _> = conn.query_row(
            "SELECT 1 FROM traceroute_sessions
             WHERE trace_key = ?1 AND first_seen >= ?2
             LIMIT 1",
            params![trace_key, since_ts],
            |row| row.get(0),
        );
        match result {
            Ok(_) => Ok(true),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub fn dashboard_traceroute_sessions(
        &self,
        hours: u32,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error + Send + Sync>> {
        use std::collections::HashMap;

        let conn = self.conn.lock().unwrap();
        let since = if hours == 0 {
            0i64
        } else {
            Utc::now().timestamp() - (hours as i64 * 3600)
        };

        // Query sessions with resolved node names.
        let sessions_sql = "
            SELECT
                s.id,
                s.trace_key,
                s.first_seen,
                s.last_seen,
                s.src_node,
                COALESCE(ns.short_name, NULL) AS src_short_name,
                COALESCE(ns.long_name, NULL) AS src_long_name,
                s.dst_node,
                COALESCE(nd.short_name, NULL) AS dst_short_name,
                COALESCE(nd.long_name, NULL) AS dst_long_name,
                s.via_mqtt,
                s.request_hops,
                s.request_hop_start,
                s.response_hops,
                s.response_hop_start,
                s.status,
                s.sample_count
            FROM traceroute_sessions s
            LEFT JOIN nodes ns ON ns.node_id = s.src_node
            LEFT JOIN nodes nd ON nd.node_id = s.dst_node
            WHERE s.last_seen >= ?1
            ORDER BY s.last_seen DESC, s.id DESC
            LIMIT ?2";

        struct SessionRow {
            id: i64,
            trace_key: String,
            first_seen: i64,
            last_seen: i64,
            src_node: i64,
            src_short_name: Option<String>,
            src_long_name: Option<String>,
            dst_node: Option<i64>,
            dst_short_name: Option<String>,
            dst_long_name: Option<String>,
            via_mqtt: i64,
            request_hops: Option<i64>,
            request_hop_start: Option<i64>,
            response_hops: Option<i64>,
            response_hop_start: Option<i64>,
            status: String,
            sample_count: i64,
        }

        let rows: Vec<SessionRow> = conn
            .prepare(sessions_sql)?
            .query_map(params![since, limit as i64], |row| {
                Ok(SessionRow {
                    id: row.get(0)?,
                    trace_key: row.get(1)?,
                    first_seen: row.get(2)?,
                    last_seen: row.get(3)?,
                    src_node: row.get(4)?,
                    src_short_name: row.get(5)?,
                    src_long_name: row.get(6)?,
                    dst_node: row.get(7)?,
                    dst_short_name: row.get(8)?,
                    dst_long_name: row.get(9)?,
                    via_mqtt: row.get(10)?,
                    request_hops: row.get(11)?,
                    request_hop_start: row.get(12)?,
                    response_hops: row.get(13)?,
                    response_hop_start: row.get(14)?,
                    status: row.get(15)?,
                    sample_count: row.get(16)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        if rows.is_empty() {
            return Ok(Vec::new());
        }

        // Collect session IDs for the hops query.
        let session_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        let placeholders = session_ids
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");

        let hops_sql = format!(
            "SELECT h.session_id, h.direction, h.hop_index, h.node_id,
                    n.short_name, n.long_name
             FROM traceroute_session_hops h
             LEFT JOIN nodes n ON n.node_id = h.node_id
             WHERE h.session_id IN ({})
             ORDER BY h.session_id, h.direction, h.hop_index",
            placeholders
        );

        struct HopRow {
            session_id: i64,
            direction: String,
            hop_index: i64,
            node_id: i64,
            short_name: Option<String>,
            long_name: Option<String>,
        }

        let mut hops_by_session: HashMap<i64, Vec<HopRow>> = HashMap::new();
        {
            let mut hops_stmt = conn.prepare(&hops_sql)?;
            let params_refs: Vec<&dyn rusqlite::ToSql> = session_ids
                .iter()
                .map(|id| id as &dyn rusqlite::ToSql)
                .collect();
            let hop_rows = hops_stmt
                .query_map(params_refs.as_slice(), |row| {
                    Ok(HopRow {
                        session_id: row.get(0)?,
                        direction: row.get(1)?,
                        hop_index: row.get(2)?,
                        node_id: row.get(3)?,
                        short_name: row.get(4)?,
                        long_name: row.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for hop in hop_rows {
                hops_by_session.entry(hop.session_id).or_default().push(hop);
            }
        }

        let result = rows
            .into_iter()
            .map(|s| {
                let hops_json: Vec<serde_json::Value> = hops_by_session
                    .get(&s.id)
                    .map(|hops| {
                        hops.iter()
                            .map(|h| {
                                serde_json::json!({
                                    "direction": h.direction,
                                    "hop_index": h.hop_index,
                                    "node_id": format!("!{:08x}", h.node_id as u32),
                                    "short_name": h.short_name,
                                    "long_name": h.long_name,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let dst_node_str = s.dst_node.map(|n| format!("!{:08x}", n as u32));

                serde_json::json!({
                    "id": s.id,
                    "trace_key": s.trace_key,
                    "first_seen": s.first_seen,
                    "last_seen": s.last_seen,
                    "src_node": format!("!{:08x}", s.src_node as u32),
                    "src_short_name": s.src_short_name,
                    "src_long_name": s.src_long_name,
                    "dst_node": dst_node_str,
                    "dst_short_name": s.dst_short_name,
                    "dst_long_name": s.dst_long_name,
                    "via_mqtt": s.via_mqtt != 0,
                    "request_hops": s.request_hops,
                    "request_hop_start": s.request_hop_start,
                    "response_hops": s.response_hops,
                    "response_hop_start": s.response_hop_start,
                    "status": s.status,
                    "sample_count": s.sample_count,
                    "hops": hops_json,
                })
            })
            .collect();

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_db() -> Db {
        Db::open(Path::new(":memory:")).unwrap()
    }

    // --- Node tests ---

    #[test]
    fn test_upsert_and_get_node() {
        let db = setup_db();

        db.upsert_node(0x12345678, "ABCD", "Alice's Node", false)
            .unwrap();

        let nodes = db.get_all_nodes().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, 0x12345678);
        assert_eq!(nodes[0].short_name, "ABCD");
        assert_eq!(nodes[0].long_name, "Alice's Node");
    }

    #[test]
    fn test_is_node_new() {
        let db = setup_db();

        assert!(db.is_node_new(0x12345678).unwrap());

        db.upsert_node(0x12345678, "ABCD", "Alice", false).unwrap();

        assert!(!db.is_node_new(0x12345678).unwrap());
    }

    #[test]
    fn test_get_node_name_long() {
        let db = setup_db();
        db.upsert_node(0x12345678, "ABCD", "Alice's Node", false)
            .unwrap();

        let name = db.get_node_name(0x12345678).unwrap();
        assert_eq!(name, "Alice's Node");
    }

    #[test]
    fn test_get_node_name_short_fallback() {
        let db = setup_db();
        db.upsert_node(0x12345678, "ABCD", "", false).unwrap();

        let name = db.get_node_name(0x12345678).unwrap();
        assert_eq!(name, "ABCD");
    }

    #[test]
    fn test_get_node_name_hex_fallback() {
        let db = setup_db();
        db.upsert_node(0x12345678, "", "", false).unwrap();

        let name = db.get_node_name(0x12345678).unwrap();
        assert_eq!(name, "!12345678");
    }

    #[test]
    fn test_get_node_name_unknown() {
        let db = setup_db();
        let name = db.get_node_name(0x99999999).unwrap();
        assert_eq!(name, "!99999999");
    }

    #[test]
    fn test_purge_nodes_not_seen_within() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "B", "Bob", false).unwrap();

        let now = Utc::now().timestamp();
        let stale_ts = now - (8 * 24 * 3600);
        let recent_ts = now - (2 * 24 * 3600);
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE nodes SET last_seen = ?1 WHERE node_id = ?2",
                params![stale_ts, 0xAAAAAAAAu32 as i64],
            )
            .unwrap();
            conn.execute(
                "UPDATE nodes SET last_seen = ?1 WHERE node_id = ?2",
                params![recent_ts, 0xBBBBBBBBu32 as i64],
            )
            .unwrap();
        }

        let purged = db.purge_nodes_not_seen_within(7 * 24 * 3600).unwrap();
        assert_eq!(purged, 1);

        let nodes = db.get_all_nodes().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, 0xBBBBBBBB);
    }

    #[test]
    fn test_find_node_by_hex_id() {
        let db = setup_db();
        db.upsert_node(0xaabbccdd, "ABCD", "Alice", false).unwrap();

        assert_eq!(db.find_node_by_name("!aabbccdd").unwrap(), Some(0xaabbccdd));
        assert_eq!(db.find_node_by_name("aabbccdd").unwrap(), Some(0xaabbccdd));
    }

    #[test]
    fn test_find_node_by_decimal_id() {
        let db = setup_db();
        // Use a number with digits > 9 to avoid hex ambiguity
        db.upsert_node(3954221518, "ABCD", "Alice", false).unwrap();

        assert_eq!(
            db.find_node_by_name("3954221518").unwrap(),
            Some(3954221518)
        );
    }

    #[test]
    fn test_find_node_by_name() {
        let db = setup_db();
        db.upsert_node(0x12345678, "ABCD", "Alice", false).unwrap();

        assert_eq!(db.find_node_by_name("Alice").unwrap(), Some(0x12345678));
        assert_eq!(db.find_node_by_name("alice").unwrap(), Some(0x12345678)); // case insensitive
        assert_eq!(db.find_node_by_name("ABCD").unwrap(), Some(0x12345678));
    }

    #[test]
    fn test_find_node_not_found() {
        let db = setup_db();
        assert_eq!(db.find_node_by_name("Unknown").unwrap(), None);
    }

    #[test]
    fn test_get_recent_nodes_with_last_hop() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "B", "Bob", false).unwrap();

        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "a1",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(2),
            Some(7),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "a2",
            "in",
            false,
            Some(-78),
            Some(5.2),
            Some(4),
            Some(7),
            "text",
        )
        .unwrap();

        let nodes = db.get_recent_nodes_with_last_hop(10).unwrap();
        assert_eq!(nodes.len(), 2);
        let limited = db.get_recent_nodes_with_last_hop(1).unwrap();
        assert_eq!(limited.len(), 1);

        let alice = nodes.iter().find(|n| n.node_id == 0xAAAAAAAA).unwrap();
        let bob = nodes.iter().find(|n| n.node_id == 0xBBBBBBBB).unwrap();
        assert_eq!(alice.last_hop, Some(4));
        assert_eq!(bob.last_hop, None);
    }

    #[test]
    fn test_recent_rf_node_missing_hops() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "B", "Bob", false).unwrap();

        // Bob already has hop metadata
        db.log_packet(
            0xBBBBBBBB,
            None,
            0,
            "hi",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(2),
            Some(3),
            "text",
        )
        .unwrap();

        let candidate = db
            .recent_rf_nodes_missing_hops(3600, None, 1)
            .unwrap()
            .into_iter()
            .next();
        assert_eq!(candidate, Some(0xAAAAAAAA));
    }

    #[test]
    fn test_recent_rf_node_missing_hops_excludes_node() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "B", "Bob", false).unwrap();

        let candidate = db
            .recent_rf_nodes_missing_hops(3600, Some(0xAAAAAAAA), 1)
            .unwrap()
            .into_iter()
            .next();
        assert_eq!(candidate, Some(0xBBBBBBBB));
    }

    #[test]
    fn test_recent_rf_nodes_missing_hops_returns_multiple_in_recency_order() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "B", "Bob", false).unwrap();
        db.upsert_node(0xCCCCCCCC, "C", "Carol", false).unwrap();

        let now = Utc::now().timestamp();
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE nodes SET last_rf_seen = ?1 WHERE node_id = ?2",
                params![now - 30, 0xAAAAAAAAu32 as i64],
            )
            .unwrap();
            conn.execute(
                "UPDATE nodes SET last_rf_seen = ?1 WHERE node_id = ?2",
                params![now - 10, 0xBBBBBBBBu32 as i64],
            )
            .unwrap();
            conn.execute(
                "UPDATE nodes SET last_rf_seen = ?1 WHERE node_id = ?2",
                params![now - 20, 0xCCCCCCCCu32 as i64],
            )
            .unwrap();
        }

        let candidates = db.recent_rf_nodes_missing_hops(3600, None, 2).unwrap();
        assert_eq!(candidates, vec![0xBBBBBBBB, 0xCCCCCCCC]);
    }

    // --- Position tests ---

    #[test]
    fn test_update_and_get_position() {
        let db = setup_db();
        db.upsert_node(0x12345678, "ABCD", "Alice", false).unwrap();
        db.update_position(0x12345678, 25.0, 121.0).unwrap();

        let pos = db.get_node_position(0x12345678).unwrap();
        assert_eq!(pos, Some((25.0, 121.0)));
    }

    #[test]
    fn test_get_position_none() {
        let db = setup_db();
        db.upsert_node(0x12345678, "ABCD", "Alice", false).unwrap();

        let pos = db.get_node_position(0x12345678).unwrap();
        assert_eq!(pos, None);
    }

    #[test]
    fn test_get_position_zero_is_none() {
        let db = setup_db();
        db.upsert_node(0x12345678, "ABCD", "Alice", false).unwrap();
        db.update_position(0x12345678, 0.0, 0.0).unwrap();

        let pos = db.get_node_position(0x12345678).unwrap();
        assert_eq!(pos, None); // 0,0 is treated as no position
    }

    // --- Packet logging tests ---

    #[test]
    fn test_message_count() {
        let db = setup_db();

        assert_eq!(db.message_count("in").unwrap(), 0);
        assert_eq!(db.message_count("out").unwrap(), 0);

        db.log_packet(
            0x12345678,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0x12345678,
            None,
            0,
            "World",
            "in",
            false,
            Some(-90),
            Some(3.0),
            Some(2),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0x12345678,
            Some(0xaaaaaaaa),
            0,
            "Reply",
            "out",
            false,
            None,
            None,
            None,
            None,
            "text",
        )
        .unwrap();

        assert_eq!(db.message_count("in").unwrap(), 2);
        assert_eq!(db.message_count("out").unwrap(), 1);
    }

    #[test]
    fn test_node_count() {
        let db = setup_db();

        assert_eq!(db.node_count().unwrap(), 0);

        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        assert_eq!(db.node_count().unwrap(), 1);

        db.upsert_node(0xBBBBBBBB, "B", "Bob", false).unwrap();
        assert_eq!(db.node_count().unwrap(), 2);

        // Upsert same node doesn't increase count
        db.upsert_node(0xAAAAAAAA, "A", "Alice Updated", false)
            .unwrap();
        assert_eq!(db.node_count().unwrap(), 2);
    }

    // --- Upsert behavior tests ---

    #[test]
    fn test_upsert_updates_existing() {
        let db = setup_db();

        db.upsert_node(0x12345678, "OLD", "Old Name", false)
            .unwrap();
        db.upsert_node(0x12345678, "NEW", "New Name", false)
            .unwrap();

        let nodes = db.get_all_nodes().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].short_name, "NEW");
        assert_eq!(nodes[0].long_name, "New Name");
    }

    #[test]
    fn test_upsert_preserves_nonempty_names() {
        let db = setup_db();

        db.upsert_node(0x12345678, "ABCD", "Alice", false).unwrap();
        db.upsert_node(0x12345678, "", "", false).unwrap(); // Empty names shouldn't overwrite

        let nodes = db.get_all_nodes().unwrap();
        assert_eq!(nodes[0].short_name, "ABCD");
        assert_eq!(nodes[0].long_name, "Alice");
    }

    #[test]
    fn test_upsert_via_mqtt() {
        let db = setup_db();

        db.upsert_node(0x12345678, "ABCD", "Alice", false).unwrap();
        let nodes = db.dashboard_nodes(24, MqttFilter::All).unwrap();
        assert!(!nodes[0].via_mqtt);

        // An RF hearing within 24 h keeps the node local when MQTT also carries it.
        db.upsert_node(0x12345678, "ABCD", "Alice", true).unwrap();
        let nodes = db.dashboard_nodes(24, MqttFilter::All).unwrap();
        assert!(!nodes[0].via_mqtt);

        db.upsert_node(0x87654321, "EFGH", "Bob", true).unwrap();
        let nodes = db.dashboard_nodes(24, MqttFilter::MqttOnly).unwrap();
        assert_eq!(nodes.len(), 1);
        assert!(nodes[0].via_mqtt);
    }

    fn last_rf_seen_of(db: &Db, node_id: u32) -> Option<i64> {
        let conn = db.conn.lock().unwrap();
        conn.query_row(
            "SELECT last_rf_seen FROM nodes WHERE node_id = ?1",
            params![node_id as i64],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn test_mqtt_hearing_after_rf_gap_marks_node_mqtt() {
        let db = setup_db();
        let now = Utc::now().timestamp();
        db.record_node_heard(0xAAAAAAAA, "A", "Alice", false, Some(now - 30 * 3600))
            .unwrap();
        assert_eq!(last_rf_seen_of(&db, 0xAAAAAAAA), Some(now - 30 * 3600));

        db.record_node_heard(0xAAAAAAAA, "", "", true, Some(now))
            .unwrap();
        let nodes = db.dashboard_nodes(0, MqttFilter::All).unwrap();
        assert!(nodes[0].via_mqtt);
        // MQTT hearings never move last_rf_seen.
        assert_eq!(last_rf_seen_of(&db, 0xAAAAAAAA), Some(now - 30 * 3600));

        // The next RF hearing flips it back.
        db.record_node_heard(0xAAAAAAAA, "", "", false, Some(now))
            .unwrap();
        let nodes = db.dashboard_nodes(0, MqttFilter::All).unwrap();
        assert!(!nodes[0].via_mqtt);
        assert_eq!(last_rf_seen_of(&db, 0xAAAAAAAA), Some(now));
    }

    #[test]
    fn test_stale_rf_nodeinfo_does_not_clear_mqtt_flag() {
        let db = setup_db();
        let now = Utc::now().timestamp();
        db.record_node_heard(0xAAAAAAAA, "A", "Alice", false, Some(now - 5 * 24 * 3600))
            .unwrap();
        db.record_node_heard(0xAAAAAAAA, "", "", true, Some(now))
            .unwrap();

        // A config dump replays the node with an old last_heard, or none at all.
        db.record_node_heard(0xAAAAAAAA, "", "", false, Some(now - 5 * 24 * 3600))
            .unwrap();
        db.record_node_heard(0xAAAAAAAA, "", "", false, None)
            .unwrap();
        let nodes = db.dashboard_nodes(0, MqttFilter::All).unwrap();
        assert!(nodes[0].via_mqtt);
    }

    #[test]
    fn test_mqtt_only_node_never_gets_last_rf_seen() {
        let db = setup_db();
        db.record_node_heard(0xAAAAAAAA, "A", "Alice", true, Some(Utc::now().timestamp()))
            .unwrap();
        assert_eq!(last_rf_seen_of(&db, 0xAAAAAAAA), None);
        assert!(db
            .recent_rf_nodes_missing_hops(3600, None, 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_probe_eligibility_uses_last_rf_seen() {
        let db = setup_db();
        let now = Utc::now().timestamp();
        // Recently active on MQTT only (fresh last_seen), RF long ago.
        db.record_node_heard(0xAAAAAAAA, "A", "Alice", false, Some(now - 7200))
            .unwrap();
        db.record_node_heard(0xAAAAAAAA, "", "", true, Some(now))
            .unwrap();
        // Heard by RF a minute ago.
        db.record_node_heard(0xBBBBBBBB, "B", "Bob", false, Some(now - 60))
            .unwrap();
        assert_eq!(
            db.recent_rf_nodes_missing_hops(3600, None, 10).unwrap(),
            vec![0xBBBBBBBB]
        );
    }

    #[test]
    fn test_ensure_node_keeps_flags_and_timestamps() {
        let db = setup_db();
        let now = Utc::now().timestamp();
        db.record_node_heard(0xAAAAAAAA, "", "", false, Some(now - 500))
            .unwrap();
        db.ensure_node(0xAAAAAAAA, "A", "Alice").unwrap();
        assert_eq!(db.node_last_seen(0xAAAAAAAA).unwrap(), Some(now - 500));
        assert_eq!(last_rf_seen_of(&db, 0xAAAAAAAA), Some(now - 500));
        assert_eq!(
            db.node_names(0xAAAAAAAA).unwrap(),
            ("A".into(), "Alice".into())
        );
        assert_eq!(db.node_last_seen(0xBBBBBBBB).unwrap(), None);
    }

    #[test]
    fn test_last_rf_seen_migration_seeds_from_packets() {
        let dir = std::env::temp_dir().join(format!("meshenger-mig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE nodes (
                    node_id INTEGER PRIMARY KEY, short_name TEXT NOT NULL DEFAULT '',
                    long_name TEXT NOT NULL DEFAULT '', first_seen INTEGER NOT NULL,
                    last_seen INTEGER NOT NULL, last_welcomed INTEGER, latitude REAL,
                    longitude REAL, via_mqtt INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE packets (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp INTEGER NOT NULL,
                    from_node INTEGER NOT NULL, to_node INTEGER, channel INTEGER NOT NULL,
                    text TEXT NOT NULL, direction TEXT NOT NULL,
                    via_mqtt INTEGER NOT NULL DEFAULT 0, rssi INTEGER, snr REAL,
                    hop_count INTEGER, hop_start INTEGER, mesh_packet_id INTEGER,
                    packet_type TEXT NOT NULL DEFAULT 'text');
                 INSERT INTO nodes (node_id, first_seen, last_seen) VALUES (1, 10, 20), (2, 10, 20);
                 INSERT INTO packets (timestamp, from_node, channel, text, direction, via_mqtt)
                 VALUES (100, 1, 0, '', 'in', 0), (200, 1, 0, '', 'in', 1), (150, 1, 0, '', 'in', 0);",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(last_rf_seen_of(&db, 1), Some(150));
        assert_eq!(last_rf_seen_of(&db, 2), None);
        // Any inbound packet, MQTT included, proves the node is active.
        assert_eq!(db.node_last_seen(1).unwrap(), Some(200));
        assert_eq!(db.node_last_seen(2).unwrap(), Some(20));
        // Reopening is idempotent.
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(last_rf_seen_of(&db, 1), Some(150));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_node_absent_counts_recent_welcome() {
        let db = setup_db();
        let now = Utc::now().timestamp();
        db.record_node_heard(0xAAAAAAAA, "A", "Alice", false, Some(now - 100 * 3600))
            .unwrap();
        assert!(db.is_node_absent(0xAAAAAAAA, 48).unwrap());
        db.mark_welcomed(0xAAAAAAAA).unwrap();
        assert!(!db.is_node_absent(0xAAAAAAAA, 48).unwrap());
    }

    // --- Dashboard query tests ---

    #[test]
    fn test_dashboard_overview() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "B", "Bob", false).unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xBBBBBBBB,
            None,
            0,
            "Hi",
            "in",
            true,
            Some(-70),
            Some(8.0),
            Some(0),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            Some(0xBBBBBBBB),
            0,
            "Reply",
            "out",
            false,
            None,
            None,
            None,
            None,
            "text",
        )
        .unwrap();
        // Non-text packet
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "",
            "in",
            false,
            Some(-75),
            Some(6.0),
            Some(1),
            Some(3),
            "position",
        )
        .unwrap();

        let overview = db
            .dashboard_overview(24, MqttFilter::All, "TestBot")
            .unwrap();
        assert_eq!(overview.node_count, 2);
        assert_eq!(overview.messages_in, 2);
        assert_eq!(overview.messages_out, 1);
        assert_eq!(overview.packets_in, 3); // 2 text + 1 position
        assert_eq!(overview.packets_out, 1);
        assert_eq!(overview.bot_name, "TestBot");

        let local = db
            .dashboard_overview(24, MqttFilter::LocalOnly, "TestBot")
            .unwrap();
        assert_eq!(local.messages_in, 1);

        let mqtt = db
            .dashboard_overview(24, MqttFilter::MqttOnly, "TestBot")
            .unwrap();
        assert_eq!(mqtt.messages_in, 1);
    }

    #[test]
    fn test_third_party_traceroute_correlation_key_lookup() {
        // Simulates the key lookup used to correlate a third-party RouteReply with
        // the RouteRequest session that was previously observed.
        //
        // Scenario:
        //   - ti6W (0x11111111) sends traceroute to arto (0x22222222), request_id=999
        //   - We observe the RouteRequest → session key: in:11111111:22222222:999
        //   - We observe the RouteReply (arto→ti6W, data.request_id=999)
        //     → we try key: in:{to_node=ti6W}:{from_node=arto}:{request_id=999}
        //     → = in:11111111:22222222:999 → matches!
        let db = setup_db();
        let since = chrono::Utc::now().timestamp() - 60;

        let p1 = db
            .log_packet_with_mesh_id(
                0x11111111,
                Some(0x22222222),
                0,
                "",
                "in",
                false,
                None,
                None,
                Some(1),
                Some(5),
                Some(999),
                "traceroute",
            )
            .unwrap();

        // Insert the RouteRequest session
        let request_key = "in:11111111:22222222:999";
        db.log_traceroute_observation(
            p1,
            request_key,
            0x11111111,
            Some(0x22222222),
            false,
            Some(1),
            Some(5),
            None,
            None,
            &[0xaabbccdd],
            &[],
        )
        .unwrap();

        // The reply correlation lookup: in:{initiator=ti6W}:{from=arto}:{request_id=999}
        let correlation_key = format!("in:{:08x}:{:08x}:{}", 0x11111111u32, 0x22222222u32, 999);
        assert_eq!(correlation_key, request_key);
        assert!(db
            .traceroute_session_exists_since(&correlation_key, since)
            .unwrap());

        // Old key for the reply (in:{arto}:{ti6W}:{reply_id}) should NOT exist
        let old_reply_key = "in:22222222:11111111:1234";
        assert!(!db
            .traceroute_session_exists_since(old_reply_key, since)
            .unwrap());
    }

    #[test]
    fn test_third_party_traceroute_reply_merges_response_hops() {
        // Verify that correlating a RouteReply into an existing RouteRequest session
        // adds response hops without duplicating request hops.
        let db = setup_db();

        let request_key = "in:11111111:22222222:999";

        let p1 = db
            .log_packet_with_mesh_id(
                0x11111111,
                Some(0x22222222),
                0,
                "",
                "in",
                false,
                None,
                None,
                Some(1),
                Some(5),
                Some(999),
                "traceroute",
            )
            .unwrap();
        let p2 = db
            .log_packet_with_mesh_id(
                0x22222222,
                Some(0x11111111),
                0,
                "",
                "in",
                false,
                None,
                None,
                Some(0),
                Some(2),
                Some(1000),
                "traceroute",
            )
            .unwrap();

        // Step 1: observe RouteRequest (ti6W → arto), relay node a1ce in route
        db.log_traceroute_observation(
            p1,
            request_key,
            0x11111111,
            Some(0x22222222),
            false,
            Some(1),
            Some(5),
            None,
            None,
            &[0xa1ce0000], // request route: one relay
            &[],
        )
        .unwrap();

        // Step 2: correlate RouteReply (arto → ti6W); pass &[] for request route
        // (already logged above) and route_back as response route.
        db.log_traceroute_observation(
            p2,
            request_key,
            0x11111111, // obs_src stays as initiator
            Some(0x22222222),
            false,
            Some(1), // req_hops from route.len()
            None,
            Some(0), // res_hops from RF metadata
            Some(2),
            &[],           // no request hops (already inserted)
            &[0xa1ce0000], // response route_back
        )
        .unwrap();

        // Session uses in: key so capped at partial even with both sides present
        let sessions = db.dashboard_traceroute_sessions(0, 10).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["status"], "partial");
        assert_eq!(sessions[0]["sample_count"], 2);

        // Hops: one 'request' hop + one 'response' hop, no duplicates
        let hops = sessions[0]["hops"].as_array().unwrap();
        assert_eq!(hops.len(), 2);
        let directions: Vec<&str> = hops
            .iter()
            .map(|h| h["direction"].as_str().unwrap())
            .collect();
        assert!(directions.contains(&"request"));
        assert!(directions.contains(&"response"));
    }

    #[test]
    fn test_dashboard_traceroute_requesters() {
        let db = setup_db();
        let me = 0x01020304;
        let alice = 0xAAAAAAAA;
        let bob = 0xBBBBBBBB;

        db.upsert_node(alice, "ALC", "Alice", false).unwrap();
        db.upsert_node(bob, "BOB", "Bob", true).unwrap();

        db.log_packet(
            alice,
            Some(me),
            0,
            "",
            "in",
            false,
            Some(-90),
            Some(1.0),
            Some(1),
            Some(3),
            "traceroute",
        )
        .unwrap();
        db.log_packet(
            alice,
            Some(me),
            0,
            "",
            "in",
            false,
            Some(-88),
            Some(1.2),
            Some(1),
            Some(3),
            "traceroute",
        )
        .unwrap();
        db.log_packet(
            bob,
            Some(me),
            0,
            "",
            "in",
            true,
            Some(-70),
            Some(5.0),
            Some(0),
            Some(3),
            "traceroute",
        )
        .unwrap();
        db.log_packet(
            bob,
            Some(0x0A0B0C0D),
            0,
            "",
            "in",
            true,
            Some(-70),
            Some(5.0),
            Some(0),
            Some(3),
            "traceroute",
        )
        .unwrap();

        let all = db
            .dashboard_traceroute_requesters(me, 24, MqttFilter::All)
            .unwrap();
        assert_eq!(all.len(), 2);

        let alice_row = all.iter().find(|r| r.node_id == "!aaaaaaaa").unwrap();
        assert_eq!(alice_row.request_count, 2);
        assert_eq!(alice_row.long_name, "Alice");
        assert!(!alice_row.via_mqtt);

        let local_only = db
            .dashboard_traceroute_requesters(me, 24, MqttFilter::LocalOnly)
            .unwrap();
        assert_eq!(local_only.len(), 1);
        assert_eq!(local_only[0].node_id, "!aaaaaaaa");

        let mqtt_only = db
            .dashboard_traceroute_requesters(me, 24, MqttFilter::MqttOnly)
            .unwrap();
        assert_eq!(mqtt_only.len(), 1);
        assert_eq!(mqtt_only[0].node_id, "!bbbbbbbb");
    }

    #[test]
    fn test_dashboard_traceroute_events() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "ALC", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "BOB", "Bob", false).unwrap();

        db.log_packet(
            0xAAAAAAAA,
            Some(0xBBBBBBBB),
            0,
            "",
            "in",
            false,
            Some(-91),
            Some(1.5),
            Some(2),
            Some(3),
            "traceroute",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "",
            "in",
            true,
            Some(-70),
            Some(6.0),
            Some(0),
            Some(3),
            "traceroute",
        )
        .unwrap();

        let all = db
            .dashboard_traceroute_events(24, MqttFilter::All, 50)
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].to_node, "broadcast");
        assert_eq!(all[1].to_node, "!bbbbbbbb");
        assert_eq!(all[1].from_long_name, "Alice");

        let local_only = db
            .dashboard_traceroute_events(24, MqttFilter::LocalOnly, 50)
            .unwrap();
        assert_eq!(local_only.len(), 1);
        assert!(!local_only[0].via_mqtt);
    }

    #[test]
    fn test_dashboard_traceroute_destinations() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "ALC", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "BOB", "Bob", false).unwrap();
        db.upsert_node(0xCCCCCCCC, "CAR", "Carol", false).unwrap();

        db.log_packet(
            0xAAAAAAAA,
            Some(0xBBBBBBBB),
            0,
            "",
            "in",
            false,
            Some(-90),
            Some(1.0),
            Some(1),
            Some(3),
            "traceroute",
        )
        .unwrap();
        db.log_packet(
            0xCCCCCCCC,
            Some(0xBBBBBBBB),
            0,
            "",
            "in",
            true,
            Some(-80),
            Some(2.0),
            Some(2),
            Some(3),
            "traceroute",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "",
            "in",
            false,
            Some(-85),
            Some(1.7),
            Some(0),
            Some(3),
            "traceroute",
        )
        .unwrap();

        let rows = db
            .dashboard_traceroute_destinations(24, MqttFilter::All)
            .unwrap();
        assert_eq!(rows.len(), 2);

        let bob = rows
            .iter()
            .find(|r| r.destination_node == "!bbbbbbbb")
            .unwrap();
        assert_eq!(bob.requests, 2);
        assert_eq!(bob.unique_requesters, 2);
        assert_eq!(bob.rf_count, 1);
        assert_eq!(bob.mqtt_count, 1);

        let broadcast = rows
            .iter()
            .find(|r| r.destination_node == "broadcast")
            .unwrap();
        assert_eq!(broadcast.requests, 1);
    }

    #[test]
    fn test_dashboard_nodes() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.update_position(0xAAAAAAAA, 25.0, 121.0).unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(2),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Again",
            "in",
            false,
            Some(-79),
            Some(5.2),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();

        let nodes = db.dashboard_nodes(24, MqttFilter::All).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].node_id, "!aaaaaaaa");
        assert_eq!(nodes[0].latitude, Some(25.0));
        assert!(!nodes[0].via_mqtt);
        assert_eq!(nodes[0].last_hop, Some(1));
        assert_eq!(nodes[0].min_hop, Some(1));
        assert_eq!(nodes[0].avg_hop, Some(1.5));
        assert_eq!(nodes[0].hop_samples, 2);
        assert!(nodes[0].last_rf_seen.is_some());
    }

    #[test]
    fn test_dashboard_nodes_mqtt_filter() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "B", "Bob", true).unwrap();

        let all = db.dashboard_nodes(24, MqttFilter::All).unwrap();
        assert_eq!(all.len(), 2);

        let local = db.dashboard_nodes(24, MqttFilter::LocalOnly).unwrap();
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].node_id, "!aaaaaaaa");

        let mqtt = db.dashboard_nodes(24, MqttFilter::MqttOnly).unwrap();
        assert_eq!(mqtt.len(), 1);
        assert_eq!(mqtt[0].node_id, "!bbbbbbbb");
    }

    #[test]
    fn test_dashboard_nodes_hop_stats_respect_time_window() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();

        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "old",
            "in",
            false,
            Some(-90),
            Some(2.0),
            Some(3),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "new",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();

        {
            let conn = db.conn.lock().unwrap();
            let old_ts = Utc::now().timestamp() - (48 * 3600);
            conn.execute(
                "UPDATE packets SET timestamp = ?1 WHERE text = 'old'",
                params![old_ts],
            )
            .unwrap();
        }

        let nodes_24h = db.dashboard_nodes(24, MqttFilter::All).unwrap();
        assert_eq!(nodes_24h.len(), 1);
        assert_eq!(nodes_24h[0].last_hop, Some(1));
        assert_eq!(nodes_24h[0].min_hop, Some(1));
        assert_eq!(nodes_24h[0].avg_hop, Some(1.0));
        assert_eq!(nodes_24h[0].hop_samples, 1);

        let nodes_all = db.dashboard_nodes(0, MqttFilter::All).unwrap();
        assert_eq!(nodes_all.len(), 1);
        assert_eq!(nodes_all[0].last_hop, Some(1));
        assert_eq!(nodes_all[0].min_hop, Some(1));
        assert_eq!(nodes_all[0].avg_hop, Some(2.0));
        assert_eq!(nodes_all[0].hop_samples, 2);
    }

    /// The window-function queries the dashboard used before the per-node rewrite. Kept
    /// as the reference the new SQL must reproduce.
    const LEGACY_NODES_SQL: &str = "WITH rf_last AS (
            SELECT from_node, timestamp,
                ROW_NUMBER() OVER (PARTITION BY from_node ORDER BY timestamp DESC, id DESC) AS rn
            FROM packets WHERE direction = 'in' AND via_mqtt = 0
         ),
         rf_hops AS (
            SELECT from_node, hop_count,
                ROW_NUMBER() OVER (PARTITION BY from_node ORDER BY timestamp DESC, id DESC) AS rn
            FROM packets WHERE direction = 'in' AND via_mqtt = 0 AND hop_count IS NOT NULL
         ),
         rf_stats AS (
            SELECT from_node, MIN(hop_count) AS min_hop, AVG(hop_count) AS avg_hop,
                COUNT(*) AS hop_samples
            FROM packets
            WHERE direction = 'in' AND via_mqtt = 0 AND hop_count IS NOT NULL
              AND timestamp > ?1
            GROUP BY from_node
         )
         SELECT n.node_id, n.short_name, n.long_name, n.last_seen, lr.timestamp AS last_rf_seen,
            n.latitude, n.longitude, n.via_mqtt, lh.hop_count AS last_hop,
            rs.min_hop, rs.avg_hop, COALESCE(rs.hop_samples, 0) AS hop_samples
         FROM nodes n
         LEFT JOIN rf_last lr ON lr.from_node = n.node_id AND lr.rn = 1
         LEFT JOIN rf_hops lh ON lh.from_node = n.node_id AND lh.rn = 1
         LEFT JOIN rf_stats rs ON rs.from_node = n.node_id
         WHERE (?2 = 'all' OR (?2 = 'local' AND n.via_mqtt = 0) OR (?2 = 'mqtt' AND n.via_mqtt = 1))
           AND (?3 = 0 OR (n.latitude IS NOT NULL AND n.longitude IS NOT NULL
                AND (n.latitude != 0.0 OR n.longitude != 0.0)))
         ORDER BY n.last_seen DESC";

    fn legacy_nodes(
        db: &Db,
        since: i64,
        filter: &str,
        positions_only: bool,
        stats_since: i64,
    ) -> Vec<serde_json::Value> {
        let conn = db.conn.lock().unwrap();
        // Positions used an unwindowed rf_stats; emulate by passing since = 0.
        let since = if positions_only { stats_since } else { since };
        let mut stmt = conn.prepare(LEGACY_NODES_SQL).unwrap();
        let rows = stmt
            .query_map(params![since, filter, positions_only as i64], |row| {
                let nid: i64 = row.get(0)?;
                Ok(DashboardNode {
                    node_id: format!("!{:08x}", nid as u32),
                    short_name: row.get(1)?,
                    long_name: row.get(2)?,
                    last_seen: row.get(3)?,
                    last_rf_seen: row.get(4)?,
                    latitude: row.get(5)?,
                    longitude: row.get(6)?,
                    via_mqtt: row.get::<_, i64>(7)? != 0,
                    last_hop: row.get::<_, Option<i64>>(8)?.map(|h| h as u32),
                    min_hop: row.get::<_, Option<i64>>(9)?.map(|h| h as u32),
                    avg_hop: row.get(10)?,
                    hop_samples: row.get::<_, i64>(11)? as u32,
                })
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows.into_iter()
            .map(|n| serde_json::to_value(n).unwrap())
            .collect()
    }

    fn to_values(nodes: Vec<DashboardNode>) -> Vec<serde_json::Value> {
        nodes
            .into_iter()
            .map(|n| serde_json::to_value(n).unwrap())
            .collect()
    }

    #[test]
    fn test_dashboard_node_queries_match_the_window_function_versions() {
        let db = setup_db();
        let now = Utc::now().timestamp();
        {
            let conn = db.conn.lock().unwrap();
            // (node, last_seen, via_mqtt, position)
            let nodes = [
                (1, now - 10, 0, Some((10.0, 20.0))),
                (2, now - 20, 0, None),
                (3, now - 30, 1, Some((11.0, 21.0))),
                (4, now - 40, 0, Some((0.0, 0.0))),
                (5, now - 50, 1, None),
                (6, now - 60, 0, Some((12.0, 22.0))),
                (7, now - 70, 0, None),
            ];
            for (id, seen, mqtt, pos) in nodes {
                conn.execute(
                    "INSERT INTO nodes (node_id, short_name, long_name, first_seen, last_seen,
                        via_mqtt, latitude, longitude) VALUES (?1, 'S', 'L', 0, ?2, ?3, ?4, ?5)",
                    params![id, seen, mqtt, pos.map(|p| p.0), pos.map(|p| p.1)],
                )
                .unwrap();
            }
            // (node, age secs, direction, via_mqtt, hop_count): several RF and MQTT packets,
            // packets without hops, an outgoing one, and a node (7) with no packets at all.
            let packets = [
                (1, 7200, "in", 0, Some(3)),
                (1, 5400, "in", 0, Some(1)),
                (1, 3600, "in", 0, Some(2)),
                (1, 1800, "in", 0, None),
                (1, 600, "in", 1, Some(5)),
                (1, 100, "out", 0, Some(0)),
                (2, 90_000, "in", 0, Some(4)),
                (2, 80_000, "in", 0, Some(4)),
                (2, 500, "in", 1, Some(1)),
                (3, 4000, "in", 1, Some(2)),
                (3, 3000, "in", 1, None),
                (3, 2000, "in", 0, None),
                (4, 300_000, "in", 0, Some(7)),
                (4, 200, "in", 0, Some(0)),
                (4, 200, "in", 0, Some(6)),
                (5, 1000, "in", 1, Some(3)),
                (5, 900, "in", 1, Some(3)),
                (6, 86_000, "in", 0, Some(2)),
                (6, 85_000, "in", 0, Some(2)),
                (6, 84_000, "in", 0, Some(3)),
                (6, 60, "in", 0, None),
                (6, 61, "in", 0, Some(1)),
                (8, 100, "in", 0, Some(1)),
                (2, 50, "in", 0, None),
            ];
            for (node, age, dir, mqtt, hops) in packets {
                conn.execute(
                    "INSERT INTO packets (timestamp, from_node, channel, text, direction,
                        via_mqtt, hop_count, packet_type) VALUES (?1, ?2, 0, '', ?3, ?4, ?5, 'text')",
                    params![now - age, node, dir, mqtt, hops],
                )
                .unwrap();
            }
        }

        for (hours, filter, name) in [
            (0, MqttFilter::All, "all"),
            (1, MqttFilter::All, "all"),
            (24, MqttFilter::All, "all"),
            (24, MqttFilter::LocalOnly, "local"),
            (24, MqttFilter::MqttOnly, "mqtt"),
            (0, MqttFilter::LocalOnly, "local"),
        ] {
            let since = if hours == 0 {
                0
            } else {
                Utc::now().timestamp() - hours as i64 * 3600
            };
            let new = to_values(db.dashboard_nodes(hours, filter).unwrap());
            let old = legacy_nodes(&db, since, name, false, 0);
            assert!(!new.is_empty() || name == "mqtt");
            assert_eq!(new, old, "nodes hours={hours} filter={name}");
        }

        let new = to_values(db.dashboard_positions().unwrap());
        let old = legacy_nodes(&db, 0, "all", true, 0);
        assert_eq!(new.len(), 3);
        assert_eq!(new, old, "positions");
    }

    #[test]
    fn test_dashboard_hops_window_index_is_used() {
        let db = setup_db();
        let conn = db.conn.lock().unwrap();
        let plan: Vec<String> = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT hop_count, COUNT(*) FROM packets
                 WHERE direction = 'in' AND hop_count IS NOT NULL AND timestamp > 5
                 GROUP BY hop_count ORDER BY hop_count",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter().any(|d| d.contains("idx_packets_hops_window")),
            "{plan:?}"
        );
    }

    fn insert_text_at(db: &Db, timestamp: i64) {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO packets (timestamp, from_node, channel, text, direction, via_mqtt,
                packet_type) VALUES (?1, 1, 0, 'x', 'in', 0, 'text')",
            params![timestamp],
        )
        .unwrap();
    }

    #[test]
    fn test_time_buckets_follow_the_timezone_offset() {
        let db = setup_db();
        // 2024-01-01 23:30:00 UTC
        insert_text_at(&db, 1_704_151_800);

        let hourly = |tz| {
            db.dashboard_throughput(0, MqttFilter::All, tz).unwrap()[0]
                .hour
                .clone()
        };
        assert_eq!(hourly(0), "2024-01-01 23:00");
        assert_eq!(hourly(480), "2024-01-02 07:00");
        assert_eq!(hourly(-300), "2024-01-01 18:00");
        // Half-hour zones shift the hour label's date and minute-of-hour correctly.
        assert_eq!(hourly(330), "2024-01-02 05:00");

        let packets = db
            .dashboard_packet_throughput(0, MqttFilter::All, None, 480)
            .unwrap();
        assert_eq!(packets[0].hour, "2024-01-02 07:00");

        let daily = db
            .dashboard_throughput(24 * 5000, MqttFilter::All, 480)
            .unwrap();
        assert_eq!(daily[0].hour, "2024-01-02");
        let daily_utc = db
            .dashboard_throughput(24 * 5000, MqttFilter::All, 0)
            .unwrap();
        assert_eq!(daily_utc[0].hour, "2024-01-01");
    }

    #[test]
    fn test_overview_node_count_respects_window_and_filter() {
        let db = setup_db();
        let now = Utc::now().timestamp();
        for (id, age, mqtt) in [
            (1i64, 60, 0),
            (2, 3600 * 2, 1),
            (3, 3600 * 30, 0),
            (4, 3600 * 100, 1),
        ] {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO nodes (node_id, first_seen, last_seen, via_mqtt) VALUES (?1, 0, ?2, ?3)",
                params![id, now - age, mqtt],
            )
            .unwrap();
        }
        let count = |hours, filter| {
            db.dashboard_overview(hours, filter, "T")
                .unwrap()
                .node_count
        };
        assert_eq!(count(24, MqttFilter::All), 2);
        assert_eq!(count(24, MqttFilter::LocalOnly), 1);
        assert_eq!(count(24, MqttFilter::MqttOnly), 1);
        assert_eq!(count(72, MqttFilter::All), 3);
        assert_eq!(count(0, MqttFilter::All), 4);
        assert_eq!(count(0, MqttFilter::MqttOnly), 2);
    }

    #[test]
    fn test_dashboard_throughput() {
        let db = setup_db();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            Some(0xBBBBBBBB),
            0,
            "Reply",
            "out",
            false,
            None,
            None,
            None,
            None,
            "text",
        )
        .unwrap();
        // Non-text packets should not appear in text throughput
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "",
            "in",
            false,
            Some(-75),
            Some(6.0),
            Some(1),
            Some(3),
            "position",
        )
        .unwrap();

        let buckets = db.dashboard_throughput(24, MqttFilter::All, 0).unwrap();
        assert!(!buckets.is_empty());
        let total_in: u64 = buckets.iter().map(|b| b.incoming).sum();
        let total_out: u64 = buckets.iter().map(|b| b.outgoing).sum();
        assert_eq!(total_in, 1);
        assert_eq!(total_out, 1);
    }

    #[test]
    fn test_dashboard_packet_throughput() {
        let db = setup_db();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "",
            "in",
            false,
            Some(-75),
            Some(6.0),
            Some(1),
            Some(3),
            "position",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "",
            "in",
            false,
            Some(-72),
            Some(7.0),
            Some(0),
            Some(3),
            "telemetry",
        )
        .unwrap();

        // All types
        let buckets = db
            .dashboard_packet_throughput(24, MqttFilter::All, None, 0)
            .unwrap();
        let total_in: u64 = buckets.iter().map(|b| b.incoming).sum();
        assert_eq!(total_in, 3);

        // Filter to specific types
        let types = vec!["position".to_string(), "telemetry".to_string()];
        let buckets = db
            .dashboard_packet_throughput(24, MqttFilter::All, Some(&types), 0)
            .unwrap();
        let total_in: u64 = buckets.iter().map(|b| b.incoming).sum();
        assert_eq!(total_in, 2);
    }

    #[test]
    fn test_dashboard_rssi() {
        let db = setup_db();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "World",
            "in",
            false,
            Some(-85),
            Some(3.0),
            Some(2),
            Some(3),
            "text",
        )
        .unwrap();

        let buckets = db.dashboard_rssi(24, MqttFilter::All).unwrap();
        assert!(!buckets.is_empty());
        let total: u64 = buckets.iter().map(|b| b.count).sum();
        assert_eq!(total, 2);
    }

    #[test]
    fn test_dashboard_hops() {
        let db = setup_db();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "World",
            "in",
            false,
            Some(-85),
            Some(3.0),
            Some(2),
            Some(3),
            "text",
        )
        .unwrap();

        let buckets = db.dashboard_hops(24, MqttFilter::All).unwrap();
        assert_eq!(buckets.len(), 2);
    }

    #[test]
    fn test_dashboard_positions() {
        let db = setup_db();
        db.upsert_node(0xAAAAAAAA, "A", "Alice", false).unwrap();
        db.upsert_node(0xBBBBBBBB, "B", "Bob", false).unwrap();
        db.update_position(0xAAAAAAAA, 25.0, 121.0).unwrap();
        // Bob has no position

        let positions = db.dashboard_positions().unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].node_id, "!aaaaaaaa");
    }

    #[test]
    fn test_log_packet_with_rf_metadata() {
        let db = setup_db();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            true,
            Some(-90),
            Some(5.5),
            Some(2),
            Some(3),
            "text",
        )
        .unwrap();

        // Verify it was stored by querying back
        let overview = db
            .dashboard_overview(24, MqttFilter::MqttOnly, "Test")
            .unwrap();
        assert_eq!(overview.messages_in, 1);

        let local = db
            .dashboard_overview(24, MqttFilter::LocalOnly, "Test")
            .unwrap();
        assert_eq!(local.messages_in, 0);
    }

    #[test]
    fn test_log_packet_types() {
        let db = setup_db();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "",
            "in",
            false,
            Some(-75),
            Some(6.0),
            Some(1),
            Some(3),
            "position",
        )
        .unwrap();
        db.log_packet(
            0xAAAAAAAA, None, 0, "", "in", false, None, None, None, None, "nodeinfo",
        )
        .unwrap();

        let overview = db.dashboard_overview(24, MqttFilter::All, "Test").unwrap();
        assert_eq!(overview.messages_in, 1); // Only text
        assert_eq!(overview.packets_in, 3); // All types
    }

    #[test]
    fn test_packet_throughput_rejects_invalid_types() {
        let db = setup_db();
        db.log_packet(
            0xAAAAAAAA,
            None,
            0,
            "Hello",
            "in",
            false,
            Some(-80),
            Some(5.0),
            Some(1),
            Some(3),
            "text",
        )
        .unwrap();

        // Invalid type names should be silently filtered out, returning empty
        let types = vec!["'; DROP TABLE packets; --".to_string()];
        let buckets = db
            .dashboard_packet_throughput(24, MqttFilter::All, Some(&types), 0)
            .unwrap();
        assert!(buckets.is_empty());

        // Mix of valid and invalid — only valid types are used
        let types = vec!["text".to_string(), "fake_injection".to_string()];
        let buckets = db
            .dashboard_packet_throughput(24, MqttFilter::All, Some(&types), 0)
            .unwrap();
        let total_in: u64 = buckets.iter().map(|b| b.incoming).sum();
        assert_eq!(total_in, 1);
    }
}
