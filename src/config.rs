use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub connection: ConnectionConfig,
    pub bot: BotConfig,
    pub welcome: WelcomeConfig,
    pub weather: WeatherConfig,
    #[serde(default)]
    pub traceroute_probe: TracerouteProbeConfig,
    pub modules: HashMap<String, ModuleConfig>,
    #[serde(default)]
    pub bridge: BridgeConfig,
    #[serde(default)]
    pub dashboard: DashboardConfig,
}

#[derive(Debug, Deserialize)]
pub struct DashboardConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_dashboard_bind")]
    pub bind_address: String,
    /// Offset from UTC, in minutes, applied to chart time buckets so hourly labels are local.
    #[serde(default = "default_timezone_offset_minutes")]
    pub timezone_offset_minutes: i32,
}

fn default_timezone_offset_minutes() -> i32 {
    480
}

impl Default for DashboardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_address: default_dashboard_bind(),
            timezone_offset_minutes: default_timezone_offset_minutes(),
        }
    }
}

fn default_dashboard_bind() -> String {
    "0.0.0.0:9000".to_string()
}

#[derive(Debug, Deserialize)]
pub struct TracerouteProbeConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_traceroute_interval_secs")]
    pub interval_secs: u64,
    #[serde(default = "default_traceroute_interval_jitter_pct")]
    pub interval_jitter_pct: f64,
    #[serde(default = "default_traceroute_recent_secs")]
    pub recent_seen_within_secs: u64,
    #[serde(default = "default_traceroute_cooldown_secs")]
    pub per_node_cooldown_secs: u64,
    #[serde(default = "default_traceroute_channel")]
    pub mesh_channel: u32,
}

impl Default for TracerouteProbeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: default_traceroute_interval_secs(),
            interval_jitter_pct: default_traceroute_interval_jitter_pct(),
            recent_seen_within_secs: default_traceroute_recent_secs(),
            per_node_cooldown_secs: default_traceroute_cooldown_secs(),
            mesh_channel: default_traceroute_channel(),
        }
    }
}

fn default_traceroute_interval_secs() -> u64 {
    900
}

fn default_traceroute_interval_jitter_pct() -> f64 {
    0.20
}

fn default_traceroute_recent_secs() -> u64 {
    3600
}

fn default_traceroute_cooldown_secs() -> u64 {
    21600
}

fn default_traceroute_channel() -> u32 {
    0
}

#[derive(Debug, Deserialize, Default)]
pub struct BridgeConfig {
    pub telegram: Option<TelegramConfig>,
    pub discord: Option<DiscordConfig>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TelegramConfig {
    #[serde(default)]
    pub enabled: bool,
    pub bot_token: String,
    pub chat_id: i64,
    #[serde(default)]
    pub mesh_channel: u32,
    #[serde(default = "default_bridge_direction")]
    pub direction: String,
    #[serde(default = "default_telegram_format")]
    pub format: String,
}

fn default_bridge_direction() -> String {
    "both".to_string()
}

fn default_telegram_format() -> String {
    "[{name}] {message}".to_string()
}

fn default_discord_format() -> String {
    "**{name}**: {message}".to_string()
}

#[derive(Debug, Deserialize, Clone)]
pub struct DiscordConfig {
    #[serde(default)]
    pub enabled: bool,
    pub bot_token: String,
    pub channel_id: u64,
    #[serde(default)]
    pub mesh_channel: u32,
    #[serde(default = "default_bridge_direction")]
    pub direction: String,
    #[serde(default = "default_discord_format")]
    pub format: String,
}

#[derive(Debug, Deserialize)]
pub struct ConnectionConfig {
    /// Node address. In the split topology this is the write address (the proxy's read-write port).
    pub address: String,
    /// When set, reading happens on this address over a long-lived link and `address` is
    /// opened only to send. Meant for phoneapi-proxy's read-only port.
    #[serde(default)]
    pub read_address: Option<String>,
    /// Split topology: close the write link this long after the last send, once the queue is empty.
    #[serde(default = "default_write_linger")]
    pub write_linger_secs: u64,
    /// Deprecated. Old configs set this; when present it replaces `reconnect_max_delay_secs`.
    #[serde(default)]
    pub reconnect_delay_secs: Option<u64>,
    /// Upper bound of the exponential reconnect delay (1 s, 2 s, 4 s, ...).
    #[serde(default = "default_reconnect_max_delay")]
    pub reconnect_max_delay_secs: u64,
    /// The read link is closed, and reconnected with backoff, after this long without any
    /// bytes. The proxy answers each 30 s heartbeat, so silence means a dead link. 0 disables it.
    #[serde(default = "default_read_idle_timeout")]
    pub read_idle_timeout_secs: u64,
}

fn default_read_idle_timeout() -> u64 {
    120
}

fn default_reconnect_max_delay() -> u64 {
    60
}

fn default_write_linger() -> u64 {
    3
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Topology {
    /// One link reads and writes.
    Single { addr: String },
    /// A long-lived read link, and a write link that opens only when there is something to send.
    Split {
        read_addr: String,
        write_addr: String,
    },
}

impl ConnectionConfig {
    pub fn topology(&self) -> Topology {
        match &self.read_address {
            Some(read_addr) => Topology::Split {
                read_addr: read_addr.clone(),
                write_addr: self.address.clone(),
            },
            None => Topology::Single {
                addr: self.address.clone(),
            },
        }
    }

    /// `None` when `read_idle_timeout_secs` is 0, which disables the watchdog.
    pub fn read_idle_timeout(&self) -> Option<std::time::Duration> {
        (self.read_idle_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.read_idle_timeout_secs))
    }

    /// Cap for the reconnect delay, honoring the deprecated `reconnect_delay_secs`.
    pub fn reconnect_cap(&self) -> std::time::Duration {
        let secs = self
            .reconnect_delay_secs
            .unwrap_or(self.reconnect_max_delay_secs);
        std::time::Duration::from_secs(secs.max(1))
    }
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct BotConfig {
    pub name: String,
    #[serde(default = "default_db_path")]
    pub db_path: String,
    #[serde(default = "default_command_prefix")]
    pub command_prefix: String,
    #[serde(default = "default_rate_limit_commands")]
    pub rate_limit_commands: usize,
    #[serde(default = "default_rate_limit_window")]
    pub rate_limit_window_secs: u64,
    #[serde(default = "default_send_delay_ms")]
    pub send_delay_ms: u64,
    #[serde(default = "default_max_message_len")]
    pub max_message_len: usize,
    #[serde(default = "default_startup_grace_secs")]
    pub startup_grace_secs: u64,
}

fn default_rate_limit_commands() -> usize {
    5
}

fn default_rate_limit_window() -> u64 {
    60
}

fn default_send_delay_ms() -> u64 {
    1500
}

fn default_max_message_len() -> usize {
    220
}

fn default_startup_grace_secs() -> u64 {
    30
}

fn default_command_prefix() -> String {
    "!".to_string()
}

fn default_db_path() -> String {
    "meshenger.db".to_string()
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct WelcomeConfig {
    pub enabled: bool,
    pub message: String,
    pub welcome_back_message: String,
    pub absence_threshold_hours: u64,
    #[serde(default)]
    pub whitelist: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct WeatherConfig {
    pub latitude: f64,
    pub longitude: f64,
    pub units: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ModuleConfig {
    pub enabled: bool,
    pub scope: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let content = std::fs::read_to_string(path)?;
        let config: Config = toml::from_str(&content)?;
        if config.connection.reconnect_delay_secs.is_some() {
            log::warn!(
                "[connection] reconnect_delay_secs is deprecated; it now caps the exponential backoff. Use reconnect_max_delay_secs"
            );
        }
        Ok(config)
    }

    pub fn is_module_enabled(&self, name: &str) -> bool {
        self.modules.get(name).map(|m| m.enabled).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(toml_text: &str) -> ConnectionConfig {
        toml::from_str(toml_text).unwrap()
    }

    #[test]
    fn zero_read_idle_timeout_disables_the_watchdog() {
        let c = conn("address = \"h:4403\"\nread_idle_timeout_secs = 0");
        assert_eq!(c.read_idle_timeout(), None);
        let c = conn("address = \"h:4403\"");
        assert_eq!(
            c.read_idle_timeout(),
            Some(std::time::Duration::from_secs(120))
        );
    }

    #[test]
    fn reconnect_cap_defaults_to_60s() {
        let c = conn("address = \"h:4403\"");
        assert_eq!(c.reconnect_cap(), std::time::Duration::from_secs(60));
    }

    #[test]
    fn deprecated_reconnect_delay_becomes_the_cap() {
        let c = conn("address = \"h:4403\"\nreconnect_delay_secs = 5");
        assert_eq!(c.reconnect_cap(), std::time::Duration::from_secs(5));
    }

    #[test]
    fn read_address_selects_the_split_topology() {
        let single = conn("address = \"h:4403\"");
        assert_eq!(
            single.topology(),
            Topology::Single {
                addr: "h:4403".into()
            }
        );
        assert_eq!(single.write_linger_secs, 3);

        let split = conn("address = \"h:4403\"\nread_address = \"h:4404\"\nwrite_linger_secs = 7");
        assert_eq!(
            split.topology(),
            Topology::Split {
                read_addr: "h:4404".into(),
                write_addr: "h:4403".into()
            }
        );
        assert_eq!(split.write_linger_secs, 7);
    }

    #[test]
    fn explicit_max_delay_is_used() {
        let c = conn("address = \"h:4403\"\nreconnect_max_delay_secs = 20");
        assert_eq!(c.reconnect_cap(), std::time::Duration::from_secs(20));
    }
}
