//! Locally owned, credential-free, fixed official public endpoints.
use crate::models::{DataError, Instrument, Level, MarketKind, OrderBook, decimal};
use bigdecimal::BigDecimal;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
fn invalid() -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(DataError("malformed public response"))
}
fn text(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(invalid)
}
fn number(v: &Value) -> Result<i64> {
    let n = if let Some(s) = v.as_str() {
        s.parse::<i64>().map_err(|_| invalid())?
    } else {
        v.as_i64().ok_or_else(invalid)?
    };
    if n <= 0 {
        return Err(invalid());
    }
    Ok(n)
}
fn dec(v: &Value) -> Result<BigDecimal> {
    if let Some(s) = v.as_str() {
        Ok(decimal(s)?)
    } else if v.is_number() {
        Ok(decimal(&v.to_string())?)
    } else {
        Err(invalid())
    }
}
fn rows(v: &Value) -> Result<&Vec<Value>> {
    v.as_array().ok_or_else(invalid)
}
fn okx(v: &Value) -> Result<&Value> {
    if v["code"] != "0" || rows(&v["data"])?.len() != 1 {
        return Err(invalid());
    }
    Ok(&v["data"][0])
}
fn levels(v: &Value, depth: usize) -> Result<Vec<Level>> {
    rows(v)?
        .iter()
        .take(depth)
        .map(|r| Ok(Level::new(dec(&r[0])?, dec(&r[1])?)?))
        .collect()
}

#[derive(Clone)]
pub struct PublicApi {
    http: reqwest::Client,
    next_request: Arc<Mutex<Instant>>,
}
impl PublicApi {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            next_request: Arc::new(Mutex::new(Instant::now())),
        })
    }
    pub(crate) async fn get(&self, url: &'static str, params: &[(&str, &str)]) -> Result<Value> {
        // Private method: callers below own every hostname, path, and parameter name.
        {
            let mut next = self.next_request.lock().await;
            sleep_until(*next).await;
            *next = Instant::now() + Duration::from_millis(120);
        }
        let mut response = self
            .http
            .get(url)
            .query(params)
            .send()
            .await
            .map_err(|_| DataError("public HTTP transport unavailable"))?;
        if [418, 429].contains(&response.status().as_u16()) {
            let seconds = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(1)
                .clamp(1, 60);
            let mut next = self.next_request.lock().await;
            *next = (*next).max(Instant::now() + Duration::from_secs(seconds));
            return Err(Box::new(DataError("public rate limit")));
        }
        if !response.status().is_success() {
            return Err(Box::new(DataError("public HTTP failure")));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| invalid())? {
            if body.len() + chunk.len() > 2_000_000 {
                return Err(invalid());
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| invalid())
    }
    pub async fn okx_instrument(&self, symbol: &str) -> Result<Instrument> {
        if !["BTC/USDT", "ETH/USDT", "BTC/USDT:USDT", "ETH/USDT:USDT"].contains(&symbol) {
            return Err(invalid());
        }
        let swap = symbol.ends_with(":USDT");
        let pair = symbol.split(':').next().unwrap();
        let native = pair.replace('/', "-") + if swap { "-SWAP" } else { "" };
        let kind = if swap { "SWAP" } else { "SPOT" };
        let response = self
            .get(
                "https://www.okx.com/api/v5/public/instruments",
                &[("instType", kind), ("instId", &native)],
            )
            .await?;
        let r = okx(&response)?;
        let base = pair.split('/').next().unwrap();
        if r["instId"] != native
            || r["instType"] != kind
            || r["state"] != "live"
            || swap
                && (r["ctType"] != "linear" || r["settleCcy"] != "USDT" || r["ctValCcy"] != base)
            || !swap && (r["baseCcy"] != base || r["quoteCcy"] != "USDT")
        {
            return Err(invalid());
        }
        Ok(Instrument::new(
            "okx".into(),
            symbol.into(),
            native,
            if swap {
                MarketKind::Perpetual
            } else {
                MarketKind::Spot
            },
            base.into(),
            "USDT".into(),
            swap.then(|| "USDT".into()),
            if swap { Some(dec(&r["ctVal"])?) } else { None },
        )?)
    }
    pub async fn okx_book(&self, i: &Instrument) -> Result<OrderBook> {
        if i.venue() != "okx" {
            return Err(invalid());
        }
        let response = self
            .get(
                "https://www.okx.com/api/v5/market/books",
                &[("instId", i.native_id()), ("sz", "20")],
            )
            .await?;
        let received = now_ms();
        let r = okx(&response)?;
        Ok(OrderBook::new(
            i.clone(),
            levels(&r["bids"], 20)?,
            levels(&r["asks"], 20)?,
            Some(number(&r["ts"])?),
            received,
            "native:okx:rest".into(),
        )?)
    }
    pub async fn okx_funding(&self, i: &Instrument) -> Result<Funding> {
        if i.venue() != "okx" || i.kind() != MarketKind::Perpetual {
            return Err(invalid());
        }
        let response = self
            .get(
                "https://www.okx.com/api/v5/public/funding-rate",
                &[("instId", i.native_id())],
            )
            .await?;
        let received = now_ms();
        let r = okx(&response)?;
        if r["instId"] != i.native_id() || r["instType"] != "SWAP" {
            return Err(invalid());
        }
        let settlement = number(&r["fundingTime"])?;
        let interval = number(&r["nextFundingTime"])? - settlement;
        if interval <= 0 {
            return Err(invalid());
        }
        Ok(Funding {
            rate: dec(&r["fundingRate"])?,
            source_ms: number(&r["ts"])?,
            received_ms: received,
            settlement_ms: settlement,
            interval_ms: interval,
        })
    }
    pub async fn bitstamp_instruments(&self) -> Result<Vec<Instrument>> {
        let response = self
            .get("https://www.bitstamp.net/api/v2/trading-pairs-info/", &[])
            .await?;
        let mut instruments = Vec::new();
        for r in rows(&response)? {
            let id = text(&r["url_symbol"])?;
            if !["usdtusd", "usdcusd"].contains(&id) {
                continue;
            }
            let symbol = text(&r["name"])?.to_uppercase();
            if r["trading"] != "Enabled" || symbol.replace('/', "").to_lowercase() != id {
                return Err(invalid());
            }
            let base = symbol.split('/').next().unwrap().to_owned();
            instruments.push(Instrument::new(
                "bitstamp".into(),
                symbol,
                id.into(),
                MarketKind::Spot,
                base,
                "USD".into(),
                None,
                None,
            )?);
        }
        if instruments.len() != 2 || instruments[0].symbol() == instruments[1].symbol() {
            return Err(invalid());
        }
        Ok(instruments)
    }
    pub async fn bitstamp_book(&self, i: &Instrument) -> Result<OrderBook> {
        if i.venue() != "bitstamp" {
            return Err(invalid());
        }
        let url = match i.native_id() {
            "usdtusd" => "https://www.bitstamp.net/api/v2/order_book/usdtusd/",
            "usdcusd" => "https://www.bitstamp.net/api/v2/order_book/usdcusd/",
            _ => return Err(invalid()),
        };
        let r = self.get(url, &[]).await?;
        Ok(OrderBook::new(
            i.clone(),
            levels(&r["bids"], 20)?,
            levels(&r["asks"], 20)?,
            Some(number(&r["microtimestamp"])? / 1000),
            now_ms(),
            "native:bitstamp:rest".into(),
        )?)
    }
    pub async fn bybit_instrument(&self) -> Result<Instrument> {
        let response = self
            .get(
                "https://api.bybit.com/v5/market/instruments-info",
                &[("category", "spot"), ("symbol", "USDEUSDT")],
            )
            .await?;
        if response["retCode"] != 0
            || rows(&response["result"]["list"])?.len() != 1
            || response["result"]["nextPageCursor"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        {
            return Err(invalid());
        }
        let r = &response["result"]["list"][0];
        if r["symbol"] != "USDEUSDT"
            || r["baseCoin"] != "USDE"
            || r["quoteCoin"] != "USDT"
            || r["status"] != "Trading"
        {
            return Err(invalid());
        }
        Ok(Instrument::new(
            "bybit".into(),
            "USDE/USDT".into(),
            "USDEUSDT".into(),
            MarketKind::Spot,
            "USDE".into(),
            "USDT".into(),
            None,
            None,
        )?)
    }
    pub async fn bybit_book(&self, i: &Instrument) -> Result<OrderBook> {
        if i.venue() != "bybit" || i.native_id() != "USDEUSDT" {
            return Err(invalid());
        }
        let response = self
            .get(
                "https://api.bybit.com/v5/market/orderbook",
                &[
                    ("category", "spot"),
                    ("symbol", "USDEUSDT"),
                    ("limit", "20"),
                ],
            )
            .await?;
        if response["retCode"] != 0 {
            return Err(invalid());
        }
        let r = &response["result"];
        if r["s"] != "USDEUSDT" {
            return Err(invalid());
        }
        Ok(OrderBook::new(
            i.clone(),
            levels(&r["b"], 20)?,
            levels(&r["a"], 20)?,
            Some(number(&r["ts"])?),
            now_ms(),
            "native:bybit:rest".into(),
        )?)
    }
    pub async fn kraken_instrument(&self, symbol: &str) -> Result<Instrument> {
        if !["USDE/USD", "USDE/USDT", "USDC/USD"].contains(&symbol) {
            return Err(invalid());
        }
        let id = symbol.replace('/', "");
        let response = self
            .get(
                "https://api.kraken.com/0/public/AssetPairs",
                &[("pair", &id)],
            )
            .await?;
        if response["error"] != json!([]) {
            return Err(invalid());
        }
        let r = &response["result"][&id];
        if r["wsname"] != symbol || r["status"] != "online" {
            return Err(invalid());
        }
        let (base, quote) = symbol.split_once('/').ok_or_else(invalid)?;
        Ok(Instrument::new(
            "kraken".into(),
            symbol.into(),
            id,
            MarketKind::Spot,
            base.into(),
            quote.into(),
            None,
            None,
        )?)
    }
}
#[derive(Clone, Debug)]
pub struct Funding {
    pub rate: BigDecimal,
    pub source_ms: i64,
    pub received_ms: i64,
    pub settlement_ms: i64,
    pub interval_ms: i64,
}

/// Wait for a real funding publication; stale snapshots never acquire local source time.
pub async fn okx_funding_fresh(i: &Instrument, max_age_ms: i64) -> Result<Funding> {
    let mut latest = None;
    timeout(
        Duration::from_secs(110),
        stream_okx_funding(i, max_age_ms, |f| {
            latest = Some(f);
            false
        }),
    )
    .await??;
    latest.ok_or_else(invalid)
}

pub async fn stream_okx_funding(
    i: &Instrument,
    max_age_ms: i64,
    mut publish: impl FnMut(Funding) -> bool,
) -> Result<()> {
    if i.venue() != "okx" || i.kind() != MarketKind::Perpetual {
        return Err(invalid());
    }
    timeout(Duration::from_secs(21600), async {
        let (mut ws, _) = tokio_tungstenite::connect_async("wss://ws.okx.com:8443/ws/v5/public")
            .await
            .map_err(|_| DataError("public funding websocket unavailable"))?;
        let arg = json!({"channel":"funding-rate","instId":i.native_id()});
        ws.send(Message::Text(
            json!({"op":"subscribe","args":[arg]}).to_string().into(),
        ))
        .await?;
        loop {
            let message = match timeout(Duration::from_secs(25), ws.next()).await {
                Ok(message) => message.ok_or_else(invalid)??,
                Err(_) => {
                    ws.send(Message::Text("ping".into())).await?;
                    timeout(Duration::from_secs(10), ws.next())
                        .await?
                        .ok_or_else(invalid)??
                }
            };
            let Message::Text(body) = message else {
                continue;
            };
            if body == "pong" {
                continue;
            }
            if body.len() > 1_000_000 {
                return Err(invalid());
            }
            let row: Value = serde_json::from_str(&body).map_err(|_| invalid())?;
            if row["event"] == "error" {
                return Err(invalid());
            }
            if row.get("data").is_none() {
                continue;
            }
            if row["arg"] != arg || rows(&row["data"])?.len() != 1 {
                return Err(invalid());
            }
            let r = &row["data"][0];
            if r["instId"] != i.native_id() || r["instType"] != "SWAP" {
                return Err(invalid());
            }
            let received = now_ms();
            let funding = Funding {
                rate: dec(&r["fundingRate"])?,
                source_ms: number(&r["ts"])?,
                received_ms: received,
                settlement_ms: number(&r["fundingTime"])?,
                interval_ms: number(&r["nextFundingTime"])? - number(&r["fundingTime"])?,
            };
            if crate::metrics::funding(
                &funding.rate,
                funding.source_ms,
                received,
                funding.settlement_ms,
                funding.interval_ms,
                received,
                max_age_ms / 2,
            )
            .is_ok()
                && !publish(funding)
            {
                let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
                return Ok(());
            }
        }
    })
    .await?
}

/// One bounded fresh Kraken snapshot/update, checking CRC before publication.
pub async fn kraken_book(i: &Instrument, max_age_ms: i64) -> Result<OrderBook> {
    let mut latest = None;
    timeout(
        Duration::from_secs(60),
        stream_kraken_books(i, max_age_ms, |book| {
            latest = Some(book);
            false
        }),
    )
    .await??;
    latest.ok_or_else(invalid)
}

pub async fn stream_kraken_books(
    i: &Instrument,
    max_age_ms: i64,
    mut publish: impl FnMut(OrderBook) -> bool,
) -> Result<()> {
    if i.venue() != "kraken" || !["USDE/USD", "USDE/USDT", "USDC/USD"].contains(&i.symbol()) {
        return Err(invalid());
    }
    timeout(Duration::from_secs(21600), async {
        let (mut ws, _) = tokio_tungstenite::connect_async("wss://ws.kraken.com/v2")
            .await
            .map_err(|_| DataError("public websocket unavailable"))?;
        ws.send(Message::Text(
            json!({"method":"subscribe","params":{"channel":"book",
            "symbol":[i.symbol()],"depth":10,"snapshot":true}})
            .to_string()
            .into(),
        ))
        .await?;
        let (mut bids, mut asks) = (BTreeMap::new(), BTreeMap::new());
        let mut initialized = false;
        let mut last_ms = 0;
        loop {
            let message = timeout(Duration::from_secs(8), ws.next())
                .await?
                .ok_or_else(invalid)??;
            let Message::Text(body) = message else {
                continue;
            };
            if body.len() > 1_000_000 {
                return Err(invalid());
            }
            let row: Value = serde_json::from_str(&body).map_err(|_| invalid())?;
            if row["success"] == false {
                return Err(invalid());
            }
            if row["channel"] != "book" {
                continue;
            }
            if rows(&row["data"])?.len() != 1 || row["data"][0]["symbol"] != i.symbol() {
                return Err(invalid());
            }
            let r = &row["data"][0];
            if row["type"] == "snapshot" {
                bids.clear();
                asks.clear();
                initialized = true;
            } else if row["type"] != "update" || !initialized {
                return Err(invalid());
            }
            for (side, key, reverse) in [(&mut bids, "bids", true), (&mut asks, "asks", false)] {
                for level in rows(&r[key])? {
                    let (p, q) = (dec(&level["price"])?, dec(&level["qty"])?);
                    if p <= 0 || q < 0 {
                        return Err(invalid());
                    }
                    if q == 0 {
                        side.remove(&p);
                    } else {
                        side.insert(p, q);
                    }
                }
                while side.len() > 10 {
                    if reverse {
                        side.pop_first();
                    } else {
                        side.pop_last();
                    }
                }
            }
            let digits = |d: &BigDecimal| {
                d.to_plain_string()
                    .replace('.', "")
                    .trim_start_matches('0')
                    .to_owned()
            };
            let mut content = String::new();
            for (p, q) in asks.iter().chain(bids.iter().rev()) {
                content.push_str(&digits(p));
                content.push_str(&digits(q));
            }
            if r["checksum"].as_u64() != Some(u64::from(crc32fast::hash(content.as_bytes()))) {
                return Err(invalid());
            }
            let stamp = chrono::DateTime::parse_from_rfc3339(text(&r["timestamp"])?)
                .map_err(|_| invalid())?
                .timestamp_millis();
            if stamp < last_ms {
                return Err(invalid());
            }
            last_ms = stamp;
            let bid_levels = bids
                .iter()
                .rev()
                .map(|(p, q)| Level::new(p.clone(), q.clone()))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let ask_levels = asks
                .iter()
                .map(|(p, q)| Level::new(p.clone(), q.clone()))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let book = OrderBook::new(
                i.clone(),
                bid_levels,
                ask_levels,
                Some(stamp),
                now_ms(),
                "native:kraken:ws:crc32".into(),
            )?;
            if book.validate_at(now_ms(), max_age_ms).is_ok() && !publish(book) {
                let _ = timeout(Duration::from_secs(1), ws.close(None)).await;
                return Ok(());
            }
        }
    })
    .await?
}
