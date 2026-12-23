//! Outdoor weather shown in the web page's top status bar.
//!
//! The only source at present is an Ecowitt weather station's public share
//! link (`https://www.ecowitt.net/home/share?authorize=...`). The share page
//! is a JavaScript app, so this reads the same JSON endpoints it calls:
//! first `index/get_device_list` to find the station's device id, then
//! `index/home` for the current outdoor reading. The share code stays on the
//! server and is never sent to the browser.
//!
//! A background thread polls every `poll_secs` seconds (2 minutes by default;
//! gentle on the share link's click limit). The last reading is kept in
//! memory and exposed in `GET /api/status`; a failed refresh keeps the last
//! reading and marks it stale.

use crate::engine::Engine;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DEVICE_LIST_URL: &str = "https://www.ecowitt.net/index/get_device_list";
const HOME_URL: &str = "https://www.ecowitt.net/index/home";
pub const DEFAULT_POLL_SECS: u64 = 120;
const MIN_POLL_SECS: u64 = 30;
const MAX_POLL_SECS: u64 = 3600;

/// `[weather]` in the config.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WeatherConfig {
    /// An Ecowitt share link (or just its authorize code). Empty = off.
    #[serde(default)]
    pub ecowitt_share: String,
    /// How often to read the station, in seconds (30..3600; default 120).
    #[serde(default = "default_poll_secs")]
    pub poll_secs: u64,
}

fn default_poll_secs() -> u64 {
    DEFAULT_POLL_SECS
}

impl Default for WeatherConfig {
    fn default() -> Self {
        WeatherConfig { ecowitt_share: String::new(), poll_secs: DEFAULT_POLL_SECS }
    }
}

impl WeatherConfig {
    pub fn is_default(&self) -> bool {
        self.ecowitt_share.trim().is_empty() && self.poll_secs == DEFAULT_POLL_SECS
    }
}

/// The outdoor figures kept from the last successful read.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub temperature: f64,
    /// Display unit as Ecowitt gives it, normalized to "°F" / "°C".
    pub unit: String,
    pub humidity: Option<f64>,
    /// The station's own last-report time, in Ecowitt's wording ("Today 21:13").
    pub time: Option<String>,
}

#[derive(Default)]
struct Inner {
    reading: Option<Reading>,
    /// Server time of the last successful read (Unix seconds).
    updated_at: Option<i64>,
    /// The last refresh error, if it has not worked since.
    error: Option<String>,
}

/// The latest weather reading, shared between the poller and `/api/status`.
#[derive(Default)]
pub struct Weather {
    inner: Mutex<Inner>,
}

impl Weather {
    pub fn status_json(&self) -> Value {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = serde_json::Map::new();
        if let Some(r) = &g.reading {
            out.insert("temperature".into(), json!(r.temperature));
            out.insert("unit".into(), json!(r.unit));
            if let Some(h) = r.humidity {
                out.insert("humidity".into(), json!(h));
            }
            if let Some(t) = &r.time {
                out.insert("time".into(), json!(t));
            }
            if let Some(u) = g.updated_at {
                out.insert("updated_at".into(), json!(u));
            }
        }
        out.insert("stale".into(), json!(g.reading.is_some() && g.error.is_some()));
        if let Some(e) = &g.error {
            out.insert("error".into(), json!(e));
        }
        Value::Object(out)
    }

    fn set_reading(&self, r: Reading, now: i64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.reading = Some(r);
        g.updated_at = Some(now);
        g.error = None;
    }

    fn set_error(&self, e: String) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).error = Some(e);
    }

    fn clear(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.reading = None;
        g.updated_at = None;
        g.error = None;
    }
}

/// Start the weather poller thread.
pub fn start(engine: Arc<Engine>) {
    let _ = std::thread::Builder::new().name("weather".into()).spawn(move || poll_loop(engine));
}

fn poll_loop(engine: Arc<Engine>) {
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut last_code = String::new();
    let mut device_id: Option<String> = None;
    let mut last_error: Option<String> = None;
    let mut had_reading = false;
    loop {
        let (raw, poll_secs) = {
            let cfg = engine.config.lock().unwrap_or_else(|e| e.into_inner());
            (cfg.weather.ecowitt_share.clone(), cfg.weather.poll_secs.clamp(MIN_POLL_SECS, MAX_POLL_SECS))
        };
        let code = normalize_share(&raw);
        if code.is_empty() {
            if !last_code.is_empty() {
                engine.weather.clear();
                last_code.clear();
                device_id = None;
                last_error = None;
                had_reading = false;
            }
            std::thread::sleep(Duration::from_secs(30));
            continue;
        }
        if code != last_code {
            engine.weather.clear();
            last_code = code.clone();
            device_id = None;
            last_error = None;
            had_reading = false;
        }
        match fetch_reading(&agent, &code, &mut device_id) {
            Ok(r) => {
                if !had_reading {
                    tracing::info!("weather: reading {} {} from Ecowitt", r.temperature, r.unit);
                } else if last_error.take().is_some() {
                    tracing::info!("weather: Ecowitt reading restored");
                }
                had_reading = true;
                engine.weather.set_reading(r, chrono::Utc::now().timestamp());
            }
            Err(e) => {
                if last_error.as_deref() != Some(&e) {
                    tracing::warn!("weather: {e}");
                    last_error = Some(e.clone());
                }
                engine.weather.set_error(e);
            }
        }
        std::thread::sleep(Duration::from_secs(poll_secs));
    }
}

/// Accept either the raw share code or the whole share link, and return the
/// code to send to Ecowitt.
pub fn normalize_share(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let query = if let Some((_, q)) = s.split_once('?') {
        q
    } else if s.contains('=') {
        s
    } else {
        return s.to_string();
    };
    let query = query.split('#').next().unwrap_or(query);
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == "authorize" {
            return v.trim().to_string();
        }
    }
    s.to_string()
}

fn fetch_reading(agent: &ureq::Agent, code: &str, device_id: &mut Option<String>) -> Result<Reading, String> {
    if device_id.is_none() {
        let v = post_form(agent, DEVICE_LIST_URL, &[("authorize", code)])?;
        let id = parse_device_list(&v)?;
        *device_id = Some(id);
    }
    let id = device_id.as_deref().unwrap_or_default().to_string();
    let v = post_form(agent, HOME_URL, &[("authorize", code), ("device_id", &id)]);
    let reading = match v {
        Ok(v) => parse_home(&v),
        Err(e) => Err(e),
    };
    if reading.is_err() {
        // The station may have been replaced or the share changed: look the
        // device up again next time.
        *device_id = None;
    }
    reading
}

fn post_form(agent: &ureq::Agent, url: &str, pairs: &[(&str, &str)]) -> Result<Value, String> {
    let mut enc = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        enc.append_pair(k, v);
    }
    let body = enc.finish();
    let mut resp = agent
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", concat!("AmberSight/", env!("CARGO_PKG_VERSION")))
        .send(body)
        .map_err(|e| format!("Ecowitt request failed: {e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("Ecowitt answered HTTP {status}"));
    }
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(1 << 20)
        .read_to_vec()
        .map_err(|e| format!("Ecowitt reply could not be read: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|_| "Ecowitt's reply is not valid JSON".to_string())
}

fn check_errcode(v: &Value) -> Result<(), String> {
    let ok = match v.get("errcode") {
        Some(Value::String(s)) => s.trim() == "0",
        Some(Value::Number(n)) => n.as_i64() == Some(0),
        _ => false,
    };
    if ok {
        return Ok(());
    }
    let msg = v.get("errmsg").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("the request was refused");
    Err(format!("Ecowitt: {msg}"))
}

fn parse_device_list(v: &Value) -> Result<String, String> {
    check_errcode(v)?;
    let list = v.get("list").and_then(Value::as_array).ok_or_else(|| "Ecowitt listed no devices for this share".to_string())?;
    let is_station = |d: &&Value| {
        d.get("type").and_then(|t| t.as_i64().or_else(|| t.as_str().and_then(|s| s.trim().parse().ok()))) == Some(1)
    };
    let dev = list.iter().find(is_station).or_else(|| list.first()).ok_or_else(|| "Ecowitt listed no devices for this share".to_string())?;
    dev.get("device_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "Ecowitt's device list has no device id".to_string())
}

fn parse_home(v: &Value) -> Result<Reading, String> {
    check_errcode(v)?;
    let temp = v.pointer("/data/temp").ok_or_else(|| "the Ecowitt share has no temperature data".to_string())?;
    let data = if let Some(obj) = temp.get("data").and_then(Value::as_object) {
        obj
    } else if let Some(arr) = temp.as_array() {
        arr.iter()
            .filter_map(|t| t.get("data").and_then(Value::as_object))
            .find(|d| d.contains_key("tempf") || d.contains_key("tempc") || d.contains_key("temp"))
            .ok_or_else(|| "the Ecowitt share has no outdoor temperature".to_string())?
    } else if let Some(obj) = temp.as_object() {
        obj
    } else {
        return Err("the Ecowitt share has no temperature data".to_string());
    };
    let (fallback, field) = [("tempf", "°F"), ("tempc", "°C"), ("temp", "°")]
        .iter()
        .find_map(|(k, fallback)| data.get(*k).map(|f| (*fallback, f)))
        .or_else(|| {
            data.iter().find_map(|(k, f)| {
                let name = f.get("name").and_then(Value::as_str).unwrap_or(k.as_str());
                match name {
                    "tempf" => Some(("°F", f)),
                    "tempc" => Some(("°C", f)),
                    "temp" => Some(("°", f)),
                    _ => None,
                }
            })
        })
        .ok_or_else(|| "the Ecowitt share has no outdoor temperature".to_string())?;
    let temperature = field_num(field.get("value")).ok_or_else(|| "the Ecowitt reading has no temperature value".to_string())?;
    let unit = field_unit(field, fallback);
    let humidity = data.get("humidity").and_then(|h| field_num(h.get("value")));
    let time = field.get("time").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    Ok(Reading { temperature, unit, humidity, time })
}

fn field_num(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    n.is_finite().then_some(n)
}

fn field_unit(field: &Value, fallback: &str) -> String {
    let raw = field.get("unit").and_then(Value::as_str).map(str::trim).unwrap_or("");
    match raw {
        "℉" | "°F" | "°f" | "F" | "f" => "°F".to_string(),
        "℃" | "°C" | "°c" | "C" | "c" => "°C".to_string(),
        "" => fallback.to_string(),
        other => other.to_string(),
    }
}

/// `GET /api/status` weather field: null when no share is configured.
pub fn status_json(engine: &Engine) -> Value {
    let configured = {
        let cfg = engine.config.lock().unwrap_or_else(|e| e.into_inner());
        !normalize_share(&cfg.weather.ecowitt_share).is_empty()
    };
    if !configured {
        return Value::Null;
    }
    engine.weather.status_json()
}

/// Read an Ecowitt share now (for tests and manual checks).
#[allow(dead_code)]
pub fn fetch_now(share: &str) -> Result<Reading> {
    let code = normalize_share(share);
    if code.is_empty() {
        return Err(anyhow!("no Ecowitt share code given"));
    }
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut id = None;
    fetch_reading(&agent, &code, &mut id).map_err(|e| anyhow!(e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_section_parses_with_default_interval() {
        let cfg: crate::config::Config = toml::from_str("[weather]\necowitt_share = \"https://www.ecowitt.net/home/share?authorize=M08PAW\"\n").unwrap();
        assert_eq!(cfg.weather.ecowitt_share, "https://www.ecowitt.net/home/share?authorize=M08PAW");
        assert_eq!(cfg.weather.poll_secs, DEFAULT_POLL_SECS);
        let cfg: crate::config::Config = toml::from_str("[weather]\necowitt_share = \"M08PAW\"\npoll_secs = 300\n").unwrap();
        assert_eq!(cfg.weather.poll_secs, 300);
        let cfg: crate::config::Config = toml::from_str("").unwrap();
        assert!(cfg.weather.is_default());
    }

    #[test]
    fn share_can_be_a_link_or_a_code() {
        assert_eq!(normalize_share("M08PAW"), "M08PAW");
        assert_eq!(normalize_share("  M08PAW  "), "M08PAW");
        assert_eq!(normalize_share("https://www.ecowitt.net/home/share?authorize=M08PAW"), "M08PAW");
        assert_eq!(normalize_share("https://www.ecowitt.net/home/share?authorize=M08PAW&issharetrans=wsviewplus#x"), "M08PAW");
        assert_eq!(normalize_share("authorize=M08PAW"), "M08PAW");
        assert_eq!(normalize_share(""), "");
    }

    #[test]
    fn device_list_prefers_a_weather_station() {
        let v: Value = serde_json::from_str(r#"{"errcode":"0","errmsg":"Operate success!","list":[{"device_id":"cam","name":"Cam","type":2},{"device_id":"station","name":"Ecowitt","type":1}]}"#).unwrap();
        assert_eq!(parse_device_list(&v).unwrap(), "station");
        let v: Value = serde_json::from_str(r#"{"errcode":"0","list":[{"device_id":"only","type":3}]}"#).unwrap();
        assert_eq!(parse_device_list(&v).unwrap(), "only");
        let v: Value = serde_json::from_str(r#"{"errcode":"0","list":[]}"#).unwrap();
        assert!(parse_device_list(&v).is_err());
        let v: Value = serde_json::from_str(r#"{"errcode":"401","errmsg":"The share link is invalid"}"#).unwrap();
        assert!(parse_device_list(&v).unwrap_err().contains("share link"));
    }

    #[test]
    fn reads_fahrenheit_reading_and_extras() {
        let v: Value = serde_json::from_str(r#"{
            "errcode":"0",
            "data":{"temp":{"title":"Outdoor","data":{
                "tempf":{"value":"31.8","unit":"℉","time":"Today 21:13"},
                "humidity":{"value":"85","unit":"%"},
                "max_daily_tempf":{"value":"51.4","unit":"℉"}
            }}}
        }"#).unwrap();
        let r = parse_home(&v).unwrap();
        assert_eq!(r.temperature, 31.8);
        assert_eq!(r.unit, "°F");
        assert_eq!(r.humidity, Some(85.0));
        assert_eq!(r.time.as_deref(), Some("Today 21:13"));
    }

    #[test]
    fn reads_celsius_reading() {
        let v: Value = serde_json::from_str(r#"{
            "errcode":0,
            "data":{"temp":{"data":{"tempc":{"value":12.3,"unit":"℃","time":"Today 21:13"}}}}
        }"#).unwrap();
        let r = parse_home(&v).unwrap();
        assert_eq!(r.temperature, 12.3);
        assert_eq!(r.unit, "°C");
        assert_eq!(r.humidity, None);
    }

    #[test]
    fn missing_or_refused_reading_is_an_error() {
        let v: Value = serde_json::from_str(r#"{"errcode":"0","data":{"temp":{"data":{"humidity":{"value":"85","unit":"%"}}}}}"#).unwrap();
        assert!(parse_home(&v).is_err());
        let v: Value = serde_json::from_str(r#"{"errcode":"1","errmsg":"No permission"}"#).unwrap();
        assert!(parse_home(&v).unwrap_err().contains("No permission"));
        let v: Value = serde_json::from_str(r#"{"errcode":"0","data":{}}"#).unwrap();
        assert!(parse_home(&v).is_err());
    }

    #[test]
    fn status_keeps_last_reading_and_marks_it_stale() {
        let w = Weather::default();
        w.set_reading(Reading { temperature: 31.8, unit: "°F".into(), humidity: Some(85.0), time: Some("Today 21:13".into()) }, 1000);
        let fresh = w.status_json();
        assert_eq!(fresh["temperature"], 31.8);
        assert_eq!(fresh["unit"], "°F");
        assert_eq!(fresh["humidity"], 85.0);
        assert_eq!(fresh["updated_at"], 1000);
        assert_eq!(fresh["stale"], false);
        w.set_error("network down".into());
        let stale = w.status_json();
        assert_eq!(stale["temperature"], 31.8);
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["error"], "network down");
        w.set_error("".into());
        w.set_reading(Reading { temperature: 32.0, unit: "°F".into(), humidity: None, time: None }, 2000);
        let again = w.status_json();
        assert_eq!(again["temperature"], 32.0);
        assert_eq!(again["stale"], false);
        assert!(again.get("error").is_none());
    }
}
