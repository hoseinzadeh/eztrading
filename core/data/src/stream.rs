//! Live prices pushed over a WebSocket, as the mapping's `stream` section describes.

use crate::json::{self, matches, number, pick, text};
use crate::source::{Error, ErrorKind, Result, Source};
use crate::time;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::ErrorKind as IoKind;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// One price from the stream.
#[derive(Debug, Clone, PartialEq)]
pub struct Tick {
    /// Our symbol (as asked for, not the API's spelling).
    pub symbol: String,
    pub price: f64,
    /// Unix seconds; the time it arrived when the event has none.
    pub time: i64,
    pub volume: Option<f64>,
    /// `volume` is the day's running total rather than this trade's size.
    pub cumulative: bool,
}

fn set_timeout(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, t: Duration) {
    let s: Option<&TcpStream> = match ws.get_mut() {
        MaybeTlsStream::Plain(s) => Some(s),
        MaybeTlsStream::NativeTls(s) => Some(s.get_ref()),
        _ => None,
    };
    if let Some(s) = s {
        let _ = s.set_read_timeout(Some(t));
    }
}

impl Source {
    /// True if the mapping describes a WebSocket stream.
    pub fn streams(&self) -> bool {
        self.spec().stream.is_some()
    }

    /// Connects, subscribes to `symbols` and calls `on_tick` for every price until `stop`
    /// is set (returns `Ok`) or the connection fails or closes (returns `Err`; reconnecting
    /// is up to the caller).
    pub fn stream(&self, symbols: &[String], stop: &AtomicBool, on_tick: &mut dyn FnMut(Tick)) -> Result<()> {
        let spec = self.spec().stream.as_ref().ok_or_else(|| Error::new(ErrorKind::Config, format!("{} has no stream", self.name())))?;
        let (mut url, query, headers) = self.stream_target().expect("stream present");
        let mut first = !url.contains('?');
        for (k, v) in query {
            url.push(if first { '?' } else { '&' });
            first = false;
            url.push_str(&json::encode(k));
            url.push('=');
            url.push_str(&json::encode(v));
        }
        let mut req = url.as_str().into_client_request().map_err(|e| Error::new(ErrorKind::Config, self.redact(format!("{}: stream URL: {e}", self.name()))))?;
        for (k, v) in headers {
            let name = tungstenite::http::HeaderName::from_bytes(k.as_bytes()).map_err(|_| Error::new(ErrorKind::Config, format!("bad header name `{k}`")))?;
            let value = tungstenite::http::HeaderValue::from_str(v).map_err(|_| Error::new(ErrorKind::Config, format!("bad value for header `{k}`")))?;
            req.headers_mut().insert(name, value);
        }
        let (mut ws, _) = tungstenite::connect(req).map_err(|e| {
            let kind = match &e {
                tungstenite::Error::Http(r) if r.status().as_u16() == 401 || r.status().as_u16() == 403 => ErrorKind::Auth,
                _ => ErrorKind::Network,
            };
            // The error can quote the URL, which may carry a key.
            Error::new(kind, self.redact(format!("{}: cannot open the stream: {e}", self.name())))
        })?;
        set_timeout(&mut ws, Duration::from_millis(500));

        let api: Vec<String> = symbols.iter().map(|s| self.spec().symbols.to_api(s)).collect();
        let mut vars: BTreeMap<&str, String> = BTreeMap::from([("symbols", api.join(&spec.separator))]);
        let keyed: Vec<(String, String)> = self.key_vars().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (k, v) in &keyed {
            vars.insert(k.as_str(), v.clone());
        }
        let sub = json::render_value(&json::each_symbol(&spec.subscribe, &api), &vars).map_err(|e| Error::new(ErrorKind::Config, e))?;
        let send = |ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, v: &Value| -> Result<()> {
            let msg = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            ws.write_message(Message::Text(msg)).map_err(|e| Error::new(ErrorKind::Network, self.redact(format!("{}: stream: {e}", self.name()))))
        };
        if !sub.is_null() {
            send(&mut ws, &sub)?;
        }

        let mut last_beat = Instant::now();
        let fail = |e: String| Error::new(ErrorKind::Network, self.redact(format!("{}: stream: {e}", self.name())));
        loop {
            if stop.load(Ordering::Relaxed) {
                let _ = ws.close(None);
                return Ok(());
            }
            if let Some(h) = &spec.heartbeat {
                if last_beat.elapsed() >= Duration::from_secs(h.every_secs) {
                    send(&mut ws, &h.message)?;
                    last_beat = Instant::now();
                }
            }
            let msg = match ws.read_message() {
                Ok(m) => m,
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), IoKind::WouldBlock | IoKind::TimedOut) => continue,
                Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => return Err(fail("the provider closed the connection".into())),
                Err(e) => return Err(fail(e.to_string())),
            };
            let txt = match msg {
                Message::Text(t) => t,
                Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                Message::Close(_) => return Err(fail("the provider closed the connection".into())),
                _ => continue,
            };
            let Ok(v) = serde_json::from_str::<Value>(&txt) else { continue };
            for ev in json::list_at(&v, spec.at.as_deref()) {
                if spec.error_when.as_deref().is_some_and(|w| matches(&ev, w)) {
                    let why = spec.error_message.as_deref().and_then(|p| pick(&ev, p)).and_then(text).unwrap_or_else(|| "the provider refused the subscription".into());
                    return Err(Error::new(ErrorKind::Provider, self.redact(format!("{}: stream: {why}", self.name()))));
                }
                if let Some(t) = self.tick(&ev, symbols) {
                    on_tick(t);
                }
            }
        }
    }

    /// Reads one stream event, if it is a price for one of `symbols`.
    pub(crate) fn tick(&self, ev: &Value, symbols: &[String]) -> Option<Tick> {
        let spec = self.spec().stream.as_ref()?;
        if let Some(w) = &spec.when {
            if !matches(ev, w) {
                return None;
            }
        }
        let get = |k: &str| spec.map.get(k).and_then(|p| pick(ev, p));
        let api_sym = get("symbol").and_then(text)?;
        let symbol = self.spec().symbols.from_api(&api_sym, symbols)?;
        let price = get("price").and_then(number).filter(|p| p.is_finite() && *p > 0.0)?;
        let now = chrono::Utc::now().timestamp();
        Some(Tick {
            symbol,
            price,
            time: get("time").and_then(|t| time::parse(t, None, self.tz())).unwrap_or(now),
            volume: get("volume").and_then(number),
            cumulative: spec.volume == crate::spec::VolumeKind::Cumulative,
        })
    }
}
