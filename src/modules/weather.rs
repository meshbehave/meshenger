use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::db::Db;
use crate::message::{CommandScope, Destination, MessageContext, Response};
use crate::module::Module;

const API_URL: &str = "https://api.open-meteo.com/v1/forecast";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const CACHE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy)]
struct Forecast {
    temp: f64,
    humidity: f64,
    weather_code: u64,
    wind: f64,
}

pub struct WeatherModule {
    latitude: f64,
    longitude: f64,
    units: String,
    /// Shared so connections are reused, and so a stalled API cannot block the event loop
    /// longer than the request timeout.
    client: reqwest::Client,
    api_url: String,
    cache_ttl: Duration,
    /// Successful forecasts by location rounded to ~1 km.
    cache: Mutex<HashMap<(i64, i64), (Instant, Forecast)>>,
}

impl WeatherModule {
    pub fn new(latitude: f64, longitude: f64, units: String) -> Self {
        Self::with_settings(
            latitude,
            longitude,
            units,
            API_URL.to_string(),
            CONNECT_TIMEOUT,
            REQUEST_TIMEOUT,
            CACHE_TTL,
        )
    }

    fn with_settings(
        latitude: f64,
        longitude: f64,
        units: String,
        api_url: String,
        connect_timeout: Duration,
        request_timeout: Duration,
        cache_ttl: Duration,
    ) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .timeout(request_timeout)
            .build()
            .expect("weather HTTP client");
        Self {
            latitude,
            longitude,
            units,
            client,
            api_url,
            cache_ttl,
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn cache_key(lat: f64, lon: f64) -> (i64, i64) {
        ((lat * 100.0).round() as i64, (lon * 100.0).round() as i64)
    }

    fn cached(&self, key: (i64, i64)) -> Option<Forecast> {
        let cache = self.cache.lock().unwrap();
        match cache.get(&key) {
            Some((at, forecast)) if at.elapsed() < self.cache_ttl => Some(*forecast),
            _ => None,
        }
    }

    fn store(&self, key: (i64, i64), forecast: Forecast) {
        let mut cache = self.cache.lock().unwrap();
        let ttl = self.cache_ttl;
        cache.retain(|_, (at, _)| at.elapsed() < ttl);
        cache.insert(key, (Instant::now(), forecast));
    }

    /// Fetches a forecast. The error is the text to send back to the user.
    async fn fetch(&self, lat: f64, lon: f64) -> Result<Forecast, String> {
        let url = format!(
            "{}?latitude={}&longitude={}\
             &current=temperature_2m,relative_humidity_2m,weather_code,wind_speed_10m\
             &temperature_unit={}&wind_speed_unit={}",
            self.api_url,
            lat,
            lon,
            self.temperature_unit(),
            self.wind_unit(),
        );

        let resp = self.client.get(&url).send().await.map_err(|e| {
            // The error's Display embeds the URL, which carries the node's coordinates.
            let timed_out = e.is_timeout();
            log::error!("Weather API request failed: {}", e.without_url());
            if timed_out {
                "Weather unavailable (timeout)".to_string()
            } else {
                "Weather unavailable (request failed)".to_string()
            }
        })?;

        if !resp.status().is_success() {
            let status = resp.status();
            log::error!("Weather API returned HTTP {}", status);
            return Err(format!("Weather unavailable (HTTP {})", status.as_u16()));
        }

        let json: serde_json::Value = resp.json().await.map_err(|e| {
            let timed_out = e.is_timeout();
            log::error!("Weather API response unreadable: {}", e.without_url());
            if timed_out {
                "Weather unavailable (timeout)".to_string()
            } else {
                "Weather unavailable (bad API response)".to_string()
            }
        })?;

        let current = match json.get("current") {
            Some(c) if c.is_object() => c,
            _ => {
                log::error!("Weather API response missing 'current' object: {}", json);
                return Err("Weather unavailable (bad API response)".to_string());
            }
        };

        Ok(Forecast {
            temp: current["temperature_2m"].as_f64().unwrap_or(0.0),
            humidity: current["relative_humidity_2m"].as_f64().unwrap_or(0.0),
            weather_code: current["weather_code"].as_u64().unwrap_or(0),
            wind: current["wind_speed_10m"].as_f64().unwrap_or(0.0),
        })
    }

    fn temperature_unit(&self) -> &str {
        if self.units == "imperial" {
            "fahrenheit"
        } else {
            "celsius"
        }
    }

    fn temp_symbol(&self) -> &str {
        if self.units == "imperial" {
            "°F"
        } else {
            "°C"
        }
    }

    fn wind_unit(&self) -> &str {
        if self.units == "imperial" {
            "mph"
        } else {
            "kmh"
        }
    }

    fn wind_symbol(&self) -> &str {
        if self.units == "imperial" {
            "mph"
        } else {
            "km/h"
        }
    }

    fn is_imperial(&self) -> bool {
        self.units == "imperial"
    }

    fn secondary_temp_symbol(&self) -> &str {
        if self.is_imperial() {
            "°C"
        } else {
            "°F"
        }
    }

    fn secondary_wind_symbol(&self) -> &str {
        if self.is_imperial() {
            "km/h"
        } else {
            "mph"
        }
    }

    fn secondary_temp_value(&self, primary: f64) -> f64 {
        if self.is_imperial() {
            (primary - 32.0) * (5.0 / 9.0)
        } else {
            primary * (9.0 / 5.0) + 32.0
        }
    }

    fn secondary_wind_value(&self, primary: f64) -> f64 {
        if self.is_imperial() {
            primary * 1.609_344
        } else {
            primary * 0.621_371
        }
    }
}

fn wmo_code_to_description(code: u64) -> &'static str {
    match code {
        0 => "Clear sky",
        1 => "Mainly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 | 48 => "Foggy",
        51 | 53 | 55 => "Drizzle",
        56 | 57 => "Freezing drizzle",
        61 | 63 | 65 => "Rain",
        66 | 67 => "Freezing rain",
        71 | 73 | 75 => "Snowfall",
        77 => "Snow grains",
        80..=82 => "Rain showers",
        85 | 86 => "Snow showers",
        95 => "Thunderstorm",
        96 | 99 => "Thunderstorm w/ hail",
        _ => "Unknown",
    }
}

#[async_trait]
impl Module for WeatherModule {
    fn name(&self) -> &str {
        "weather"
    }

    fn description(&self) -> &str {
        "Weather forecast"
    }

    fn commands(&self) -> &[&str] {
        &["weather"]
    }

    fn scope(&self) -> CommandScope {
        CommandScope::Both
    }

    async fn handle_command(
        &self,
        _command: &str,
        _args: &str,
        ctx: &MessageContext,
        db: &Db,
    ) -> Result<Option<Vec<Response>>, Box<dyn std::error::Error + Send + Sync>> {
        // Use sender's position if available, otherwise fall back to configured default
        let (lat, lon, location_note) = match db.get_node_position(ctx.sender_id)? {
            Some((lat, lon)) => (lat, lon, " (your location)"),
            None => (self.latitude, self.longitude, ""),
        };

        let key = Self::cache_key(lat, lon);
        let forecast = match self.cached(key) {
            Some(forecast) => forecast,
            None => match self.fetch(lat, lon).await {
                Ok(forecast) => {
                    self.store(key, forecast);
                    forecast
                }
                Err(text) => {
                    return Ok(Some(vec![Response {
                        text,
                        destination: Destination::Sender,
                        channel: ctx.channel,
                        reply_id: None,
                    }]));
                }
            },
        };
        let Forecast {
            temp,
            humidity,
            weather_code,
            wind,
        } = forecast;

        let conditions = wmo_code_to_description(weather_code);
        let temp_secondary = self.secondary_temp_value(temp);
        let wind_secondary = self.secondary_wind_value(wind);

        let text = format!(
            "Weather{}: {:.0}{} / {:.0}{} {}\nHumidity: {:.0}% Wind: {:.0}{} / {:.0}{}",
            location_note,
            temp,
            self.temp_symbol(),
            temp_secondary,
            self.secondary_temp_symbol(),
            conditions,
            humidity,
            wind,
            self.wind_symbol(),
            wind_secondary,
            self.secondary_wind_symbol(),
        );

        Ok(Some(vec![Response {
            text,
            destination: Destination::Sender,
            channel: ctx.channel,
            reply_id: None,
        }]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wmo_codes() {
        assert_eq!(wmo_code_to_description(0), "Clear sky");
        assert_eq!(wmo_code_to_description(1), "Mainly clear");
        assert_eq!(wmo_code_to_description(2), "Partly cloudy");
        assert_eq!(wmo_code_to_description(3), "Overcast");
        assert_eq!(wmo_code_to_description(45), "Foggy");
        assert_eq!(wmo_code_to_description(48), "Foggy");
        assert_eq!(wmo_code_to_description(61), "Rain");
        assert_eq!(wmo_code_to_description(80), "Rain showers");
        assert_eq!(wmo_code_to_description(81), "Rain showers");
        assert_eq!(wmo_code_to_description(82), "Rain showers");
        assert_eq!(wmo_code_to_description(95), "Thunderstorm");
        assert_eq!(wmo_code_to_description(96), "Thunderstorm w/ hail");
        assert_eq!(wmo_code_to_description(999), "Unknown");
    }

    #[test]
    fn test_metric_units() {
        let module = WeatherModule::new(25.0, 121.0, "metric".to_string());
        assert_eq!(module.temperature_unit(), "celsius");
        assert_eq!(module.temp_symbol(), "°C");
        assert_eq!(module.wind_unit(), "kmh");
        assert_eq!(module.wind_symbol(), "km/h");
        assert_eq!(module.secondary_temp_symbol(), "°F");
        assert_eq!(module.secondary_wind_symbol(), "mph");
        assert!((module.secondary_temp_value(25.0) - 77.0).abs() < 0.01);
        assert!((module.secondary_wind_value(10.0) - 6.21371).abs() < 0.01);
    }

    #[test]
    fn test_imperial_units() {
        let module = WeatherModule::new(25.0, 121.0, "imperial".to_string());
        assert_eq!(module.temperature_unit(), "fahrenheit");
        assert_eq!(module.temp_symbol(), "°F");
        assert_eq!(module.wind_unit(), "mph");
        assert_eq!(module.wind_symbol(), "mph");
        assert_eq!(module.secondary_temp_symbol(), "°C");
        assert_eq!(module.secondary_wind_symbol(), "km/h");
        assert!((module.secondary_temp_value(77.0) - 25.0).abs() < 0.01);
        assert!((module.secondary_wind_value(10.0) - 16.09344).abs() < 0.01);
    }

    #[test]
    fn test_module_metadata() {
        let module = WeatherModule::new(25.0, 121.0, "metric".to_string());
        assert_eq!(module.name(), "weather");
        assert_eq!(module.commands(), &["weather"]);
        assert_eq!(module.scope(), CommandScope::Both);
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const BODY: &str = r#"{"current":{"temperature_2m":20.0,"relative_humidity_2m":55.0,"weather_code":2,"wind_speed_10m":10.0}}"#;

    /// Minimal HTTP server. `respond` false accepts connections and never answers.
    async fn fake_api(respond: bool) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/forecast", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    if respond {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                            BODY.len(),
                            BODY
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                });
            }
        });
        (url, hits)
    }

    fn module(url: String, request_timeout: Duration, ttl: Duration) -> WeatherModule {
        WeatherModule::with_settings(
            25.0,
            121.0,
            "metric".to_string(),
            url,
            Duration::from_millis(500),
            request_timeout,
            ttl,
        )
    }

    fn ctx() -> MessageContext {
        MessageContext {
            sender_id: 1,
            sender_name: "n".to_string(),
            channel: 0,
            is_dm: true,
            rssi: 0,
            snr: 0.0,
            hop_count: 0,
            hop_start: 0,
            hop_limit: 0,
            via_mqtt: false,
            packet_id: 0,
        }
    }

    async fn ask(m: &WeatherModule) -> String {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let out = m.handle_command("weather", "", &ctx(), &db).await.unwrap();
        out.unwrap().remove(0).text
    }

    #[tokio::test]
    async fn a_stalled_api_times_out_with_the_unavailable_wording() {
        let (url, _) = fake_api(false).await;
        let m = module(url, Duration::from_millis(200), CACHE_TTL);
        let started = Instant::now();
        assert_eq!(ask(&m).await, "Weather unavailable (timeout)");
        assert!(started.elapsed() < Duration::from_secs(3));
        // A failure is not cached.
        assert!(m.cached(WeatherModule::cache_key(25.0, 121.0)).is_none());
    }

    #[tokio::test]
    async fn a_successful_forecast_is_cached_for_the_ttl() {
        let (url, hits) = fake_api(true).await;
        let m = module(url, Duration::from_secs(2), CACHE_TTL);
        let first = ask(&m).await;
        assert!(first.contains("20°C"), "{first}");
        assert!(first.contains("Partly cloudy"), "{first}");
        assert_eq!(ask(&m).await, first);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_expired_forecast_is_fetched_again() {
        let (url, hits) = fake_api(true).await;
        let m = module(url, Duration::from_secs(2), Duration::ZERO);
        ask(&m).await;
        ask(&m).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn nearby_positions_share_a_cache_entry() {
        assert_eq!(
            WeatherModule::cache_key(25.0301, 121.5602),
            WeatherModule::cache_key(25.0333, 121.5649)
        );
        assert_ne!(
            WeatherModule::cache_key(25.03, 121.56),
            WeatherModule::cache_key(25.05, 121.56)
        );
    }
}
